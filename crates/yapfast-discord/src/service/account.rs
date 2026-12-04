use std::fmt;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::{Account, Discord, Request, session};
use crate::{
    account::{self, AccountError, AccountOperation, AccountOutcome},
    message::Names,
};

impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Account")
            .field("name", &self.name)
            .field("username", &self.username)
            .field("email", &"[REDACTED]")
            .field("phone", &"[REDACTED]")
            .field("email_verified", &self.email_verified)
            .field("mfa_enabled", &self.mfa_enabled)
            .field("sms_mfa_enabled", &self.sms_mfa_enabled)
            .finish_non_exhaustive()
    }
}

impl Account {
    pub(super) fn apply_user_fields(&mut self, user: &Value) -> bool {
        fn replace<T: PartialEq>(field: &mut T, next: T) -> bool {
            if *field == next {
                return false;
            }
            *field = next;
            true
        }
        fn apply_string(field: &mut Option<String>, value: Option<&Value>) -> bool {
            let next = match value {
                Some(Value::Null) => None,
                Some(Value::String(value)) => Some(value.as_str()).filter(|text| !text.is_empty()),
                _ => return false,
            };
            if field.as_deref() == next {
                return false;
            }
            *field = next.map(str::to_owned);
            true
        }
        fn apply_bool(field: &mut bool, value: &Value) -> bool {
            value.as_bool().is_some_and(|next| replace(field, next))
        }

        let mut changed = apply_string(&mut self.global_name, user.get("global_name"));
        let email_changed = apply_string(&mut self.email, user.get("email"));
        changed |= email_changed;
        changed |= replace(&mut self.has_email, self.email.is_some());
        if !self.has_email || (email_changed && !user["verified"].is_boolean()) {
            changed |= replace(&mut self.email_verified, false);
        } else {
            changed |= apply_bool(&mut self.email_verified, &user["verified"]);
        }
        changed |= apply_string(&mut self.phone, user.get("phone"));
        changed |= apply_bool(&mut self.mfa_enabled, &user["mfa_enabled"]);
        if user["mfa_enabled"].as_bool() == Some(false) || user.get("phone") == Some(&Value::Null) {
            changed |= replace(&mut self.sms_mfa_enabled, false);
        } else {
            changed |= apply_bool(&mut self.sms_mfa_enabled, &user["sms_mfa_enabled"]);
        }
        changed |= apply_bool(&mut self.nsfw_allowed, &user["nsfw_allowed"]);
        if let Some(next) = user["premium_type"]
            .as_u64()
            .and_then(|value| u8::try_from(value).ok())
        {
            changed |= replace(&mut self.premium_type, next);
        }
        changed
    }

    pub(super) fn set_identity(&mut self, names: &Names, id: &str) {
        self.name = names.user_name(id).unwrap_or_default().to_owned();
        self.username = names.username(id).unwrap_or_default().to_owned();
        self.avatar = names.avatar(None, id);
        self.decoration = names.decoration(None, id);
        self.nameplate = names.nameplate(None, id);
    }
}

impl Discord {
    pub async fn account_operation(
        &self,
        operation: AccountOperation,
    ) -> Result<AccountOutcome, AccountError> {
        self.account_operation_scoped(operation, None).await
    }

    pub async fn account_operation_for(
        &self,
        operation: AccountOperation,
        request_id: u64,
    ) -> Result<AccountOutcome, AccountError> {
        self.account_operation_scoped(operation, Some(request_id))
            .await
    }

    async fn account_operation_scoped(
        &self,
        operation: AccountOperation,
        scope: Option<u64>,
    ) -> Result<AccountOutcome, AccountError> {
        let _serial = self.account_writes.lock().await;
        self.run_account_operation(&operation, scope)
            .await
            .map_err(|error| {
                operation.error(
                    error,
                    self.snapshots.borrow().account.as_ref(),
                    &self.api.token(),
                )
            })
    }

