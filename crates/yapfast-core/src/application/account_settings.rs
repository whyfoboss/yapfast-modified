//! Local state for My Account. Credentials are only submitted with the active form.

use std::fmt;

use rand::RngCore;
use yapfast_discord::{
    account::{AccountError, AccountOperation, AccountOutcome, BackupCode},
    service::Account,
};

use super::*;
use crate::clock::tr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountStep {
    DisplayName,
    Username,
    SendEmailCode,
    EmailCode,
    Email,
    ResendEmailVerification,
    Phone,
    PhoneCode,
    PhonePassword,
    RemovePhone,
    Password,
    EnableTotp,
    DisableTotp,
    BackupPassword,
    BackupCodes,
    EnableSms,
    DisableSms,
    DisableAccount,
    DeleteAccount,
}

pub enum AccountSettingsAction {
    Visible(bool),
    Refresh,
    RevealEmail,
    RevealPhone,
    Open(AccountStep),
    Submit([String; 3]),
    Other,
    Close,
    OpenBrowser,
}

impl fmt::Debug for AccountSettingsAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Submit(_) => f.write_str("Submit([REDACTED])"),
            Self::Refresh => f.write_str("Refresh"),
            Self::Visible(visible) => f.debug_tuple("Visible").field(visible).finish(),
            Self::Open(step) => f.debug_tuple("Open").field(step).finish(),
            Self::RevealEmail => f.write_str("RevealEmail"),
            Self::RevealPhone => f.write_str("RevealPhone"),
            Self::Other => f.write_str("Other"),
            Self::Close => f.write_str("Close"),
            Self::OpenBrowser => f.write_str("OpenBrowser"),
        }
    }
}

pub struct AccountEditor {
    pub step: AccountStep,
    pub revision: i32,
    pub error: Option<String>,
    pub captcha: bool,
    pub resent: bool,
    pub backup_codes: Vec<BackupCode>,
    phone: String,
    verification_token: Option<String>,
    totp_secret: Option<String>,
    pub regenerate: bool,
}

