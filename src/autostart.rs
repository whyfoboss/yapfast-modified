//! Starting Yapfast when the person signs in to their computer: a value in the
//! registry's Run key on Windows, an XDG autostart entry on Linux. The entry is
//! the setting, so one turned off in Task Manager, or a deleted file, shows as
//! off in Settings too.

use std::path::PathBuf;

/// Whether this platform can start Yapfast at sign-in.
pub const SUPPORTED: bool = cfg!(any(target_os = "linux", windows));

/// How Yapfast starts when the person signs in to their computer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Off,
    Window,
    Minimized,
}

/// The name the entry goes by: the Run key's value, and the Inno Setup
/// installer's, which writes the same one.
#[cfg(windows)]
const NAME: &str = "Yapfast";

/// How Yapfast starts when the person signs in.
pub fn mode() -> Mode {
    platform::mode()
}

/// Whether autostart is registered but disabled by Windows Task Manager / desktop config.
pub fn disabled_by_system() -> bool {
    platform::disabled_by_system()
}

/// Starts Yapfast at sign-in with `mode`, or stops it when `Mode::Off`.
pub fn set(mode: Mode) -> std::io::Result<()> {
    if mode != Mode::Off && is_ephemeral_run(std::env::args()) {
        return Err(std::io::Error::other(
            "Autostart cannot be changed during a preview or smoke-test run.",
        ));
    }
    match mode {
        Mode::Off => platform::remove(),
        Mode::Window | Mode::Minimized => platform::write(&command(mode)?),
    }
}

/// Points an entry at this Yapfast, after its folder moved or an update, unless
/// this process was started for a test/isolated `--data-dir` or preview run.
pub fn refresh() {
    if !should_refresh_system_integrations(std::env::args()) {
        return;
    }
    let current = mode();
    if current != Mode::Off
        && let Err(error) = set(current)
    {
        tracing::warn!(%error, "could not update starting at sign-in");
    }
}

fn is_ephemeral_run(args: impl IntoIterator<Item = String>) -> bool {
    args.into_iter()
        .any(|arg| matches!(arg.as_str(), "--preview" | "--smoke-test"))
}

pub(crate) fn should_refresh_system_integrations(args: impl IntoIterator<Item = String>) -> bool {
    !args.into_iter().any(|arg| {
        matches!(arg.as_str(), "--data-dir" | "--preview" | "--smoke-test")
            || arg.starts_with("--data-dir=")
    })
}

/// What starts Yapfast in `mode`, with the data folder this one uses.
fn command(mode: Mode) -> std::io::Result<Vec<String>> {
    let program = std::env::current_exe()?;
    #[cfg(target_os = "linux")]
    let program = crate::desktop_entry::appimage(&program).unwrap_or(program);
    let mut command = vec![path_text(program)?];
    if mode == Mode::Minimized {
        command.push("--minimized".to_owned());
    }
    let arguments: Vec<String> = std::env::args().collect();
    if let Some(index) = arguments
        .iter()
        .position(|argument| argument == "--data-dir")
        && let Some(folder) = arguments.get(index + 1)
    {
        let folder = std::path::absolute(folder)?;
        command.extend(["--data-dir".to_owned(), path_text(folder)?]);
    }
    Ok(command)
}

/// Infers `Mode::Minimized` vs `Mode::Window` from the first argument after the executable.
#[cfg(any(target_os = "linux", windows, test))]
pub(crate) fn command_mode(command: &str) -> Mode {
    let command = command.trim_start();
    if command.is_empty() {
        return Mode::Off;
    }
    let arguments = if let Some(quoted) = command.strip_prefix('"') {
        let mut escaped = false;
        let end = quoted.find(|character| {
            if escaped {
                escaped = false;
                return false;
            }
            escaped = character == '\\';
            character == '"'
        });
        end.map_or("", |end| &quoted[end + 1..])
    } else {
        command
            .find(char::is_whitespace)
            .map_or("", |end| &command[end..])
    };
    match arguments.split_whitespace().next() {
        Some("--minimized" | "\"--minimized\"" | "--background" | "\"--background\"") => {
            Mode::Minimized
        }
        _ => Mode::Window,
    }
}

pub(crate) fn path_text(path: PathBuf) -> std::io::Result<String> {
    path.into_os_string()
        .into_string()
        .map_err(|path| std::io::Error::other(format!("{} isn't valid Unicode", path.display())))
}

