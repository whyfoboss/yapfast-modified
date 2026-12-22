//! Opens web pages in the browser people chose.

/// Opens `page` in the default browser if it is a safe web address, and logs
/// why if it was refused or couldn't start.
pub(super) fn open(page: &str) {
    if !can_open(page) {
        tracing::warn!("refused to open an unsafe link in the browser");
        return;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    match xdg_open(page) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return tracing::warn!(%error, "could not open a page in the browser"),
        Ok(()) => return,
    }
    if let Err(error) = webbrowser::open(page) {
        tracing::warn!(%error, "could not open a page in the browser");
    }
}

/// Reveals a local saved file in the OS file manager (selecting the file on
/// Windows/macOS, or opening its parent folder if the file is unavailable or
/// on platforms without a standard file-selection launcher).
#[cfg_attr(test, allow(dead_code))]
pub(super) fn reveal_in_file_manager(path: &std::path::Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        if path.exists()
            && let Some(arg) = windows_explorer_select_arg(path)
        {
            if let Err(error) = Command::new("explorer.exe")
                .raw_arg(&arg)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                tracing::warn!(%error, "could not reveal file in Explorer");
            }
            return;
        }
        if let Some(dir) = path.parent().filter(|p| p.is_dir())
            && let Some(clean_dir) = normalize_windows_path(dir)
            && let Err(error) = Command::new("explorer.exe")
                .arg(&clean_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        {
            tracing::warn!(%error, "could not open folder in Explorer");
        }
    }

    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};
        let mut cmd = Command::new("open");
        if path.exists() {
            cmd.arg("-R").arg(path);
        } else if let Some(dir) = path.parent().filter(|p| p.is_dir()) {
            cmd.arg(dir);
        } else {
            return;
        }
        if let Err(error) = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            tracing::warn!(%error, "could not reveal file in Finder");
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = if path.is_dir() {
            Some(path)
        } else {
            path.parent().filter(|p| p.is_dir())
        };
        if let Some(dir) = target.and_then(|p| p.to_str()) {
            if let Err(error) = xdg_open(dir) {
                tracing::warn!(%error, "could not open folder in file manager");
            }
        }
    }
}

#[cfg(any(windows, test))]
fn normalize_windows_path(path: &std::path::Path) -> Option<String> {
    let raw = path.to_str()?;
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    let normalized = stripped.replace('/', "\\");
    if normalized.is_empty()
        || normalized.contains('"')
        || normalized.chars().any(|c| c.is_control())
    {
        return None;
    }
    Some(normalized)
}

#[cfg(any(windows, test))]
fn windows_explorer_select_arg(path: &std::path::Path) -> Option<String> {
    let normalized = normalize_windows_path(path)?;
    Some(format!("/select,\"{normalized}\""))
}

fn can_open(page: &str) -> bool {
    yapfast_core::links::openable(page)
}

/// Starts `xdg-open` without `LD_LIBRARY_PATH`: the libraries Yapfast was
/// started to find, as from its development shell or a Nix wrapper, are
/// other versions than the browser's, and Firefox exits at once on them.
/// A thread waits for `xdg-open`, which waits for a browser that wasn't
/// running yet, so a failure shows in the log.
#[cfg(all(unix, not(target_os = "macos")))]
fn xdg_open(page: &str) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("xdg-open")
        .arg(page)
        .env_remove("LD_LIBRARY_PATH")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::Builder::new()
        .name("xdg-open".into())
        .spawn(move || match child.wait() {
            Ok(status) if !status.success() => {
                tracing::warn!(%status, "the browser did not open a page");
            }
            Err(error) => tracing::warn!(%error, "could not wait for the browser"),
            Ok(_) => {}
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::can_open;

    #[test]
    fn allows_only_clean_http_links() {
        assert!(can_open("https://discord.com/invite/abc"));
        assert!(can_open("http://localhost:8080/callback"));
        assert!(!can_open("file:///C:/Windows/System32/calc.exe"));
        assert!(!can_open("ms-msdt:/id"));
        assert!(!can_open("javascript:alert(1)"));
        assert!(!can_open(r"\\attacker\share\payload.exe"));
        assert!(!can_open("https://discord.com@evil.example/"));
        assert!(!can_open("https://example.com/\u{202e}gnp.exe"));
        assert!(!can_open("https://example.com/\n"));
    }

    #[test]
    fn windows_explorer_select_arg_handles_spaces_slashes_and_verbatim_prefix() {
        use std::path::Path;
        assert_eq!(
            super::windows_explorer_select_arg(Path::new(
                r"C:\Users\whyfo\Videos\Yapfast Clips\clip-20261213.mp4"
            ))
            .as_deref(),
            Some(r#"/select,"C:\Users\whyfo\Videos\Yapfast Clips\clip-20261213.mp4""#)
        );
        assert_eq!(
            super::windows_explorer_select_arg(Path::new(
                r"\\?\C:/Users/whyfo/Videos/Yapfast Clips/clip.mp4"
            ))
            .as_deref(),
            Some(r#"/select,"C:\Users\whyfo\Videos\Yapfast Clips\clip.mp4""#)
        );
        assert!(super::windows_explorer_select_arg(Path::new("C:\\bad\"quote\\a.mp4")).is_none());
        assert!(super::windows_explorer_select_arg(Path::new("C:\\bad\nline\\a.mp4")).is_none());
    }
}
