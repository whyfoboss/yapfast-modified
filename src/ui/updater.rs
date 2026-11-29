//! Desktop coordinator for checking, downloading, and installing fork updates
//! from `https://github.com/whyfoboss/yapfast-modified`.

use std::{
    cell::RefCell,
    path::PathBuf,
    rc::{Rc, Weak},
};

use slint::SharedString;
use yapfast_core::runtime::BackgroundTask;

#[cfg(feature = "discord")]
use yapfast_core::yapfast_discord::updater::{AvailableUpdate, UpdateStatus};

#[cfg(feature = "discord")]
use super::shell::Shell;
use super::{Adapter, YapfastWindow};

thread_local! {
    static ACTIVE_ADAPTER: RefCell<Weak<RefCell<Adapter>>> = const { RefCell::new(Weak::new()) };
}

/// Verified downloaded update package waiting to run after the desktop event loop ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingUpdate {
    pub path: PathBuf,
    pub sha256: String,
    pub size: u64,
    pub is_installer: bool,
}

#[derive(Default)]
pub(super) struct UpdaterState {
    pub(super) checking: bool,
    pub(super) downloading: bool,
    generation: u64,
    checking_task: Option<BackgroundTask<()>>,
    install_task: Option<BackgroundTask<()>>,
    #[cfg(feature = "discord")]
    pub(super) available: Option<AvailableUpdate>,
    pub(super) latest_version: SharedString,
    pub(super) status: SharedString,
    pub(super) notes: SharedString,
    pub(super) error: SharedString,
}

impl UpdaterState {
    pub(super) fn apply(&self, window: &YapfastWindow) {
        window.set_update_checking(self.checking);
        window.set_update_downloading(self.downloading);
        #[cfg(feature = "discord")]
        window.set_update_available(cfg!(windows) && self.available.is_some());
        #[cfg(not(feature = "discord"))]
        window.set_update_available(false);
        window.set_update_latest_version(self.latest_version.clone());
        window.set_update_status(self.status.clone());
        window.set_update_notes(self.notes.clone());
        window.set_update_error(self.error.clone());
    }

    /// Cancels any active check or download task and clears in-flight flags so
    /// stale callbacks cannot leave the UI stuck.
    pub(super) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.checking_task = None;
        self.install_task = None;
        self.checking = false;
        self.downloading = false;
    }
}