/// One argument of the command line, quoted when it holds a space, as
/// Windows splits a command line into arguments.
#[cfg(any(windows, test))]
pub(crate) fn windows_argument(argument: &str) -> String {
    if !argument.is_empty() && !argument.contains([' ', '\t', '"']) {
        return argument.to_owned();
    }
    windows_quoted(argument)
}

/// The program a command line runs, always quoted as Windows registers one:
/// a protocol handler's, and the `Run` key's, name it that way whatever the
/// path holds, so a path that later gains a space still runs that program
/// rather than a longer name of its own.
#[cfg(any(windows, test))]
pub(crate) fn windows_program(program: &str) -> String {
    windows_quoted(program)
}

/// `argument` quoted and escaped as Windows splits a command line.
#[cfg(any(windows, test))]
fn windows_quoted(argument: &str) -> String {
    // Backslashes count only before a quote, where each is doubled.
    let mut quoted = String::from('"');
    let mut backslashes = 0;
    for character in argument.chars() {
        match character {
            '\\' => backslashes += 1,
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                quoted.push(character);
                backslashes = 0;
            }
        }
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(not(any(target_os = "linux", windows)))]
use none as platform;
#[cfg(windows)]
use windows as platform;

#[cfg(target_os = "linux")]
mod linux {
    use std::path::{Path, PathBuf};

    use super::{Mode, command_mode};
    use crate::desktop_entry;

    pub fn mode() -> Mode {
        config().map_or(Mode::Off, |config| entry_mode(&config))
    }

    pub fn disabled_by_system() -> bool {
        config().is_some_and(|config| entry(&config).exists() && entry_mode(&config) == Mode::Off)
    }

    pub fn write(command: &[String]) -> std::io::Result<()> {
        let config = config().ok_or_else(|| std::io::Error::other("no home folder"))?;
        write_entry(&config, command)
    }

