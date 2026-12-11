//! Cookies Discord's servers set, sent back on later requests as any HTTP
//! client that keeps cookies would. Discord sets device cookies on its first
//! answer, and Cloudflare, in front of it, sets its own for rate limiting and
//! bot management. Dropping them makes every request look like a new device.
//!
//! One jar serves every Discord request in the process, as a browser's does.
//! Persistent cookies are saved in Yapfast's data directory and load on the next
//! start; session cookies end with the process. With a test server the jar
//! stays in memory.

use std::{
    io::Write,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex},
};

use cookie_store::{CookieStore, RawCookie};
use reqwest::header::HeaderValue;
use url::Url;

use crate::client;

/// The cookies, and the file they're saved in.
#[derive(Default)]
pub struct Jar {
    store: Mutex<CookieStore>,
    file: Mutex<Option<PathBuf>>,
}

static JAR: LazyLock<Arc<Jar>> = LazyLock::new(Arc::default);

/// The process's jar, for an HTTP client.
pub(crate) fn jar() -> Arc<Jar> {
    JAR.clone()
}

const SEALED_MAGIC: &[u8; 5] = b"YFCK1";

/// Loads cookies saved in `file`, and saves them there from now on.
pub fn keep_in(file: PathBuf) {
    if client::test_server().is_some() {
        return;
    }
    match read_store(&file) {
        Ok(Some((store, migrated))) => {
            *JAR.store.lock().unwrap() = store;
            if migrated {
                let guard = JAR.store.lock().unwrap();
                if let Err(error) = write(&file, &guard) {
                    tracing::warn!(%error, "could not migrate saved Discord cookies");
                }
            }
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "could not read the saved Discord cookies"),
    }
    *JAR.file.lock().unwrap() = Some(file);
}

/// Loads a cookie jar from `file`, returning `(store, needs_migration)`.
fn read_store(file: &std::path::Path) -> anyhow::Result<Option<(CookieStore, bool)>> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    #[cfg(windows)]
    if let Some(ciphertext) = bytes.strip_prefix(SEALED_MAGIC) {
        let plain = dpapi::unprotect(ciphertext)?;
        let store = cookie_store::serde::json::load(std::io::BufReader::new(plain.as_slice()))
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        return Ok(Some((store, false)));
    }
    let store = cookie_store::serde::json::load(std::io::BufReader::new(bytes.as_slice()))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let needs_migration = cfg!(windows);
    Ok(Some((store, needs_migration)))
}

impl Jar {
    fn save(&self, store: &CookieStore) {
        let Some(file) = self.file.lock().unwrap().clone() else {
            return;
        };
        if let Err(error) = write(&file, store) {
            tracing::warn!(%error, "could not save the Discord cookies");
        }
    }
}

/// Writes the jar beside `file`, readable only by this user, then swaps it in.
fn write(file: &std::path::Path, store: &CookieStore) -> anyhow::Result<()> {
    let partial = file.with_extension("partial");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut writer = std::io::BufWriter::new(crate::cache::open_in_folder(&options, &partial)?);
    #[cfg(windows)]
    {
        let mut plain = Vec::new();
        cookie_store::serde::json::save(store, &mut plain)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let sealed = dpapi::protect(&plain)?;
        writer.write_all(SEALED_MAGIC)?;
        writer.write_all(&sealed)?;
    }
    #[cfg(not(windows))]
    {
        cookie_store::serde::json::save(store, &mut writer)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
    }
    writer.flush()?;
    drop(writer);
    std::fs::rename(&partial, file)?;
    Ok(())
}

#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
    const ENTROPY: &[u8] = b"yapfast-discord-cookies-v1";

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *const c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *const c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(hmem: *mut c_void) -> *mut c_void;
    }

    struct LocalBlob(DataBlob);

    impl Drop for LocalBlob {
        fn drop(&mut self) {
            if !self.0.pb_data.is_null() {
                // SAFETY: `pb_data` was allocated by `CryptProtectData` / `CryptUnprotectData`
                // and must be released with `LocalFree`.
                unsafe {
                    LocalFree(self.0.pb_data.cast());
                }
            }
        }
    }

    pub(super) fn protect(plain: &[u8]) -> anyhow::Result<Vec<u8>> {
        let len = u32::try_from(plain.len())
            .map_err(|_| anyhow::anyhow!("cookie jar too large for DPAPI"))?;
        let input = DataBlob {
            cb_data: len,
            pb_data: plain.as_ptr().cast_mut(),
        };
        let entropy = DataBlob {
            cb_data: ENTROPY.len() as u32,
            pb_data: ENTROPY.as_ptr().cast_mut(),
        };
        let mut out = LocalBlob(DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        });
        // SAFETY: `input` and `entropy` point to valid byte slices for the duration of the call,
        // and `out.0` is initialized and freed via `LocalFree` on drop.
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                &entropy,
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out.0,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let slice = if out.0.cb_data == 0 || out.0.pb_data.is_null() {
            &[]
        } else {
            // SAFETY: `CryptProtectData` succeeded and returned `cb_data` valid bytes at `pb_data`.
            unsafe { std::slice::from_raw_parts(out.0.pb_data, out.0.cb_data as usize) }
        };
        Ok(slice.to_vec())
    }

    pub(super) fn unprotect(ciphertext: &[u8]) -> anyhow::Result<Vec<u8>> {
        let len = u32::try_from(ciphertext.len())
            .map_err(|_| anyhow::anyhow!("encrypted cookie jar too large for DPAPI"))?;
        let input = DataBlob {
            cb_data: len,
            pb_data: ciphertext.as_ptr().cast_mut(),
        };
        let entropy = DataBlob {
            cb_data: ENTROPY.len() as u32,
            pb_data: ENTROPY.as_ptr().cast_mut(),
        };
        let mut out = LocalBlob(DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        });
        // SAFETY: `input` and `entropy` point to valid byte slices for the duration of the call,
        // and `out.0` is initialized and freed via `LocalFree` on drop.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                &entropy,
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out.0,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let slice = if out.0.cb_data == 0 || out.0.pb_data.is_null() {
            &[]
        } else {
            // SAFETY: `CryptUnprotectData` succeeded and returned `cb_data` valid bytes at `pb_data`.
            unsafe { std::slice::from_raw_parts(out.0.pb_data, out.0.cb_data as usize) }
        };
        Ok(slice.to_vec())
    }
}