pub(super) fn start_check(
    adapter_rc: &Rc<RefCell<Adapter>>,
    weak: &slint::Weak<YapfastWindow>,
    manual: bool,
) {
    ACTIVE_ADAPTER.with(|slot| *slot.borrow_mut() = Rc::downgrade(adapter_rc));
    let (runtime, generation) = {
        let mut adapter = adapter_rc.borrow_mut();
        if adapter.updater.checking || adapter.updater.downloading {
            return;
        }
        adapter.updater.generation = adapter.updater.generation.wrapping_add(1);
        let generation = adapter.updater.generation;
        adapter.updater.checking = true;
        adapter.updater.error = SharedString::default();
        #[cfg(feature = "discord")]
        if manual {
            // Clear stale update metadata until the fresh check completes.
            adapter.updater.available = None;
        }
        if manual {
            adapter.updater.status = super::i18n::tr(
                "Checking GitHub Releases...",
                "Проверка релизов на GitHub...",
            )
            .into();
        }
        if let Some(window) = weak.upgrade() {
            adapter.updater.apply(&window);
        }
        (adapter.runtime.clone(), generation)
    };

    let weak_window = weak.clone();

    #[cfg(feature = "discord")]
    let handle = runtime.spawn(async move {
        let result =
            yapfast_core::yapfast_discord::updater::check(env!("CARGO_PKG_VERSION")).await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(adapter_rc) = ACTIVE_ADAPTER.with(|slot| slot.borrow().upgrade()) else {
                return;
            };
            let mut adapter = adapter_rc.borrow_mut();
            if adapter.updater.generation != generation {
                return;
            }
            adapter.updater.checking = false;
            adapter.updater.checking_task = None;
            match result {
                Ok(UpdateStatus::UpToDate { latest, .. }) => {
                    adapter.updater.available = None;
                    adapter.updater.latest_version = latest.as_str().into();
                    adapter.updater.notes = SharedString::default();
                    adapter.updater.status = if manual {
                        if super::i18n::is_ru() {
                            format!("Установлена последняя версия (v{latest}).").into()
                        } else {
                            format!("You are running the latest version (v{latest}).").into()
                        }
                    } else {
                        SharedString::default()
                    };
                }
                Ok(UpdateStatus::Available(update)) => {
                    adapter.updater.latest_version = update.version.as_str().into();
                    adapter.updater.status = if super::i18n::is_ru() {
                        if cfg!(windows) {
                            format!("Доступно обновление: Yapfast v{}", update.version).into()
                        } else {
                            format!(
                                "Доступно обновление: Yapfast v{} (автоустановка поддерживается только на Windows).",
                                update.version
                            )
                            .into()
                        }
                    } else if cfg!(windows) {
                        format!("Update available: Yapfast v{}", update.version).into()
                    } else {
                        format!(
                            "Update available: Yapfast v{} (automatic installation is Windows-only).",
                            update.version
                        )
                        .into()
                    };
                    adapter.updater.notes = update.notes.as_str().into();
                    adapter.updater.available = Some(update);
                }
                Ok(UpdateStatus::NoCompatibleAsset { latest, .. }) => {
                    adapter.updater.available = None;
                    adapter.updater.latest_version = latest.as_str().into();
                    adapter.updater.notes = SharedString::default();
                    adapter.updater.status = if manual {
                        if super::i18n::is_ru() {
                            format!(
                                "Тег Yapfast v{latest} уже создан на GitHub, но установщик Windows ещё не прикреплён."
                            )
                            .into()
                        } else {
                            format!(
                                "Yapfast v{latest} is tagged on GitHub, but no Windows installer asset is attached yet."
                            )
                            .into()
                        }
                    } else {
                        SharedString::default()
                    };
                }
                Err(error) => {
                    adapter.updater.available = None;
                    if manual {
                        adapter.updater.error = if super::i18n::is_ru() {
                            format!("Ошибка проверки обновлений: {error}").into()
                        } else {
                            format!("Update check failed: {error}").into()
                        };
                        adapter.updater.status = SharedString::default();
                    }
                    tracing::debug!(%error, "background update check failed");
                }
            }
            if let Some(window) = weak_window.upgrade() {
                adapter.updater.apply(&window);
            }
        });
    });

    #[cfg(not(feature = "discord"))]
    let handle = runtime.spawn(async move {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(adapter_rc) = ACTIVE_ADAPTER.with(|slot| slot.borrow().upgrade()) {
                let mut adapter = adapter_rc.borrow_mut();
                if adapter.updater.generation != generation {
                    return;
                }
                adapter.updater.checking = false;
                adapter.updater.checking_task = None;
                if manual {
                    adapter.updater.status = super::i18n::tr(
                        "Updates require a release build with networking.",
                        "Для обновлений нужна релизная сборка с сетью.",
                    )
                    .into();
                }
                if let Some(window) = weak_window.upgrade() {
                    adapter.updater.apply(&window);
                }
            }
        });
    });

    // Retain the task handle in `UpdaterState` so dropping it does not abort the request.
    adapter_rc.borrow_mut().updater.checking_task = Some(handle);
}

pub(super) fn start_install(adapter_rc: &Rc<RefCell<Adapter>>, weak: &slint::Weak<YapfastWindow>) {
    ACTIVE_ADAPTER.with(|slot| *slot.borrow_mut() = Rc::downgrade(adapter_rc));
    if !cfg!(windows) {
        let mut adapter = adapter_rc.borrow_mut();
        adapter.updater.error = super::i18n::tr(
            "Automatic update installation is only supported on Windows.",
            "Автоматическая установка обновлений поддерживается только на Windows.",
        )
        .into();
        if let Some(window) = weak.upgrade() {
            adapter.updater.apply(&window);
        }
        return;
    }
    #[cfg(feature = "discord")]
    {
        let (asset, version, updates_dir, runtime, generation) = {
            let mut adapter = adapter_rc.borrow_mut();
            if adapter.updater.checking || adapter.updater.downloading {
                return;
            }
            let Some(update) = adapter.updater.available.clone() else {
                return;
            };
            adapter.updater.generation = adapter.updater.generation.wrapping_add(1);
            let generation = adapter.updater.generation;
            adapter.updater.downloading = true;
            adapter.updater.error = SharedString::default();
            adapter.updater.status = if super::i18n::is_ru() {
                format!("Скачивание Yapfast v{}...", update.version).into()
            } else {
                format!("Downloading Yapfast v{}...", update.version).into()
            };
            if let Some(window) = weak.upgrade() {
                adapter.updater.apply(&window);
            }
            (
                update.asset,
                update.version,
                adapter.root.join("updates"),
                adapter.runtime.clone(),
                generation,
            )
        };

        let weak_window = weak.clone();
        let expected_sha256 = asset.sha256.clone();
        let expected_size = asset.size;
        let is_installer = asset.is_installer;
        let handle = runtime.spawn(async move {
            let result =
                yapfast_core::yapfast_discord::updater::download(&asset, &updates_dir).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(adapter_rc) = ACTIVE_ADAPTER.with(|slot| slot.borrow().upgrade()) else {
                    return;
                };
                {
                    let adapter = adapter_rc.borrow();
                    if adapter.updater.generation != generation {
                        return;
                    }
                }
                match result {
                    Ok(path) => {
                        {
                            let mut adapter = adapter_rc.borrow_mut();
                            adapter.updater.downloading = false;
                            adapter.updater.install_task = None;
                            adapter.updater.status = if super::i18n::is_ru() {
                                format!("Установка Yapfast v{version} и перезапуск...").into()
                            } else {
                                format!("Installing Yapfast v{version} and restarting...").into()
                            };
                            if let Some(window) = weak_window.upgrade() {
                                adapter.updater.apply(&window);
                            }
                        }
                        Shell::request_install_update(PendingUpdate {
                            path,
                            sha256: expected_sha256,
                            size: expected_size,
                            is_installer,
                        });
                    }
                    Err(error) => {
                        let mut adapter = adapter_rc.borrow_mut();
                        adapter.updater.downloading = false;
                        adapter.updater.install_task = None;
                        adapter.updater.status = SharedString::default();
                        adapter.updater.error = if super::i18n::is_ru() {
                            format!("Ошибка загрузки обновления: {error}").into()
                        } else {
                            format!("Update download failed: {error}").into()
                        };
                        if let Some(window) = weak_window.upgrade() {
                            adapter.updater.apply(&window);
                        }
                    }
                }
            });
        });
        adapter_rc.borrow_mut().updater.install_task = Some(handle);
    }
    #[cfg(not(feature = "discord"))]
    let _ = (adapter_rc, weak);
}