    pub fn remove() -> std::io::Result<()> {
        match config() {
            Some(config) => match std::fs::remove_file(entry(&config)) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                result => result,
            },
            None => Ok(()),
        }
    }

    /// `$XDG_CONFIG_HOME`, or `~/.config`.
    fn config() -> Option<PathBuf> {
        desktop_entry::xdg_home("XDG_CONFIG_HOME", ".config")
    }

    fn entry(config: &Path) -> PathBuf {
        config
            .join("autostart")
            .join(format!("{}.desktop", crate::icon::APP_ID))
    }

    /// The entry is there and not turned off, as desktops turn one off
    /// without deleting it.
    pub(super) fn entry_mode(config: &Path) -> Mode {
        let Ok(entry) = std::fs::read_to_string(entry(config)) else {
            return Mode::Off;
        };
        if entry.lines().any(|line| {
            matches!(
                line.replace(' ', "").as_str(),
                "Hidden=true" | "X-GNOME-Autostart-enabled=false"
            )
        }) {
            return Mode::Off;
        }
        entry
            .lines()
            .find_map(|line| {
                let (key, command) = line.split_once('=')?;
                (key.trim() == "Exec").then(|| command_mode(command))
            })
            .unwrap_or(Mode::Off)
    }

    pub(super) fn write_entry(config: &Path, command: &[String]) -> std::io::Result<()> {
        let exec: Vec<String> = command
            .iter()
            .map(|argument| desktop_entry::quoted(argument))
            .collect();
        let text = format!(
            "[Desktop Entry]\nType=Application\nName=Yapfast\n\
             Comment=Starts Yapfast when you sign in\n\
             Exec={}\nIcon={}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
            exec.join(" "),
            crate::icon::APP_ID,
        );
        desktop_entry::write(&entry(config), text.as_bytes())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn writes_an_entry_that_starts_minimized() {
            let config = tempfile::tempdir().unwrap();
            assert_eq!(entry_mode(config.path()), Mode::Off);
            let command = [
                "/opt/Yapfast Builds/yapfast".to_owned(),
                "--minimized".to_owned(),
                "--data-dir".to_owned(),
                "/home/a/100% $data".to_owned(),
            ];
            write_entry(config.path(), &command).unwrap();
            assert_eq!(entry_mode(config.path()), Mode::Minimized);
            let text = std::fs::read_to_string(entry(config.path())).unwrap();
            assert!(text.contains(
                r#"Exec="/opt/Yapfast Builds/yapfast" --minimized --data-dir "/home/a/100%% \$data""#
            ));
            assert!(text.contains("Name=Yapfast\n"));

            write_entry(config.path(), &["/opt/yapfast".to_owned()]).unwrap();
            assert_eq!(entry_mode(config.path()), Mode::Window);
        }

        #[test]
        fn an_entry_a_desktop_turned_off_is_off() {
            let config = tempfile::tempdir().unwrap();
            write_entry(config.path(), &["yapfast".to_owned()]).unwrap();
            assert_eq!(entry_mode(config.path()), Mode::Window);
            let path = entry(config.path());
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, text.replace("enabled=true", "enabled=false")).unwrap();
            assert_eq!(entry_mode(config.path()), Mode::Off);
            std::fs::write(&path, "[Desktop Entry]\nHidden=true\n").unwrap();
            assert_eq!(entry_mode(config.path()), Mode::Off);
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::io;

    use super::{Mode, command_mode};
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR},
        System::Registry::{
            HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW,
            RegGetValueW, RegSetKeyValueW,
        },
    };

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    /// Where Task Manager's Startup apps page keeps an entry turned off.
    const APPROVED: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

    pub fn mode() -> Mode {
        let Some(run) = query(RUN, RRF_RT_REG_SZ) else {
            return Mode::Off;
        };
        // Its first byte is odd while Task Manager has the entry turned off.
        let off = query(APPROVED, RRF_RT_REG_BINARY)
            .is_some_and(|approved| approved.first().is_some_and(|byte| byte & 1 == 1));
        if off {
            return Mode::Off;
        }
        let command: Vec<u16> = run
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .take_while(|unit| *unit != 0)
            .collect();
        command_mode(&String::from_utf16_lossy(&command))
    }

    pub fn disabled_by_system() -> bool {
        let run = query(RUN, RRF_RT_REG_SZ);
        let off = query(APPROVED, RRF_RT_REG_BINARY)
            .is_some_and(|approved| approved.first().is_some_and(|byte| byte & 1 == 1));
        run.is_some() && off
    }

    pub fn write(command: &[String]) -> io::Result<()> {
        let line: Vec<String> = command
            .iter()
            .enumerate()
            .map(|(at, argument)| match at {
                0 => super::windows_program(argument),
                _ => super::windows_argument(argument),
            })
            .collect();
        let value = wide(&line.join(" "));
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                wide(RUN).as_ptr(),
                wide(super::NAME).as_ptr(),
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            )
        };
        checked(status)?;
        // Turning it on here turns it on in Task Manager too.
        delete(APPROVED)
    }

    pub fn remove() -> io::Result<()> {
        delete(RUN)?;
        delete(APPROVED)
    }

    fn delete(key: &str) -> io::Result<()> {
        let status = unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                wide(key).as_ptr(),
                wide(super::NAME).as_ptr(),
            )
        };
        match status {
            ERROR_FILE_NOT_FOUND => Ok(()),
            status => checked(status),
        }
    }

    /// The entry's value under `key`, if it has one of the `kind` asked for.
    fn query(key: &str, kind: u32) -> Option<Vec<u8>> {
        let (key, name) = (wide(key), wide(super::NAME));
        let mut size = 0u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                kind,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                kind,
                std::ptr::null_mut(),
                data.as_mut_ptr().cast(),
                &mut size,
            )
        };
        (status == ERROR_SUCCESS).then(|| {
            data.truncate(size as usize);
            data
        })
    }

    fn checked(status: WIN32_ERROR) -> io::Result<()> {
        match status {
            ERROR_SUCCESS => Ok(()),
            status => Err(io::Error::from_raw_os_error(status as i32)),
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    /// Writes the current user's registry: run it under Wine with a
    /// throwaway WINEPREFIX, not on a Windows account.
    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        #[ignore = "writes the current user's Run key"]
        fn turns_on_and_off_as_task_manager_sees_it() {
            remove().unwrap();
            assert_eq!(mode(), Mode::Off);
            write(&[
                r"C:\Program Files\Yapfast\yapfast.exe".into(),
                "--minimized".into(),
            ])
            .unwrap();
            assert_eq!(mode(), Mode::Minimized);
            let value = query(RUN, RRF_RT_REG_SZ).unwrap();
            let text: Vec<u16> = value
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .take_while(|&unit| unit != 0)
                .collect();
            assert_eq!(
                String::from_utf16(&text).unwrap(),
                r#""C:\Program Files\Yapfast\yapfast.exe" --minimized"#
            );
            // Task Manager turns it off with an odd first byte.
            let disabled = [3u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            let status = unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    wide(APPROVED).as_ptr(),
                    wide(super::super::NAME).as_ptr(),
                    windows_sys::Win32::System::Registry::REG_BINARY,
                    disabled.as_ptr().cast(),
                    disabled.len() as u32,
                )
            };
            checked(status).unwrap();
            assert_eq!(mode(), Mode::Off);
            assert!(super::disabled_by_system());
            write(&["yapfast.exe".into()]).unwrap();
            assert!(!super::disabled_by_system());
            assert_eq!(
                mode(),
                Mode::Window,
                "turning it on here turns it on in Task Manager"
            );
            remove().unwrap();
            assert_eq!(mode(), Mode::Off);
            assert!(!super::disabled_by_system());
            assert!(query(APPROVED, RRF_RT_REG_BINARY).is_none());
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod none {
    use super::Mode;

    pub fn mode() -> Mode {
        Mode::Off
    }

    pub fn disabled_by_system() -> bool {
        false
    }

    pub fn write(_: &[String]) -> std::io::Result<()> {
        Err(std::io::Error::other(
            "starting at sign-in isn't supported here",
        ))
    }

    pub fn remove() -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Mode, command_mode, windows_argument, windows_program};

    #[test]
    fn reads_the_startup_mode_from_the_flag_after_the_program() {
        assert_eq!(command_mode(""), Mode::Off);
        assert_eq!(
            command_mode(r#""C:\Program Files\Yapfast\yapfast.exe" --minimized"#),
            Mode::Minimized,
        );
        assert_eq!(
            command_mode(r#""C:\Program Files\Yapfast\yapfast.exe" --background"#),
            Mode::Minimized,
        );
        assert_eq!(
            command_mode(r#""/opt/Yapfast \"local\"/yapfast" --minimized --data-dir /tmp/data"#),
            Mode::Minimized,
        );
        assert_eq!(
            command_mode(r#"yapfast --data-dir "/tmp/ --minimized files""#),
            Mode::Window,
        );
        assert_eq!(
            command_mode(r#""C:\Program Files\Yapfast\yapfast.exe""#),
            Mode::Window,
        );
    }

    #[test]
    fn quotes_windows_arguments_as_windows_splits_them() {
        assert_eq!(windows_argument("--background"), "--background");
        assert_eq!(
            windows_argument(r"C:\Users\A B\Yapfast\yapfast.exe"),
            r#""C:\Users\A B\Yapfast\yapfast.exe""#
        );
        assert_eq!(windows_argument(r"C:\A B\"), r#""C:\A B\\""#);
        assert_eq!(windows_argument(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(windows_argument(""), r#""""#);
    }

    #[test]
    fn quotes_a_program_whether_or_not_it_needs_it() {
        assert_eq!(
            windows_program(r"C:\Apps\Yapfast\yapfast.exe"),
            r#""C:\Apps\Yapfast\yapfast.exe""#
        );
        assert_eq!(
            windows_program(r"C:\A B\yapfast.exe"),
            r#""C:\A B\yapfast.exe""#
        );
    }

    #[test]
    fn skips_refresh_when_launched_with_isolated_or_ephemeral_flags() {
        assert!(super::should_refresh_system_integrations(vec![
            "yapfast.exe".into(),
            "--background".into(),
        ]));
        assert!(!super::should_refresh_system_integrations(vec![
            "yapfast.exe".into(),
            "--data-dir".into(),
            "C:/temp".into(),
        ]));
        assert!(!super::should_refresh_system_integrations(vec![
            "yapfast.exe".into(),
            "--data-dir=C:/temp".into(),
        ]));
        assert!(!super::should_refresh_system_integrations(vec![
            "yapfast.exe".into(),
            "--preview".into(),
        ]));
        assert!(!super::should_refresh_system_integrations(vec![
            "yapfast.exe".into(),
            "--smoke-test".into(),
        ]));
        assert!(super::is_ephemeral_run(vec![
            "yapfast.exe".into(),
            "--preview".into(),
        ]));
        assert!(!super::is_ephemeral_run(vec![
            "yapfast.exe".into(),
            "--data-dir".into(),
            "C:/temp".into(),
        ]));
    }
}