impl reqwest::cookie::CookieStore for Jar {
    fn set_cookies(&self, headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let cookies: Vec<RawCookie<'static>> = headers
            .filter_map(|header| header.to_str().ok())
            .filter_map(|header| RawCookie::parse(header.to_owned()).ok())
            .collect();
        if cookies.is_empty() {
            return;
        }
        let mut store = self.store.lock().unwrap();
        store.store_response_cookies(cookies.into_iter(), url);
        self.save(&store);
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let store = self.store.lock().unwrap();
        let cookies = store
            .get_request_values(url)
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        if cookies.is_empty() {
            return None;
        }
        HeaderValue::from_str(&cookies).ok()
    }
}

#[cfg(test)]
mod tests {
    use reqwest::cookie::CookieStore as _;

    use super::*;

    #[test]
    fn sends_back_what_the_server_set_where_it_applies() {
        let jar = Jar::default();
        let api = Url::parse("https://discord.com/api/v9/users/@me").unwrap();
        jar.set_cookies(
            &mut [
                HeaderValue::from_static(
                    "__dcfduid=device; Max-Age=31536000; Path=/; Secure; HttpOnly",
                ),
                HeaderValue::from_static("__cf_bm=bot; Path=/; Domain=discord.com; Secure"),
            ]
            .iter(),
            &api,
        );
        let sent = jar.cookies(&api).unwrap();
        let sent = sent.to_str().unwrap();
        assert!(sent.contains("__dcfduid=device"), "{sent}");
        assert!(sent.contains("__cf_bm=bot"), "{sent}");
        // Not to other sites, nor over plain HTTP.
        assert!(
            jar.cookies(&Url::parse("https://example.com/").unwrap())
                .is_none()
        );
        assert!(
            jar.cookies(&Url::parse("http://discord.com/api/v9").unwrap())
                .is_none()
        );
    }

    #[test]
    fn saves_persistent_cookies_and_loads_them_again() {
        let file =
            std::env::temp_dir().join(format!("yapfast-cookies-{}.json", std::process::id()));
        let jar = Jar::default();
        *jar.file.lock().unwrap() = Some(file.clone());
        let api = Url::parse("https://discord.com/api/v9/users/@me").unwrap();
        jar.set_cookies(
            &mut [
                HeaderValue::from_static("__dcfduid=device; Max-Age=31536000; Path=/; Secure"),
                HeaderValue::from_static("session=gone; Path=/; Secure"),
            ]
            .iter(),
            &api,
        );
        let raw = std::fs::read(&file).unwrap();
        #[cfg(windows)]
        {
            assert!(raw.starts_with(SEALED_MAGIC));
            assert!(
                !raw.windows(b"__dcfduid".len()).any(|w| w == b"__dcfduid"),
                "cookie name must not appear in plaintext on Windows"
            );
        }
        let (store, migrated) = read_store(&file).unwrap().unwrap();
        assert!(!migrated);
        std::fs::remove_file(&file).unwrap();
        let names: Vec<_> = store
            .get_request_values(&api)
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["__dcfduid"]);
    }

    #[cfg(windows)]
    #[test]
    fn migrates_legacy_plaintext_cookie_file_to_dpapi() {
        let file = std::env::temp_dir().join(format!(
            "yapfast-cookies-legacy-{}.json",
            std::process::id()
        ));
        let api = Url::parse("https://discord.com/api/v9/users/@me").unwrap();
        let mut legacy_store = CookieStore::default();
        let raw_cookie =
            RawCookie::parse("__dcfduid=legacy; Max-Age=31536000; Path=/; Secure".to_owned())
                .unwrap();
        legacy_store.store_response_cookies(std::iter::once(raw_cookie), &api);
        let mut plain = Vec::new();
        cookie_store::serde::json::save(&legacy_store, &mut plain).unwrap();
        std::fs::write(&file, &plain).unwrap();

        let (loaded, migrated) = read_store(&file).unwrap().unwrap();
        assert!(migrated);
        write(&file, &loaded).unwrap();

        let after = std::fs::read(&file).unwrap();
        assert!(after.starts_with(SEALED_MAGIC));
        assert!(!after.windows(b"legacy".len()).any(|w| w == b"legacy"));
        let (reloaded, migrated_again) = read_store(&file).unwrap().unwrap();
        assert!(!migrated_again);
        let values: Vec<_> = reloaded
            .get_request_values(&api)
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        assert_eq!(values, vec![("__dcfduid".into(), "legacy".into())]);
        let _ = std::fs::remove_file(&file);
    }
}