#[cfg(any(all(windows, feature = "discord"), test))]
struct LaunchSpec {
    script: &'static str,
    args_json: String,
    error_log: PathBuf,
}

#[cfg(any(all(windows, feature = "discord"), test))]
fn build_launch_spec(
    pending: &PendingUpdate,
    restart_args: &[String],
) -> anyhow::Result<LaunchSpec> {
    let args_json = serde_json::to_string(restart_args)?;
    let error_log = pending
        .path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("last-install-error.txt");
    // Pass all paths and restart arguments via environment variables rather than
    // interpolating into shell syntax so spaces or special characters cannot inject commands.
    let script = if pending.is_installer {
        concat!(
            "$ErrorActionPreference='Stop'; ",
            "$p=$env:YAPFAST_UPDATE_PID; ",
            "if ($p) { Wait-Process -Id ([int]$p) -ErrorAction SilentlyContinue }; ",
            "$inst=$env:YAPFAST_UPDATE_PKG; ",
            "$exe=$env:YAPFAST_UPDATE_EXE; ",
            "$errLog=$env:YAPFAST_UPDATE_ERR; ",
            "$restartArgs=@(); if ($env:YAPFAST_UPDATE_ARGS) { $parsed = $env:YAPFAST_UPDATE_ARGS | ConvertFrom-Json; if ($parsed) { $restartArgs = @($parsed) } }; ",
            "$proc = Start-Process -FilePath $inst -ArgumentList '/SILENT','/CLOSEAPPLICATIONS','/SUPPRESSMSGBOXES' -Wait -PassThru; ",
            "if ($proc.ExitCode -ne 0) { Set-Content -LiteralPath $errLog -Value ('Installer exited with code ' + $proc.ExitCode) -Encoding UTF8; exit $proc.ExitCode }; ",
            "if (Test-Path -LiteralPath $exe) { if ($restartArgs.Count -gt 0) { Start-Process -FilePath $exe -ArgumentList $restartArgs } else { Start-Process -FilePath $exe } }"
        )
    } else {
        concat!(
            "$ErrorActionPreference='Stop'; ",
            "$p=$env:YAPFAST_UPDATE_PID; ",
            "if ($p) { Wait-Process -Id ([int]$p) -ErrorAction SilentlyContinue }; ",
            "$pkg=$env:YAPFAST_UPDATE_PKG; ",
            "$exe=$env:YAPFAST_UPDATE_EXE; ",
            "$errLog=$env:YAPFAST_UPDATE_ERR; ",
            "$bak=$exe + '.bak'; ",
            "$restartArgs=@(); if ($env:YAPFAST_UPDATE_ARGS) { $parsed = $env:YAPFAST_UPDATE_ARGS | ConvertFrom-Json; if ($parsed) { $restartArgs = @($parsed) } }; ",
            "try { ",
            "  Copy-Item -LiteralPath $exe -Destination $bak -Force; ",
            "  Copy-Item -LiteralPath $pkg -Destination $exe -Force; ",
            "  Remove-Item -LiteralPath $bak -Force -ErrorAction SilentlyContinue; ",
            "} catch { ",
            "  if (Test-Path -LiteralPath $bak) { Copy-Item -LiteralPath $bak -Destination $exe -Force -ErrorAction SilentlyContinue }; ",
            "  Set-Content -LiteralPath $errLog -Value ($_ | Out-String) -Encoding UTF8; ",
            "  exit 1 ",
            "}; ",
            "if (Test-Path -LiteralPath $exe) { if ($restartArgs.Count -gt 0) { Start-Process -FilePath $exe -ArgumentList $restartArgs } else { Start-Process -FilePath $exe } }"
        )
    };
    Ok(LaunchSpec {
        script,
        args_json,
        error_log,
    })
}

