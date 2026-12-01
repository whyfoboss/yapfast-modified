//! Linking a Discord account by QR code, or by a token the person pastes,
//! beside the chat backend, so a build without Matrix can link before
//! anything else runs. The login goes into the OS credential store; see
//! `yapfast_discord::remote_auth`.

use tokio::sync::mpsc::{self, UnboundedReceiver};
use yapfast_discord::{
    api::{Api, Refused},
    remote_auth::{self, Step, Stopped},
    token,
};

use crate::runtime::{BackgroundRuntime, BackgroundTask};

/// How linking goes, for [`crate::application::Application::linking`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    /// The code to show, as the address it carries.
    Code(String),
    /// Someone scanned it, by their username, and confirms on their phone.
    Scanned(String),
    /// Discord wants a captcha solved, on the page at this address.
    Captcha(String),
    /// Confirmation reached this run. The UI commits it only while still current.
    Verified(VerifiedAccount),
    /// The account is linked and its login saved.
    Linked(yapfast_discord::token::SavedAccount),
    /// The code expired before anyone confirmed it.
    Expired,
    Failed(String),
}

#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedAccount {
    account: token::SavedAccount,
    secret: String,
}

impl std::fmt::Debug for VerifiedAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedAccount").finish_non_exhaustive()
    }
}

impl VerifiedAccount {
    pub fn save(self, activate: bool) -> anyhow::Result<token::SavedAccount> {
        token::store_linked_account(self.account.clone(), &self.secret, activate)?;
        Ok(self.account)
    }
}

/// Starts linking an account on `runtime`: by QR code, or with `token`
/// when the person pasted one. Its progress arrives on the receiver until it
/// ends, and dropping the task stops it.
pub fn start(
    runtime: &BackgroundRuntime,
    token: Option<String>,
) -> (BackgroundTask<()>, UnboundedReceiver<Progress>) {
    let (sender, progress) = mpsc::unbounded_channel();
    let report = move |step| {
        let _ = sender.send(step);
    };
    let task = match token {
        Some(token) => runtime.spawn(with_token(token, report)),
        None => runtime.spawn(run(report)),
    };
    (task, progress)
}

fn saved_from_user(user: &yapfast_discord::api::User) -> yapfast_discord::token::SavedAccount {
    yapfast_discord::token::SavedAccount {
        id: user.id.clone(),
        name: user.display_name().to_owned(),
        username: user.username.clone(),
        avatar: Some(user.avatar_url()),
    }
}

/// Links the account a pasted token belongs to, once Discord accepts it.
async fn with_token(token: String, progress: impl Fn(Progress)) {
    let token = match token::clean(&token) {
        Ok(token) => token,
        Err(error) => return progress(Progress::Failed(error.to_string())),
    };
    let checked = async {
        let api = Api::new(token.clone())?;
        api.learn_build_number().await;
        let user = api.me().await?;
        anyhow::Ok(VerifiedAccount {
            account: saved_from_user(&user),
            secret: token,
        })
    };
    progress(match checked.await {
        Ok(account) => Progress::Verified(account),
        Err(error) => match error.downcast_ref::<Refused>() {
            Some(Refused(status)) if status.as_u16() == 401 => Progress::Failed(
                crate::clock::tr(
                    "Discord didn't accept that token.",
                    "Discord не принял этот токен.",
                )
                .into(),
            ),
            _ => {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "could not link Discord by token"
                );
                Progress::Failed(format!(
                    "{} {error}",
                    crate::clock::tr(
                        "Yapfast couldn't link Discord:",
                        "Yapfast не удалось привязать Discord:",
                    )
                ))
            }
        },
    });
}

/// Links an account, telling `progress` how it goes until it ends.
async fn run(progress: impl Fn(Progress)) {
    let linked = remote_auth::link(|step| {
        progress(match step {
            Step::Code(address) => Progress::Code(address),
            Step::Scanned { name, .. } => Progress::Scanned(name),
            Step::Captcha(page) => Progress::Captcha(page),
        })
    })
    .await;
    let stored = match linked {
        Ok(token) => match Api::new(token.clone()) {
            Ok(api) => {
                api.learn_build_number().await;
                api.me().await.map(|user| VerifiedAccount {
                    account: saved_from_user(&user),
                    secret: token,
                })
            }
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    progress(match stored {
        Ok(account) => Progress::Verified(account),
        Err(error) => match error.downcast_ref::<Stopped>() {
            Some(Stopped::Expired) => Progress::Expired,
            Some(stopped) => Progress::Failed(stopped.to_string()),
            None => {
                tracing::warn!(error = format!("{error:#}"), "could not link Discord");
                Progress::Failed(format!(
                    "{} {error}",
                    crate::clock::tr(
                        "Yapfast couldn't link Discord:",
                        "Yapfast не удалось привязать Discord:",
                    )
                ))
            }
        },
    });
}