    async fn run_account_operation(
        &self,
        operation: &AccountOperation,
        scope: Option<u64>,
    ) -> Result<AccountOutcome> {
        use AccountOperation::*;

        let (method, path, body) = operation.request();
        let answer = self
            .stepping_up_for(scope, || {
                self.api
                    .account_request(method.clone(), path, body.as_ref())
            })
            .await?;
        let expected_id = self.snapshots.borrow().user_id.clone();
        let user = answer.get("user").unwrap_or(&answer);
        let user_id = user["id"].as_str().or(expected_id.as_deref());
        if let Some(expected) = &expected_id {
            ensure!(
                user_id == Some(expected.as_str()),
                "Discord answered for another account."
            );
        }
        if let Some(token) = response_token(&answer, "token") {
            self.apply_refreshed_token(token, user_id).await;
        }
        match operation {
            VerifyEmailCode { .. } => {
                let value = response_token(&answer, "email_token")
                    .context("Discord gave no token for the verified email.")?;
                return Ok(AccountOutcome::EmailToken(value.to_owned()));
            }
            VerifyPhoneCode { .. } => {
                let value = response_token(&answer, "phone_token")
                    .context("Discord gave no token for the verified phone.")?;
                return Ok(AccountOutcome::PhoneToken(value.to_owned()));
            }
            SendEmailCode | ResendEmailVerification | SendPhoneCode { .. } => {
                return Ok(AccountOutcome::Done);
            }
            _ => {}
        }

        let mut update = account_user(user);
        match operation {
            Refresh => {
                let id = user["id"]
                    .as_str()
                    .context("Discord did not return an account.")?;
                let mut account = self.snapshots.borrow().account.clone().unwrap_or_default();
                account.apply_user_fields(user);
                let mut names = Names::default();
                names.learn_user(user);
                account.set_identity(&names, id);
                self.publish_account_user(id, update);
                return Ok(AccountOutcome::Refreshed(account));
            }
            DisplayName(name) => set_missing(&mut update, "global_name", || json!(name)),
            Username { username, .. } => set_missing(&mut update, "username", || json!(username)),
            Email { email, .. } => set_missing(&mut update, "email", || json!(email)),
            Phone { .. } if update.get("phone").is_none() => {
                // Completing phone verification may give 204; the current user gives the number.
                if let Ok(user) = self
                    .api
                    .account_request(reqwest::Method::GET, "/users/@me", None)
                    .await
                    && user["id"].as_str() == user_id
                {
                    update = account_user(&user);
                }
            }
            RemovePhone { .. } => set_missing(&mut update, "phone", || Value::Null),
            EnableTotp { .. } => set_missing(&mut update, "mfa_enabled", || json!(true)),
            DisableTotp { .. } => set_missing(&mut update, "mfa_enabled", || json!(false)),
            SmsMfa { enabled, .. } => {
                set_missing(&mut update, "sms_mfa_enabled", || json!(enabled));
            }
            _ => {}
        }

        if let Some(user_id) = user_id
            && update.as_object().is_some_and(|fields| !fields.is_empty())
        {
            self.publish_account_user(user_id, update);
        }
        if !matches!(operation, BackupCodes { .. }) {
            self.forget_own_profile(None);
        }
        match operation {
            EnableTotp { .. } => Ok(AccountOutcome::BackupCodes(
                account::backup_codes(&answer).unwrap_or_default(),
            )),
            BackupCodes { .. } => Ok(AccountOutcome::BackupCodes(
                account::backup_codes(&answer)
                    .context("Discord did not return any backup codes.")?,
            )),
            DisableAccount { .. } | DeleteAccount { .. } => Ok(AccountOutcome::AccountClosed),
            _ => Ok(AccountOutcome::Done),
        }
    }

    fn publish_account_user(&self, id: &str, mut user: Value) {
        user["id"] = json!(id);
        let _ = self.requests.send(Request::AccountUser(user));
    }

    async fn apply_refreshed_token(&self, new_token: &str, id: Option<&str>) {
        session::relogin(&self.api, &self.credentials, new_token, None, id, || {
            let _ = self.requests.send(Request::Relogin(new_token.to_owned()));
        })
        .await;
    }
}

fn response_token<'a>(body: &'a Value, field: &str) -> Option<&'a str> {
    body[field].as_str().filter(|token| !token.is_empty())
}

fn set_missing(user: &mut Value, name: &str, value: impl FnOnce() -> Value) {
    if user.get(name).is_none() {
        user[name] = value();
    }
}

fn account_user(user: &Value) -> Value {
    const FIELDS: &[&str] = &[
        "username",
        "global_name",
        "avatar",
        "discriminator",
        "public_flags",
        "primary_guild",
        "avatar_decoration_data",
        "collectibles",
        "display_name_styles",
        "premium_type",
        "email",
        "verified",
        "phone",
        "mfa_enabled",
        "sms_mfa_enabled",
        "flags",
        "nsfw_allowed",
    ];
    Value::Object(
        FIELDS
            .iter()
            .filter_map(|field| {
                user.get(*field)
                    .map(|value| ((*field).to_owned(), value.clone()))
            })
            .collect(),
    )
}
