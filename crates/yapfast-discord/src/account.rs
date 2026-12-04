//! Requests for the signed-in user's account settings.

use std::fmt;

use reqwest::Method;
use serde_json::{Value, json};

use crate::{api, service::Account};

#[derive(Clone, PartialEq, Eq)]
pub enum AccountOperation {
    Refresh,
    DisplayName(Option<String>),
    Username {
        username: String,
        password: String,
    },
    SendEmailCode,
    VerifyEmailCode {
        code: String,
    },
    Email {
        email: String,
        password: String,
        email_token: Option<String>,
    },
    ResendEmailVerification,
    SendPhoneCode {
        phone: String,
        resend: bool,
    },
    VerifyPhoneCode {
        phone: String,
        code: String,
    },
    Phone {
        phone_token: String,
        password: String,
    },
    RemovePhone {
        password: String,
    },
    Password {
        password: String,
        new_password: String,
    },
    EnableTotp {
        secret: String,
        code: String,
        password: String,
    },
    DisableTotp {
        code: String,
    },
    BackupCodes {
        password: String,
        regenerate: bool,
    },
    SmsMfa {
        enabled: bool,
        password: String,
    },
    DisableAccount {
        password: String,
    },
    DeleteAccount {
        password: String,
    },
}

impl fmt::Debug for AccountOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Refresh => "Refresh",
            Self::DisplayName(_) => "DisplayName(..)",
            Self::Username { .. } => "Username([REDACTED])",
            Self::SendEmailCode => "SendEmailCode",
            Self::VerifyEmailCode { .. } => "VerifyEmailCode([REDACTED])",
            Self::Email { .. } => "Email([REDACTED])",
            Self::ResendEmailVerification => "ResendEmailVerification",
            Self::SendPhoneCode { .. } => "SendPhoneCode([REDACTED])",
            Self::VerifyPhoneCode { .. } => "VerifyPhoneCode([REDACTED])",
            Self::Phone { .. } => "Phone([REDACTED])",
            Self::RemovePhone { .. } => "RemovePhone([REDACTED])",
            Self::Password { .. } => "Password([REDACTED])",
            Self::EnableTotp { .. } => "EnableTotp([REDACTED])",
            Self::DisableTotp { .. } => "DisableTotp([REDACTED])",
            Self::BackupCodes { .. } => "BackupCodes([REDACTED])",
            Self::SmsMfa { .. } => "SmsMfa([REDACTED])",
            Self::DisableAccount { .. } => "DisableAccount([REDACTED])",
            Self::DeleteAccount { .. } => "DeleteAccount([REDACTED])",
        })
    }
}

impl AccountOperation {
    pub(crate) fn request(&self) -> (Method, &'static str, Option<Value>) {
        use AccountOperation::*;
        const ME: &str = "/users/@me";
        const PHONE: &str = "/users/@me/phone";
        const PHONE_REASON: &str = "user_settings_update";
        let (method, path, body) = match self {
            Refresh => return (Method::GET, ME, None),
            DisplayName(value) => (Method::PATCH, ME, json!({"global_name": value})),
            Username { username, password } => (
                Method::PATCH,
                ME,
                json!({"username": username, "password": password}),
            ),
            SendEmailCode => (Method::POST, "/users/@me/email", Value::Null),
            VerifyEmailCode { code } => (
                Method::POST,
                "/users/@me/email/verify-code",
                json!({"code": code}),
            ),
            Email {
                email,
                password,
                email_token,
            } => {
                let mut body = json!({"email": email, "password": password});
                if let Some(token) = email_token {
                    body["email_token"] = json!(token);
                }
                (Method::PATCH, ME, body)
            }
            ResendEmailVerification => (Method::POST, "/auth/verify/resend", Value::Null),
            SendPhoneCode {
                phone,
                resend: true,
            } => (
                Method::POST,
                "/phone-verifications/resend",
                json!({"phone": phone}),
            ),
            SendPhoneCode {
                phone,
                resend: false,
            } => (
                Method::POST,
                PHONE,
                json!({"phone": phone, "change_phone_reason": PHONE_REASON}),
            ),
            VerifyPhoneCode { phone, code } => (
                Method::POST,
                "/phone-verifications/verify",
                json!({"phone": phone, "code": code}),
            ),
            Phone {
                phone_token,
                password,
            } => (
                Method::POST,
                PHONE,
                json!({"phone_token": phone_token, "password": password, "change_phone_reason": PHONE_REASON}),
            ),
            RemovePhone { password } => (
                Method::DELETE,
                PHONE,
                json!({"password": password, "change_phone_reason": PHONE_REASON}),
            ),
            Password {
                password,
                new_password,
            } => (
                Method::PATCH,
                ME,
                json!({"password": password, "new_password": new_password}),
            ),
            EnableTotp {
                secret,
                code,
                password,
            } => (
                Method::POST,
                "/users/@me/mfa/totp/enable",
                json!({"secret": secret, "code": code, "password": password}),
            ),
            DisableTotp { code } => (
                Method::POST,
                "/users/@me/mfa/totp/disable",
                json!({"code": code}),
            ),
            BackupCodes {
                password,
                regenerate,
            } => (
                Method::POST,
                "/users/@me/mfa/codes-verification",
                json!({"password": password, "regenerate": regenerate}),
            ),
            SmsMfa { enabled, password } => {
                let path = if *enabled {
                    "/users/@me/mfa/sms/enable"
                } else {
                    "/users/@me/mfa/sms/disable"
                };
                (Method::POST, path, json!({"password": password}))
            }
            DisableAccount { password } => (
                Method::POST,
                "/users/@me/disable",
                json!({"password": password}),
            ),
            DeleteAccount { password } => (
                Method::POST,
                "/users/@me/delete",
                json!({"password": password}),
            ),
        };
        (method, path, (!body.is_null()).then_some(body))
    }

