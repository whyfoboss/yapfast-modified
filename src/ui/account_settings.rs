use super::*;
use yapfast_core::application::account_settings::{AccountSettingsAction as Input, AccountStep};

fn step(ui: AccountEditStep) -> Option<AccountStep> {
    Some(match ui {
        AccountEditStep::Closed => return None,
        AccountEditStep::DisplayName => AccountStep::DisplayName,
        AccountEditStep::Username => AccountStep::Username,
        AccountEditStep::SendEmailCode => AccountStep::SendEmailCode,
        AccountEditStep::EmailCode => AccountStep::EmailCode,
        AccountEditStep::Email => AccountStep::Email,
        AccountEditStep::ResendEmailVerification => AccountStep::ResendEmailVerification,
        AccountEditStep::Phone => AccountStep::Phone,
        AccountEditStep::PhoneCode => AccountStep::PhoneCode,
        AccountEditStep::PhonePassword => AccountStep::PhonePassword,
        AccountEditStep::RemovePhone => AccountStep::RemovePhone,
        AccountEditStep::Password => AccountStep::Password,
        AccountEditStep::EnableTotp => AccountStep::EnableTotp,
        AccountEditStep::DisableTotp => AccountStep::DisableTotp,
        AccountEditStep::BackupPassword => AccountStep::BackupPassword,
        AccountEditStep::BackupCodes => AccountStep::BackupCodes,
        AccountEditStep::EnableSms => AccountStep::EnableSms,
        AccountEditStep::DisableSms => AccountStep::DisableSms,
        AccountEditStep::DisableAccount => AccountStep::DisableAccount,
        AccountEditStep::DeleteAccount => AccountStep::DeleteAccount,
    })
}

fn view_step(step: AccountStep) -> AccountEditStep {
    match step {
        AccountStep::DisplayName => AccountEditStep::DisplayName,
        AccountStep::Username => AccountEditStep::Username,
        AccountStep::SendEmailCode => AccountEditStep::SendEmailCode,
        AccountStep::EmailCode => AccountEditStep::EmailCode,
        AccountStep::Email => AccountEditStep::Email,
        AccountStep::ResendEmailVerification => AccountEditStep::ResendEmailVerification,
        AccountStep::Phone => AccountEditStep::Phone,
        AccountStep::PhoneCode => AccountEditStep::PhoneCode,
        AccountStep::PhonePassword => AccountEditStep::PhonePassword,
        AccountStep::RemovePhone => AccountEditStep::RemovePhone,
        AccountStep::Password => AccountEditStep::Password,
        AccountStep::EnableTotp => AccountEditStep::EnableTotp,
        AccountStep::DisableTotp => AccountEditStep::DisableTotp,
        AccountStep::BackupPassword => AccountEditStep::BackupPassword,
        AccountStep::BackupCodes => AccountEditStep::BackupCodes,
        AccountStep::EnableSms => AccountEditStep::EnableSms,
        AccountStep::DisableSms => AccountEditStep::DisableSms,
        AccountStep::DisableAccount => AccountEditStep::DisableAccount,
        AccountStep::DeleteAccount => AccountEditStep::DeleteAccount,
    }
}