/// Re-verifies `pending` on disk and launches the verified Windows installer or
/// standalone binary after Yapfast releases its tray icon, instance lock, and files.
#[cfg(all(windows, feature = "discord"))]
pub fn launch_installer(pending: PendingUpdate, restart_args: &[String]) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;

    yapfast_core::yapfast_discord::updater::verify_package_file(
        &pending.path,
        &pending.sha256,
        pending.size,
    )?;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let current_exe = std::env::current_exe()?;
    let spec = build_launch_spec(&pending, restart_args)?;

    std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-WindowStyle",
            "Hidden",
            "-Command",
            spec.script,
        ])
        .env("YAPFAST_UPDATE_PID", std::process::id().to_string())
        .env("YAPFAST_UPDATE_PKG", &pending.path)
        .env("YAPFAST_UPDATE_EXE", &current_exe)
        .env("YAPFAST_UPDATE_ARGS", &spec.args_json)
        .env("YAPFAST_UPDATE_ERR", &spec.error_log)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    Ok(())
}

#[cfg(all(windows, not(feature = "discord")))]
pub fn launch_installer(_pending: PendingUpdate, _restart_args: &[String]) -> anyhow::Result<()> {
    anyhow::bail!("self-update verification requires a build with Discord networking enabled")
}

#[cfg(not(windows))]
pub fn launch_installer(_pending: PendingUpdate, _restart_args: &[String]) -> anyhow::Result<()> {
    anyhow::bail!("self-update installer launch is currently implemented for Windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updater_state_cancel_resets_flags_and_bumps_generation() {
        let runtime = yapfast_core::runtime::BackgroundRuntime::new().unwrap();
        let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
        let mut state = UpdaterState {
            checking: true,
            downloading: true,
            generation: 1,
            checking_task: Some(runtime.spawn(async move {
                let _guard = tx;
                std::future::pending::<()>().await;
            })),
            ..Default::default()
        };
        assert_eq!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        state.cancel();
        assert!(!state.checking);
        assert!(!state.downloading);
        assert_eq!(state.generation, 2);
        assert!(state.checking_task.is_none());
        // Dropping the BackgroundTask aborts the spawned work and drops `tx`.
        let closed = runtime.block_on(rx);
        assert!(closed.is_err());
    }

    #[test]
    fn build_launch_spec_preserves_data_dir_and_handles_installer_and_portable() {
        let dir = tempfile::tempdir().unwrap();
        let installer = PendingUpdate {
            path: dir.path().join("Yapfast-0.4.2-windows-x64-setup.exe"),
            sha256: "0".repeat(64),
            size: 128,
            is_installer: true,
        };
        let args = vec![
            "--data-dir".to_owned(),
            r"C:\Users\Test User\Yapfast Data".to_owned(),
        ];
        let spec = build_launch_spec(&installer, &args).unwrap();
        assert!(spec.script.contains("$proc.ExitCode -ne 0"));
        assert!(spec.script.contains("YAPFAST_UPDATE_ARGS"));
        assert!(spec.error_log.ends_with("last-install-error.txt"));
        let decoded: Vec<String> = serde_json::from_str(&spec.args_json).unwrap();
        assert_eq!(decoded, args);

        let portable = PendingUpdate {
            is_installer: false,
            ..installer
        };
        let spec = build_launch_spec(&portable, &args).unwrap();
        assert!(spec.script.contains(".bak"));
        assert!(spec.script.contains("catch"));
    }

    #[cfg(all(windows, feature = "discord"))]
    #[test]
    fn launch_installer_rejects_tampered_file_before_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Yapfast-0.4.2-windows-x64-setup.exe");
        std::fs::write(&path, b"MZtampered").unwrap();
        let pending = PendingUpdate {
            path,
            sha256: "f".repeat(64),
            size: 10,
            is_installer: true,
        };
        let err = launch_installer(pending, &[]).unwrap_err();
        assert!(err.to_string().contains("SHA-256"));
    }
}