impl fmt::Debug for AccountEditor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountEditor")
            .field("step", &self.step)
            .field("private_fields", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl AccountEditor {
    fn new(step: AccountStep, revision: i32) -> Self {
        Self {
            step,
            revision,
            error: None,
            captcha: false,
            resent: false,
            backup_codes: Vec::new(),
            phone: String::new(),
            verification_token: None,
            totp_secret: (step == AccountStep::EnableTotp).then(totp_secret),
            regenerate: false,
        }
    }

    fn advance(&mut self, step: AccountStep) {
        self.step = step;
        self.resent = false;
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn totp_secret(&self) -> Option<&str> {
        self.totp_secret.as_deref()
    }
}

struct Pending {
    id: u64,
    editor: bool,
    resend: bool,
}

#[derive(Default)]
pub struct AccountSettings {
    visible: bool,
    pub editor: Option<AccountEditor>,
    pending: Option<Pending>,
    mfa: Option<u64>,
    next_request: u64,
    next_editor: i32,
    pub name: String,
    pub global_name: Option<String>,
    email: Option<String>,
    phone: Option<String>,
    pub email_verified: bool,
    pub mfa_enabled: bool,
    pub sms_mfa_enabled: bool,
    pub email_revealed: bool,
    pub phone_revealed: bool,
    pub error: Option<String>,
}

impl AccountSettings {
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub fn email_text(&self) -> String {
        self.email.as_deref().map_or_else(String::new, |email| {
            if self.visible && self.email_revealed {
                email.to_owned()
            } else {
                mask_email(email)
            }
        })
    }

    pub fn phone_text(&self) -> String {
        self.phone.as_deref().map_or_else(String::new, |phone| {
            if self.visible && self.phone_revealed {
                phone.to_owned()
            } else {
                mask_phone(phone)
            }
        })
    }

    pub fn totp_uri(&self, username: &str) -> Option<String> {
        let secret = self.editor.as_ref()?.totp_secret()?;
        let label = self.email.as_deref().unwrap_or(username);
        let label = label.bytes().fold(String::new(), |mut label, byte| {
            use fmt::Write;
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                label.push(char::from(byte));
            } else {
                let _ = write!(label, "%{byte:02X}");
            }
            label
        });
        Some(format!(
            "otpauth://totp/Discord:{label}?secret={secret}&issuer=Discord"
        ))
    }

    fn request(&mut self, operation: AccountOperation, editor: bool, resend: bool) -> Vec<Effect> {
        self.next_request = self.next_request.wrapping_add(1);
        let id = self.next_request;
        self.pending = Some(Pending { id, editor, resend });
        vec![Effect::Backend(Command::Discord(
            DiscordCommand::EditAccount { id, operation },
        ))]
    }
}

impl fmt::Debug for AccountSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountSettings")
            .field("visible", &self.visible)
            .field("editor", &self.editor)
            .field("private_fields", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl Application {
    pub(super) fn update_account_details(&mut self, account: &Account) {
        let settings = &mut self.state.account_settings;
        settings.name.clone_from(&account.name);
        settings.global_name.clone_from(&account.global_name);
        settings.email.clone_from(&account.email);
        settings.phone.clone_from(&account.phone);
        settings.email_verified = account.email_verified;
        settings.mfa_enabled = account.mfa_enabled;
        settings.sms_mfa_enabled = account.sms_mfa_enabled;

        #[cfg(not(feature = "matrix"))]
        {
            self.state.account_name = Some(account.name.clone());
            self.state.account_avatar = Some(account.avatar.clone());
            self.state.account_decoration = account.decoration.clone();
            self.state.account_nameplate = account.nameplate.clone().map(Into::into);
        }
        if self.state.account_username.as_deref().unwrap_or_default() != account.username {
            self.state.account_username =
                (!account.username.is_empty()).then(|| account.username.clone());
        }
        let Some(user) = self.state.discord_user.as_deref() else {
            return;
        };
        if let Some(profile) = &mut self.state.account_profile
            && profile.id == user
            && (profile.handle != account.username || profile.name != account.name)
        {
            let profile = Arc::make_mut(profile);
            profile.handle.clone_from(&account.username);
            profile.name.clone_from(&account.name);
        }
        for view in self
            .state
            .profile
            .iter_mut()
            .chain(&mut self.state.panel_profile)
        {
            let profile = &mut view.profile;
            if profile.id == user {
                profile.handle.clone_from(&account.username);
                if profile.joined.is_none() && !view.server_context {
                    profile.name.clone_from(&account.name);
                }
            }
        }
    }

    pub(super) fn account_settings_action(&mut self, action: AccountSettingsAction) -> Vec<Effect> {
        use AccountSettingsAction::*;
        let available = !self.state.preview
            && self.state.discord_linked
            && self.state.discord_online
            && !self.state.switching_account;
        let settings = &mut self.state.account_settings;
        match action {
            Visible(false) => {
                settings.visible = false;
                settings.email_revealed = false;
                settings.phone_revealed = false;
                return self.close_account_editor();
            }
            Visible(true) => {
                if settings.visible {
                    return vec![];
                }
                settings.visible = true;
                return self.account_settings_action(Refresh);
            }
            Refresh if available && settings.visible && !settings.busy() => {
                settings.error = None;
                let mut effects = settings.request(AccountOperation::Refresh, false, false);
                effects.extend(self.load_own_profile());
                return effects;
            }
            Close => return self.close_account_editor(),
            OpenBrowser if settings.visible => {
                return vec![Effect::OpenPage("https://discord.com/channels/@me".into())];
            }
            RevealEmail if settings.visible && settings.email.is_some() => {
                settings.email_revealed = !settings.email_revealed;
            }
            RevealPhone if settings.visible && settings.phone.is_some() => {
                settings.phone_revealed = !settings.phone_revealed;
            }
            Open(step) if available && settings.visible && !settings.busy() => {
                let step = match step {
                    AccountStep::Email if settings.email_verified && settings.email.is_some() => {
                        AccountStep::SendEmailCode
                    }
                    AccountStep::ResendEmailVerification
                        if settings.email.is_none() || settings.email_verified =>
                    {
                        return vec![];
                    }
                    AccountStep::RemovePhone if settings.phone.is_none() => return vec![],
                    AccountStep::EnableTotp if settings.mfa_enabled => return vec![],
                    AccountStep::DisableTotp | AccountStep::BackupPassword
                        if !settings.mfa_enabled =>
                    {
                        return vec![];
                    }
                    AccountStep::EnableSms | AccountStep::DisableSms
                        if !settings.mfa_enabled || settings.phone.is_none() =>
                    {
                        return vec![];
                    }
                    AccountStep::SendEmailCode
                    | AccountStep::EmailCode
                    | AccountStep::PhoneCode
                    | AccountStep::PhonePassword
                    | AccountStep::BackupCodes => return vec![],
                    _ => step,
                };
                settings.next_editor = settings.next_editor.wrapping_add(8);
                settings.editor = Some(AccountEditor::new(step, settings.next_editor));
            }
            Submit(values) if !settings.busy() => {
                let Some(editor) = settings.editor.as_mut() else {
                    return vec![];
                };
                if !available {
                    editor.error = Some(
                        tr(
                            "Reconnect to Discord and try again.",
                            "Переподключитесь к Discord и попробуйте снова.",
                        )
                        .into(),
                    );
                    return vec![];
                }
                if editor.captcha {
                    return vec![];
                }
                editor.resent = false;
                match prepare(editor, values) {
                    Ok(operation) => {
                        editor.error = None;
                        return settings.request(operation, true, false);
                    }
                    Err(error) => editor.error = Some(error.into()),
                }
            }
            Other if available && !settings.busy() => {
                let Some(editor) = settings.editor.as_mut() else {
                    return vec![];
                };
                let operation = match editor.step {
                    AccountStep::EmailCode => AccountOperation::SendEmailCode,
                    AccountStep::PhoneCode if !editor.captcha => AccountOperation::SendPhoneCode {
                        phone: editor.phone.clone(),
                        resend: true,
                    },
                    AccountStep::BackupCodes => {
                        editor.backup_codes.clear();
                        editor.regenerate = true;
                        editor.advance(AccountStep::BackupPassword);
                        return vec![];
                    }
                    _ => return vec![],
                };
                editor.error = None;
                return settings.request(operation, true, true);
            }
            _ => {}
        }
        vec![]
    }

    fn close_account_editor(&mut self) -> Vec<Effect> {
        let settings = &mut self.state.account_settings;
        settings.editor = None;
        match settings.mfa.take() {
            Some(id) => self.cancel_mfa_id(id),
            None => vec![],
        }
    }

    pub(super) fn account_mfa_required(
        &mut self,
        request: u64,
        id: u64,
        methods: Vec<chat::MfaMethod>,
    ) -> Vec<Effect> {
        let settings = &mut self.state.account_settings;
        if settings.editor.is_some()
            && settings
                .pending
                .as_ref()
                .is_some_and(|p| p.id == request && p.editor)
        {
            settings.mfa = Some(id);
            return self.mfa_required(id, methods);
        }
        vec![Effect::Backend(Command::Discord(
            DiscordCommand::CancelMfa(id),
        ))]
    }

    pub(super) fn account_edited(
        &mut self,
        id: u64,
        result: Result<AccountOutcome, AccountError>,
    ) -> Vec<Effect> {
        let settings = &mut self.state.account_settings;
        if settings.pending.as_ref().is_none_or(|p| p.id != id) {
            return vec![];
        }
        let Some(pending) = settings.pending.take() else {
            return vec![];
        };
        let result = match result {
            Ok(AccountOutcome::Refreshed(account)) => {
                settings.error = None;
                self.update_account_details(&account);
                return vec![];
            }
            Ok(AccountOutcome::AccountClosed) => {
                let mut effects = self.close_account_editor();
                if let Some(id) = self.state.discord_user.clone() {
                    effects.extend(self.remove_discord_account(id, true));
                }
                return effects;
            }
            result => result,
        };
        if !pending.editor {
            if let Err(error) = result {
                settings.error = Some(error.message);
            }
            return vec![];
        }
        let mfa = settings.mfa.take();
        let Some(editor) = settings.editor.as_mut() else {
            return mfa.map(|id| self.cancel_mfa_id(id)).unwrap_or_default();
        };
        match result {
            Err(error) => {
                editor.captcha = error.captcha;
                editor.error = Some(if error.captcha {
                    tr(
                        "Discord requires a CAPTCHA. Finish this change in your browser.",
                        "Discord требует проверку CAPTCHA. Завершите изменение в браузере.",
                    )
                    .into()
                } else {
                    error.message
                });
            }
            Ok(AccountOutcome::EmailToken(token)) => {
                editor.verification_token = Some(token);
                editor.advance(AccountStep::Email);
            }
            Ok(AccountOutcome::PhoneToken(token)) => {
                editor.phone.clear();
                editor.verification_token = Some(token);
                editor.advance(AccountStep::PhonePassword);
            }
            Ok(AccountOutcome::BackupCodes(codes)) => {
                editor.totp_secret = None;
                editor.backup_codes = codes;
                editor.advance(AccountStep::BackupCodes);
            }
            Ok(AccountOutcome::Done) if pending.resend => editor.resent = true,
            Ok(AccountOutcome::Done) => match editor.step {
                AccountStep::SendEmailCode => editor.advance(AccountStep::EmailCode),
                AccountStep::Phone => editor.advance(AccountStep::PhoneCode),
                AccountStep::ResendEmailVerification => editor.resent = true,
                _ => settings.editor = None,
            },
            Ok(AccountOutcome::AccountClosed | AccountOutcome::Refreshed(_)) => {}
        }
        mfa.map(|id| self.cancel_mfa_id(id)).unwrap_or_default()
    }
}

fn mask_email(email: &str) -> String {
    match email.rsplit_once('@') {
        Some((_, domain)) if !domain.is_empty() => format!("*******@{domain}"),
        _ => "*******".into(),
    }
}

fn mask_phone(phone: &str) -> String {
    let mut masked = String::from("********");
    if let Some((byte, _)) = phone.char_indices().rev().nth(3)
        && byte > 0
    {
        masked.push_str(&phone[byte..]);
    }
    masked
}

fn totp_secret() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut random = [0; 32];
    rand::rng().fill_bytes(&mut random);
    random
        .iter()
        .map(|byte| char::from(ALPHABET[usize::from(byte & 31)]))
        .collect()
}

fn prepare(
    editor: &mut AccountEditor,
    [first, second, third]: [String; 3],
) -> Result<AccountOperation, &'static str> {
    use AccountOperation as Op;
    use AccountStep::*;
    let required = |password: &str| {
        if password.is_empty() {
            Err(tr(
                "Enter your current password.",
                "Введите текущий пароль.",
            ))
        } else {
            Ok(())
        }
    };
    let field = first.trim();
    let code = |code: &str| {
        if code.is_empty() {
            Err(tr(
                "Enter the verification code.",
                "Введите код подтверждения.",
            ))
        } else {
            Ok(())
        }
    };
    Ok(match editor.step {
        DisplayName => {
            if field.chars().count() > 32 {
                return Err(tr(
                    "Use at most 32 characters.",
                    "Введите не больше 32 символов.",
                ));
            }
            Op::DisplayName((!field.is_empty()).then(|| field.to_owned()))
        }
        Username => {
            if !(2..=32).contains(&field.len())
                || field.contains("..")
                || !field
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.".contains(&b))
            {
                return Err(tr(
                    "Use 2–32 characters: a–z, 0–9, _ or . with no consecutive dots.",
                    "От 2 до 32 символов: a–z, 0–9, _ или . без двух точек подряд.",
                ));
            }
            required(&second)?;
            Op::Username {
                username: field.into(),
                password: second,
            }
        }
        SendEmailCode => Op::SendEmailCode,
        EmailCode => {
            code(field)?;
            Op::VerifyEmailCode { code: field.into() }
        }
        Email => {
            required(&second)?;
            let valid = field.split_once('@').is_some_and(|(local, domain)| {
                !local.is_empty() && !domain.is_empty() && !domain.contains('@')
            }) && !field.chars().any(char::is_whitespace);
            if !valid {
                return Err(tr(
                    "Enter a valid email address.",
                    "Введите действительный адрес почты.",
                ));
            }
            Op::Email {
                email: field.into(),
                password: second,
                email_token: editor.verification_token.clone(),
            }
        }
        ResendEmailVerification => Op::ResendEmailVerification,
        Phone => {
            let valid = field.strip_prefix('+').is_some_and(|digits| {
                (2..=15).contains(&digits.len())
                    && !digits.starts_with('0')
                    && digits.bytes().all(|b| b.is_ascii_digit())
            });
            if !valid {
                return Err(tr(
                    "Enter + followed by the country code and number, without spaces.",
                    "Введите +, код страны и номер без пробелов.",
                ));
            }
            editor.phone = field.into();
            Op::SendPhoneCode {
                phone: field.into(),
                resend: false,
            }
        }
        PhoneCode => {
            code(field)?;
            Op::VerifyPhoneCode {
                phone: editor.phone.clone(),
                code: field.into(),
            }
        }
        PhonePassword => {
            required(&first)?;
            let Some(phone_token) = editor.verification_token.clone() else {
                return Err(tr(
                    "Verify the phone number first.",
                    "Сначала подтвердите номер телефона.",
                ));
            };
            Op::Phone {
                phone_token,
                password: first,
            }
        }
        RemovePhone => {
            required(&first)?;
            Op::RemovePhone { password: first }
        }
        Password => {
            required(&first)?;
            if second.chars().count() < 8 || second != third {
                return Err(tr(
                    "Enter matching new passwords of at least 8 characters.",
                    "Введите одинаковые новые пароли длиной от 8 символов.",
                ));
            }
            Op::Password {
                password: first,
                new_password: second,
            }
        }
        EnableTotp => {
            required(&second)?;
            if field.len() != 6 || !field.bytes().all(|b| b.is_ascii_digit()) {
                return Err(tr(
                    "Enter the 6-digit code from the app.",
                    "Введите 6-значный код из приложения.",
                ));
            }
            let Some(secret) = editor.totp_secret.clone() else {
                return Err(tr("Open the setup again.", "Откройте настройку заново."));
            };
            Op::EnableTotp {
                secret,
                code: field.into(),
                password: second,
            }
        }
        DisableTotp => {
            let response = field.replace(['-', ' '], "");
            let is_totp = response.len() == 6 && response.bytes().all(|b| b.is_ascii_digit());
            let is_backup = (8..=11).contains(&response.len())
                && response.bytes().all(|b| b.is_ascii_alphanumeric());
            if !is_totp && !is_backup {
                return Err(tr(
                    "Enter a 6-digit code or a backup code.",
                    "Введите 6-значный или резервный код.",
                ));
            }
            Op::DisableTotp { code: response }
        }
        BackupPassword => {
            required(&first)?;
            Op::BackupCodes {
                password: first,
                regenerate: editor.regenerate,
            }
        }
        EnableSms | DisableSms => {
            required(&first)?;
            Op::SmsMfa {
                enabled: editor.step == EnableSms,
                password: first,
            }
        }
        DisableAccount | DeleteAccount => {
            required(&first)?;
            if editor.step == DeleteAccount {
                Op::DeleteAccount { password: first }
            } else {
                Op::DisableAccount { password: first }
            }
        }
        BackupCodes => {
            return Err(tr(
                "Keep these codes somewhere safe.",
                "Сохраните коды в безопасном месте.",
            ));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{AccountSettingsAction as Input, AccountStep::*, *};

    fn account() -> Application {
        let mut app = Application::default();
        app.state.discord_linked = true;
        app.state.discord_online = true;
        app.state.discord_user = Some("1".into());
        app.update_account_details(&Account {
            username: "alice".into(),
            email: Some("alice+tag@example.test".into()),
            email_verified: true,
            phone: Some("+15550101234".into()),
            ..Default::default()
        });
        let (id, operation) = request(app.account_settings_action(Input::Visible(true)));
        assert!(matches!(operation, AccountOperation::Refresh));
        app.account_edited(
            id,
            Ok(AccountOutcome::Refreshed(Account {
                username: "alice".into(),
                email: Some("alice+tag@example.test".into()),
                email_verified: true,
                phone: Some("+15550101234".into()),
                ..Default::default()
            })),
        );
        app
    }

    fn request(effects: Vec<Effect>) -> (u64, AccountOperation) {
        effects
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Backend(Command::Discord(DiscordCommand::EditAccount {
                    id,
                    operation,
                })) => Some((id, operation)),
                _ => None,
            })
            .expect("request sent")
    }

    fn submit(app: &mut Application, values: [&str; 3]) -> (u64, AccountOperation) {
        request(app.account_settings_action(Input::Submit(values.map(str::to_owned))))
    }

    fn step(app: &Application) -> Option<AccountStep> {
        app.state
            .account_settings
            .editor
            .as_ref()
            .map(|editor| editor.step)
    }

    #[test]
    fn account_settings_masks_contacts_and_resets_reveals_on_leave() {
        let mut app = account();
        assert_eq!(
            app.state.account_settings.email_text(),
            "*******@example.test"
        );
        assert_eq!(app.state.account_settings.phone_text(), "********1234");
        app.account_settings_action(Input::RevealEmail);
        app.account_settings_action(Input::RevealPhone);
        assert_eq!(
            app.state.account_settings.email_text(),
            "alice+tag@example.test"
        );
        assert_eq!(app.state.account_settings.phone_text(), "+15550101234");
        app.account_settings_action(Input::Visible(false));
        assert_eq!(
            app.state.account_settings.email_text(),
            "*******@example.test"
        );
        assert_eq!(app.state.account_settings.phone_text(), "********1234");
        assert_eq!(mask_phone("1234"), "********");
        assert_eq!(mask_email("malformed"), "*******");
    }

    #[test]
    fn account_settings_email_and_phone_tokens_stay_with_their_form() {
        let mut app = account();
        app.account_settings_action(Input::Open(Email));
        assert_eq!(step(&app), Some(SendEmailCode));
        let (id, operation) = submit(&mut app, ["", "", ""]);
        assert!(matches!(operation, AccountOperation::SendEmailCode));
        app.account_edited(id, Ok(AccountOutcome::Done));
        assert_eq!(step(&app), Some(EmailCode));
        let (id, operation) = submit(&mut app, ["874201", "", ""]);
        assert!(matches!(
            operation,
            AccountOperation::VerifyEmailCode { .. }
        ));
        app.account_edited(id, Ok(AccountOutcome::EmailToken("email-proof".into())));
        assert_eq!(step(&app), Some(Email));
        let (id, operation) = submit(&mut app, ["new@example.test", "password", ""]);
        assert!(
            matches!(operation, AccountOperation::Email { email_token: Some(proof), .. }
            if proof == "email-proof")
        );
        app.account_edited(id, Ok(AccountOutcome::Done));
        assert_eq!(step(&app), None);

        app.account_settings_action(Input::Open(Phone));
        let (id, _) = submit(&mut app, ["+15550101234", "", ""]);
        app.account_edited(id, Ok(AccountOutcome::Done));
        assert_eq!(step(&app), Some(PhoneCode));
        let (id, operation) = request(app.account_settings_action(Input::Other));
        assert!(matches!(
            operation,
            AccountOperation::SendPhoneCode { resend: true, .. }
        ));
        app.account_edited(id, Ok(AccountOutcome::Done));
        let (id, _) = submit(&mut app, ["521394", "", ""]);
        app.account_settings_action(Input::Close);
        app.account_edited(id, Ok(AccountOutcome::PhoneToken("late-proof".into())));
        app.account_settings_action(Input::Open(Phone));
        assert_eq!(step(&app), Some(Phone));
        let editor = app.state.account_settings.editor.as_ref().unwrap();
        assert!(editor.phone.is_empty() && editor.verification_token.is_none());
    }

    #[test]
    fn account_settings_validates_credentials_and_discards_totp_setup() {
        for (kind, values) in [
            (Username, ["alice..invalid", "password", ""]),
            (Password, ["password", "newpassword", "different"]),
            (Password, ["password", "1234567", "1234567"]),
            (Phone, ["+01 555 010 1234", "", ""]),
            (DisableTotp, ["00000!", "", ""]),
        ] {
            assert!(prepare(&mut AccountEditor::new(kind, 0), values.map(str::to_owned)).is_err());
        }
        let mut app = account();
        app.account_settings_action(Input::Open(EnableTotp));
        let settings = &app.state.account_settings;
        let secret = settings.editor.as_ref().unwrap().totp_secret().unwrap();
        assert_eq!(secret.len(), 32);
        assert!(
            secret
                .bytes()
                .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b))
        );
        assert_eq!(
            settings.totp_uri("alice").as_deref(),
            Some(format!("otpauth://totp/Discord:alice%2Btag%40example.test?secret={secret}&issuer=Discord").as_str()),
        );
        let (id, operation) = submit(&mut app, ["123456", "password", ""]);
        assert!(matches!(operation, AccountOperation::EnableTotp { .. }));
        app.account_edited(
            id,
            Ok(AccountOutcome::BackupCodes(vec![BackupCode {
                code: "00001234".into(),
                consumed: false,
            }])),
        );
        assert_eq!(step(&app), Some(BackupCodes));
        assert!(app.state.account_settings.totp_uri("alice").is_none());
        app.account_settings_action(Input::Visible(false));
        assert!(app.state.account_settings.editor.is_none());
    }

    #[test]
    fn account_edited_error_clears_dangling_mfa_prompt() {
        let mut app = account();
        app.account_settings_action(Input::Open(Username));
        let (req_id, _) = submit(&mut app, ["alice_new", "password", ""]);
        app.account_mfa_required(req_id, 77, vec![chat::MfaMethod::App]);
        assert_eq!(app.state.mfa.len(), 1);
        let effects = app.account_edited(
            req_id,
            Err(AccountError {
                message: "request failed".into(),
                captcha: false,
            }),
        );
        assert!(app.state.mfa.is_empty());
        assert!(app.state.account_settings.mfa.is_none());
        assert!(effects.iter().any(|e| matches!(
            e,
            Effect::Backend(Command::Discord(DiscordCommand::CancelMfa(77)))
        )));
    }
}