pub(super) fn bind(window: &YapfastWindow, adapter: &Rc<RefCell<Adapter>>) {
    let act = |input: fn() -> Input| {
        let adapter = Rc::downgrade(adapter);
        let weak = window.as_weak();
        move || {
            if let (Some(adapter), Some(window)) = (adapter.upgrade(), weak.upgrade()) {
                adapter
                    .borrow_mut()
                    .action(&window, Action::AccountSettings(input()));
            }
        }
    };
    window.on_account_settings_refresh(act(|| Input::Refresh));
    window.on_account_settings_email(act(|| Input::RevealEmail));
    window.on_account_settings_phone(act(|| Input::RevealPhone));
    window.on_account_settings_close_editor(act(|| Input::Close));
    window.on_account_settings_other(act(|| Input::Other));
    window.on_account_settings_browser(act(|| Input::OpenBrowser));
    {
        let adapter = Rc::downgrade(adapter);
        let weak = window.as_weak();
        window.on_account_settings_visibility(move |visible| {
            if let (Some(adapter), Some(window)) = (adapter.upgrade(), weak.upgrade()) {
                adapter
                    .borrow_mut()
                    .action(&window, Action::AccountSettings(Input::Visible(visible)));
            }
        });
    }
    {
        let adapter = Rc::downgrade(adapter);
        let weak = window.as_weak();
        window.on_account_settings_open_editor(move |kind| {
            if let (Some(adapter), Some(window), Some(step)) =
                (adapter.upgrade(), weak.upgrade(), step(kind))
            {
                adapter
                    .borrow_mut()
                    .action(&window, Action::AccountSettings(Input::Open(step)));
            }
        });
    }
    {
        let adapter = Rc::downgrade(adapter);
        let weak = window.as_weak();
        window.on_account_settings_submit(move |first, second, third| {
            if let (Some(adapter), Some(window)) = (adapter.upgrade(), weak.upgrade()) {
                adapter.borrow_mut().action(
                    &window,
                    Action::AccountSettings(Input::Submit([
                        first.to_string(),
                        second.to_string(),
                        third.to_string(),
                    ])),
                );
            }
        });
    }
    let adapter = Rc::downgrade(adapter);
    let weak = window.as_weak();
    window.on_account_settings_copy_codes(move || {
        if let (Some(adapter), Some(window)) = (adapter.upgrade(), weak.upgrade())
            && window.get_account_editor_open()
        {
            let codes = adapter
                .borrow()
                .app
                .state
                .account_settings
                .editor
                .as_ref()
                .map(|editor| {
                    editor
                        .backup_codes
                        .iter()
                        .filter(|code| !code.consumed)
                        .map(|code| code.code.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                });
            if let Some(codes) = codes
                && !codes.is_empty()
            {
                window.invoke_copy_text(codes.into());
            }
        }
    });
}

fn localized_error(error: &str) -> &str {
    if !super::i18n::is_ru() {
        return error;
    }
    match error {
        "Discord answered for another account." => "Discord ответил данными другой учётной записи.",
        "Discord gave no token for the verified email." => {
            "Discord не выдал токен для подтверждённого адреса почты."
        }
        "Discord gave no token for the verified phone." => {
            "Discord не выдал токен для подтверждённого номера телефона."
        }
        "Discord did not return an account." => "Discord не вернул данные учётной записи.",
        "Discord asked for a captcha. Continue in the browser." => {
            "Discord требует пройти CAPTCHA. Продолжите в браузере."
        }
        _ => error,
    }
}

pub(super) fn show(window: &YapfastWindow, state: &AppState) {
    let active = window.get_account_section_active();
    window.set_account_discord_online(state.discord_online && !state.switching_account);
    let settings = &state.account_settings;
    let current = window.get_account_settings_details();
    let details = if active {
        AccountSettingsDetails {
            name: settings.name.as_str().into(),
            display_name: settings.global_name.as_deref().unwrap_or_default().into(),
            email: settings.email_text().into(),
            phone: settings.phone_text().into(),
            email_verified: settings.email_verified,
            email_revealed: settings.email_revealed,
            phone_revealed: settings.phone_revealed,
            mfa_enabled: settings.mfa_enabled,
            sms_mfa_enabled: settings.sms_mfa_enabled,
            busy: settings.busy(),
            error: localized_error(settings.error.as_deref().unwrap_or_default()).into(),
        }
    } else {
        AccountSettingsDetails::default()
    };
    if current != details {
        window.set_account_settings_details(details);
    }
    let shown = window.get_account_editor_view();
    let Some(editor) = settings.editor.as_ref().filter(|_| active) else {
        if shown.step != AccountEditStep::Closed {
            window.set_account_editor_view(AccountEditorView::default());
            window.set_account_editor_secret(SharedString::default());
            window.set_account_editor_qr(slint::Image::default());
            window.set_account_editor_recovery(ModelRc::default());
        }
        return;
    };
    let username = state.account_username.as_deref().unwrap_or_default();
    let view = AccountEditorView {
        step: view_step(editor.step),
        revision: editor.revision,
        initial_value: match editor.step {
            AccountStep::DisplayName => settings.global_name.as_deref().unwrap_or_default().into(),
            AccountStep::Username => username.into(),
            _ => SharedString::default(),
        },
        busy: settings.busy(),
        error: localized_error(editor.error.as_deref().unwrap_or_default()).into(),
        captcha: editor.captcha,
        resent: editor.resent,
        regenerate: editor.regenerate,
    };
    if shown.step != view.step || shown.revision != view.revision {
        window.set_account_editor_secret(editor.totp_secret().unwrap_or_default().into());
        window.set_account_editor_qr(
            settings
                .totp_uri(username)
                .as_deref()
                .and_then(qr_code)
                .unwrap_or_default(),
        );
        window.set_account_editor_recovery(ModelRc::new(VecModel::from(
            editor
                .backup_codes
                .iter()
                .map(|code| RecoveryCode {
                    code: code.code.as_str().into(),
                    consumed: code.consumed,
                })
                .collect::<Vec<_>>(),
        )));
    }
    if shown != view {
        window.set_account_editor_view(view);
    }
}