    fn secrets(&self) -> [Option<&str>; 3] {
        use AccountOperation::*;
        match self {
            Email {
                email,
                password,
                email_token,
            } => [Some(email), Some(password), email_token.as_deref()],
            VerifyEmailCode { code } | DisableTotp { code } => [Some(code), None, None],
            SendPhoneCode { phone, .. } => [Some(phone), None, None],
            VerifyPhoneCode { phone, code } => [Some(phone), Some(code), None],
            Phone {
                phone_token,
                password,
            } => [Some(phone_token), Some(password), None],
            Password {
                password,
                new_password,
            } => [Some(password), Some(new_password), None],
            EnableTotp {
                secret,
                code,
                password,
            } => [Some(secret), Some(code), Some(password)],
            Username { password, .. }
            | RemovePhone { password }
            | BackupCodes { password, .. }
            | SmsMfa { password, .. }
            | DisableAccount { password }
            | DeleteAccount { password } => [Some(password), None, None],
            Refresh | DisplayName(_) | SendEmailCode | ResendEmailVerification => [None; 3],
        }
    }

    pub(crate) fn error(
        &self,
        error: anyhow::Error,
        account: Option<&Account>,
        login_token: &str,
    ) -> AccountError {
        let captcha = api::is_captcha_required(&error);
        let message = if captcha {
            "Discord asked for a captcha. Continue in the browser.".into()
        } else {
            let secrets = self.secrets().into_iter().chain([
                account.and_then(|account| account.email.as_deref()),
                account.and_then(|account| account.phone.as_deref()),
                Some(login_token),
            ]);
            redact(error.to_string(), secrets.flatten())
        };
        AccountError { message, captcha }
    }
}

pub(crate) fn redact<'a>(mut message: String, secrets: impl Iterator<Item = &'a str>) -> String {
    let mut secrets: Vec<_> = secrets.filter(|value| !value.is_empty()).collect();
    secrets.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
    for value in secrets {
        message = message.replace(value, "[REDACTED]");
    }
    message
}

#[derive(Clone, PartialEq, Eq)]
pub struct BackupCode {
    pub code: String,
    pub consumed: bool,
}

impl fmt::Debug for BackupCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackupCode")
            .field("code", &"[REDACTED]")
            .field("consumed", &self.consumed)
            .finish()
    }
}

pub(crate) fn backup_codes(body: &Value) -> Option<Vec<BackupCode>> {
    body.as_array()
        .or_else(|| body["backup_codes"].as_array())
        .or_else(|| body["codes"].as_array())
        .map(|codes| {
            codes
                .iter()
                .filter_map(|value| {
                    let code = value.as_str().or(value["code"].as_str())?;
                    Some(BackupCode {
                        code: code.to_owned(),
                        consumed: value["consumed"].as_bool().unwrap_or_default(),
                    })
                })
                .collect()
        })
}

#[derive(Clone, PartialEq, Eq)]
pub enum AccountOutcome {
    Done,
    Refreshed(Account),
    EmailToken(String),
    PhoneToken(String),
    BackupCodes(Vec<BackupCode>),
    AccountClosed,
}

impl fmt::Debug for AccountOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Done => f.write_str("Done"),
            Self::Refreshed(account) => f.debug_tuple("Refreshed").field(account).finish(),
            Self::EmailToken(_) => f.write_str("EmailToken([REDACTED])"),
            Self::PhoneToken(_) => f.write_str("PhoneToken([REDACTED])"),
            Self::BackupCodes(_) => f.write_str("BackupCodes([REDACTED])"),
            Self::AccountClosed => f.write_str("AccountClosed"),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct AccountError {
    pub message: String,
    pub captcha: bool,
}

impl fmt::Debug for AccountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountError")
            .field("message", &"[REDACTED]")
            .field("captcha", &self.captcha)
            .finish()
    }
}

impl fmt::Display for AccountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AccountError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_debug_and_form_errors_redact_secrets() {
        let account = Account {
            phone: Some("+15550100234".into()),
            email: Some("old@example.test".into()),
            ..Default::default()
        };
        let operation = AccountOperation::Email {
            email: "new@example.test".into(),
            password: "fixturePassword".into(),
            email_token: Some("fixtureVerifyToken".into()),
        };
        let error = operation.error(
            anyhow::anyhow!("form: old@example.test new@example.test +15550100234 fixturePassword fixtureLogin fixtureVerifyToken"),
            Some(&account),
            "fixtureLogin",
        );
        assert_eq!(
            error.message,
            "form: [REDACTED] [REDACTED] [REDACTED] [REDACTED] [REDACTED] [REDACTED]"
        );
        let outcomes = [
            AccountOutcome::Refreshed(account),
            AccountOutcome::PhoneToken("fixturePhoneToken".into()),
            AccountOutcome::EmailToken("fixtureVerifyToken".into()),
            AccountOutcome::BackupCodes(vec![BackupCode {
                code: "fixtureBackup".into(),
                consumed: false,
            }]),
        ];
        let debug = format!("{operation:?} {outcomes:?} {error:?}");
        for private in ["fixture", "example.test", "+1555"] {
            assert!(!debug.contains(private));
        }
    }
}
