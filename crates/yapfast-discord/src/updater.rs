//! Self-update check and download against GitHub Releases for
//! `whyfoboss/yapfast-modified`.

use std::{
    cmp::Ordering,
    fmt,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering as AtomicOrdering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Client, Url};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{io::AsyncWriteExt, sync::watch};

/// Fork GitHub repository serving release binaries.
pub const REPO: &str = "whyfoboss/yapfast-modified";
/// GitHub Releases API endpoint checked for updates.
pub const RELEASES_LATEST_URL: &str =
    "https://api.github.com/repos/whyfoboss/yapfast-modified/releases/latest";
const RELEASE_ASSET_PREFIX: &str = "/whyfoboss/yapfast-modified/releases/download/";
const RELEASE_PAGE_PREFIX: &str = "/whyfoboss/yapfast-modified/releases/";
const MAX_RELEASE_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
static PART_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A Windows release binary attached to a GitHub Release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
    pub is_installer: bool,
}

/// Metadata describing an available newer release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvailableUpdate {
    pub version: String,
    pub tag: String,
    pub release_url: String,
    pub notes: String,
    pub asset: ReleaseAsset,
}

/// Result of checking GitHub Releases against the running version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateStatus {
    UpToDate { current: String, latest: String },
    Available(AvailableUpdate),
    NoCompatibleAsset { latest: String, release_url: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SemVer<'a> {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Option<&'a str>,
}

fn valid_core_num(part: &str) -> Option<u64> {
    if part.is_empty()
        || !part.bytes().all(|b| b.is_ascii_digit())
        || (part.len() > 1 && part.starts_with('0'))
    {
        return None;
    }
    part.parse().ok()
}

fn valid_ident_chars(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Parses a strict SemVer 2.0.0 `vX.Y.Z` / `X.Y.Z[-prerelease][+build]` tag.
fn parse_semver(raw: &str) -> Option<SemVer<'_>> {
    let trimmed = raw.trim();
    let trimmed = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let no_build = match trimmed.split_once('+') {
        Some((before, build)) => {
            if build.is_empty() || !build.split('.').all(valid_ident_chars) {
                return None;
            }
            before
        }
        None => trimmed,
    };
    let (core, pre) = match no_build.split_once('-') {
        Some((core, pre)) => {
            if pre.is_empty() {
                return None;
            }
            for seg in pre.split('.') {
                if !valid_ident_chars(seg) {
                    return None;
                }
                if seg.bytes().all(|b| b.is_ascii_digit()) && seg.len() > 1 && seg.starts_with('0')
                {
                    return None;
                }
            }
            (core, Some(pre))
        }
        None => (no_build, None),
    };
    let mut parts = core.split('.');
    let major = valid_core_num(parts.next()?)?;
    let minor = valid_core_num(parts.next()?)?;
    let patch = valid_core_num(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer {
        major,
        minor,
        patch,
        pre,
    })
}

fn compare_pre_identifiers(a: &str, b: &str) -> Ordering {
    for (pa, pb) in a.split('.').zip(b.split('.')) {
        let ord = match (pa.parse::<u64>(), pb.parse::<u64>()) {
            (Ok(na), Ok(nb)) => na.cmp(&nb),
            (Ok(_), Err(_)) => Ordering::Less,
            (Err(_), Ok(_)) => Ordering::Greater,
            (Err(_), Err(_)) => pa.cmp(pb),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.split('.').count().cmp(&b.split('.').count())
}

fn compare_pre(a: Option<&str>, b: Option<&str>) -> Ordering {
    // Treat the fork marker `-modified` as release-equivalent (not a pre-release
    // below the same X.Y.Z tag) so a `vX.Y.Z` release does not loop over `X.Y.Z-modified`,
    // while `X.Y.Z-modified.N` orders above `X.Y.Z-modified`.
    enum Rank<'a> {
        Pre(&'a str),
        Release(Option<&'a str>),
    }
    fn rank(pre: Option<&str>) -> Rank<'_> {
        match pre {
            None | Some("modified") => Rank::Release(None),
            Some(other) => match other.strip_prefix("modified.") {
                Some(rest) if !rest.is_empty() => Rank::Release(Some(rest)),
                _ => Rank::Pre(other),
            },
        }
    }
    match (rank(a), rank(b)) {
        (Rank::Pre(a), Rank::Pre(b)) => compare_pre_identifiers(a, b),
        (Rank::Pre(_), Rank::Release(_)) => Ordering::Less,
        (Rank::Release(_), Rank::Pre(_)) => Ordering::Greater,
        (Rank::Release(None), Rank::Release(None)) => Ordering::Equal,
        (Rank::Release(None), Rank::Release(Some(_))) => Ordering::Less,
        (Rank::Release(Some(_)), Rank::Release(None)) => Ordering::Greater,
        (Rank::Release(Some(a)), Rank::Release(Some(b))) => compare_pre_identifiers(a, b),
    }
}

/// Returns `true` when `candidate` is strictly newer than `current` per semver.
pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    let (Some(cand), Some(curr)) = (parse_semver(candidate), parse_semver(current)) else {
        return false;
    };
    (cand.major, cand.minor, cand.patch)
        .cmp(&(curr.major, curr.minor, curr.patch))
        .then_with(|| compare_pre(cand.pre, curr.pre))
        == Ordering::Greater
}

fn parse_https_url(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    if url
        .path_segments()
        .is_some_and(|mut segs| segs.any(|seg| seg == "." || seg == ".."))
    {
        return None;
    }
    Some(url)
}

fn allowed_api_url(raw: &str) -> bool {
    parse_https_url(raw).is_some_and(|url| {
        url.host_str() == Some("api.github.com")
            && url.path() == "/repos/whyfoboss/yapfast-modified/releases/latest"
    })
}

/// Allows only HTTPS release asset URLs belonging to [`REPO`] on `github.com`.
pub fn allowed_release_asset_url(raw: &str) -> bool {
    parse_https_url(raw).is_some_and(|url| {
        url.host_str() == Some("github.com")
            && url
                .path()
                .strip_prefix(RELEASE_ASSET_PREFIX)
                .is_some_and(|rest| !rest.is_empty() && rest.contains('/'))
    })
}

fn allowed_release_page_url(raw: &str) -> bool {
    parse_https_url(raw).is_some_and(|url| {
        url.host_str() == Some("github.com") && url.path().starts_with(RELEASE_PAGE_PREFIX)
    })
}

fn allowed_cdn_redirect_url(raw: &str) -> bool {
    parse_https_url(raw).is_some_and(|url| {
        matches!(
            url.host_str(),
            Some(
                "objects.githubusercontent.com"
                    | "release-assets.githubusercontent.com"
                    | "github-releases.githubusercontent.com"
            )
        )
    })
}

/// Restricts update API, fork release asset, and GitHub CDN URLs strictly to HTTPS.
pub fn allowed_url(url: &str) -> bool {
    allowed_api_url(url)
        || allowed_release_asset_url(url)
        || allowed_release_page_url(url)
        || allowed_cdn_redirect_url(url)
}

fn valid_sha256_hex(hex: &str) -> Option<String> {
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hex.to_ascii_lowercase())
}

fn normalized_version(tag: &str) -> String {
    let stripped = tag
        .trim()
        .strip_prefix('v')
        .or_else(|| tag.trim().strip_prefix('V'))
        .unwrap_or(tag.trim());
    stripped.to_owned()
}

fn is_windows_x64_exe(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".exe")
        && !lower.contains("arm64")
        && !lower.contains("aarch64")
        && !lower.contains("x86.")
}

/// Picks the best verified Windows x64 `.exe` installer or standalone executable from a release JSON payload.
pub fn select_windows_asset(release: &Value) -> Option<ReleaseAsset> {
    select_windows_asset_checked(release).ok().flatten()
}

fn select_windows_asset_checked(release: &Value) -> Result<Option<ReleaseAsset>> {
    let Some(assets) = release["assets"].as_array() else {
        return Ok(None);
    };
    let mut best: Option<(u8, ReleaseAsset)> = None;
    let mut rejected_reason: Option<&'static str> = None;
    for item in assets {
        let Some(name) = item["name"].as_str() else {
            continue;
        };
        if !is_windows_x64_exe(name) {
            continue;
        }
        let Some(url) = item["browser_download_url"].as_str() else {
            rejected_reason.get_or_insert("release asset is missing browser_download_url");
            continue;
        };
        if !allowed_release_asset_url(url) {
            rejected_reason
                .get_or_insert("release asset URL does not belong to whyfoboss/yapfast-modified");
            continue;
        }
        let size = item["size"].as_u64().unwrap_or(0);
        if size == 0 || size > MAX_DOWNLOAD_BYTES {
            rejected_reason.get_or_insert("release asset has invalid size metadata");
            continue;
        }
        let Some(sha256) = item["digest"]
            .as_str()
            .and_then(|digest| digest.strip_prefix("sha256:"))
            .and_then(valid_sha256_hex)
        else {
            rejected_reason.get_or_insert("release asset is missing a valid SHA-256 digest");
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let is_installer = lower.contains("setup") || lower.contains("installer");
        let rank = if lower.contains("windows-x64-setup.exe") {
            4
        } else if lower.contains("setup") && lower.contains("x64") {
            3
        } else if is_installer {
            2
        } else {
            1
        };
        let candidate = ReleaseAsset {
            name: name.to_owned(),
            url: url.to_owned(),
            size,
            sha256,
            is_installer,
        };
        if best.as_ref().is_none_or(|(score, _)| rank > *score) {
            best = Some((rank, candidate));
        }
    }
    if let Some((_, asset)) = best {
        Ok(Some(asset))
    } else if let Some(reason) = rejected_reason {
        bail!("{reason}")
    } else {
        Ok(None)
    }
}

/// Parses a GitHub `/releases/latest` JSON payload into [`UpdateStatus`].
pub fn parse_release_status(release: &Value, current_version: &str) -> Result<UpdateStatus> {
    let tag = release["tag_name"]
        .as_str()
        .filter(|tag| !tag.trim().is_empty())
        .context("GitHub release did not include tag_name")?;
    if parse_semver(tag).is_none() {
        bail!("GitHub release tag {tag:?} is not a valid semantic version");
    }
    if parse_semver(current_version).is_none() {
        bail!("running version {current_version:?} is not a valid semantic version");
    }
    let latest = normalized_version(tag);
    if !is_newer_version(tag, current_version) {
        return Ok(UpdateStatus::UpToDate {
            current: normalized_version(current_version),
            latest,
        });
    }
    let release_url = release["html_url"]
        .as_str()
        .filter(|url| allowed_release_page_url(url))
        .unwrap_or("https://github.com/whyfoboss/yapfast-modified/releases/latest")
        .to_owned();
    let Some(asset) = select_windows_asset_checked(release)? else {
        return Ok(UpdateStatus::NoCompatibleAsset {
            latest,
            release_url,
        });
    };
    let notes = release["body"].as_str().unwrap_or_default().to_owned();
    Ok(UpdateStatus::Available(AvailableUpdate {
        version: latest,
        tag: tag.to_owned(),
        release_url,
        notes,
        asset,
    }))
}

fn http_client_for_api(timeout: std::time::Duration) -> Result<Client> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    crate::net::with_proxy(Client::builder())
        .user_agent(format!("yapfast-updater/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(12))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("could not initialize HTTPS client for updater")
}

fn http_client_for_download(
    timeout: std::time::Duration,
    #[cfg(test)] allow_localhost: bool,
) -> Result<Client> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    crate::net::with_proxy(Client::builder())
        .user_agent(format!("yapfast-updater/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(12))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            let target = attempt.url().as_str();
            #[cfg(test)]
            if allow_localhost
                && attempt.url().scheme() == "http"
                && attempt.url().host_str() == Some("127.0.0.1")
            {
                return if attempt.previous().len() >= 5 {
                    attempt.error(anyhow!("too many redirects"))
                } else {
                    attempt.follow()
                };
            }
            if attempt.previous().len() >= 5 {
                attempt.error(anyhow!("too many redirects"))
            } else if allowed_cdn_redirect_url(target) || allowed_release_asset_url(target) {
                attempt.follow()
            } else {
                let host = attempt.url().host_str().unwrap_or("<unknown>").to_owned();
                attempt.error(anyhow!("refused redirect to untrusted update host {host}"))
            }
        }))
        .build()
        .context("could not initialize HTTPS client for updater")
}

/// Queries GitHub Releases for the latest release of [`REPO`].
pub async fn check(current_version: &str) -> Result<UpdateStatus> {
    check_endpoint(RELEASES_LATEST_URL, current_version, true).await
}

async fn check_endpoint(
    endpoint: &str,
    current_version: &str,
    enforce_origin: bool,
) -> Result<UpdateStatus> {
    if enforce_origin && !allowed_api_url(endpoint) {
        bail!("refused untrusted update metadata URL");
    }
    let client = http_client_for_api(REQUEST_TIMEOUT)?;
    let mut response = client
        .get(endpoint)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .context("could not reach GitHub Releases")?;
    if !response.status().is_success() {
        bail!("GitHub Releases returned HTTP {}", response.status());
    }
    if let Some(len) = response.content_length()
        && len > MAX_RELEASE_JSON_BYTES as u64
    {
        bail!("GitHub release metadata exceeds size limit");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("could not read GitHub release metadata")?
    {
        if body.len().saturating_add(chunk.len()) > MAX_RELEASE_JSON_BYTES {
            bail!("GitHub release metadata exceeds size limit");
        }
        body.extend_from_slice(&chunk);
    }
    let release: Value =
        serde_json::from_slice(&body).context("invalid JSON from GitHub Releases")?;
    parse_release_status(&release, current_version)
}

fn sanitized_file_name(name: &str) -> Result<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.contains(['/', '\\', ':', '\0'])
        || trimmed == "."
        || trimmed == ".."
    {
        bail!("invalid release filename");
    }
    Ok(trimmed)
}

/// Re-verifies a downloaded Windows package on disk before execution: exact size,
/// Windows PE `MZ` magic header, and SHA-256 digest.
pub fn verify_package_file(path: &Path, expected_sha256: &str, expected_size: u64) -> Result<()> {
    let expected = valid_sha256_hex(expected_sha256)
        .context("missing or invalid expected SHA-256 digest for update package")?;
    if expected_size == 0 || expected_size > MAX_DOWNLOAD_BYTES {
        bail!("invalid expected size for update package");
    }
    let mut file = std::fs::File::open(path).context("could not open downloaded update package")?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    let mut header = [0u8; 2];
    let mut header_len = 0usize;
    loop {
        let read = file
            .read(&mut buf)
            .context("could not read downloaded update package")?;
        if read == 0 {
            break;
        }
        total = total
            .checked_add(read as u64)
            .filter(|&size| size <= MAX_DOWNLOAD_BYTES)
            .context("update package exceeds safety limit")?;
        if header_len < 2 {
            let take = (2 - header_len).min(read);
            header[header_len..header_len + take].copy_from_slice(&buf[..take]);
            header_len += take;
        }
        hasher.update(&buf[..read]);
    }
    if total != expected_size {
        bail!("update package size mismatch on disk");
    }
    if header_len < 2 || header != *b"MZ" {
        bail!("update package is not a valid Windows executable");
    }
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected {
        bail!("update package SHA-256 verification failed on disk");
    }
    Ok(())
}

/// Incremental byte progress emitted while streaming a release download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
}

/// Error raised when an in-flight update download is cancelled by the user.
#[derive(Debug)]
pub struct DownloadCancelled;

impl fmt::Display for DownloadCancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("update download cancelled")
    }
}

impl std::error::Error for DownloadCancelled {}

/// RAII guard that removes a partial `.part` download file if dropped before disarming.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn wait_cancel(cancel: &mut watch::Receiver<bool>) {
    loop {
        if *cancel.borrow_and_update() {
            return;
        }
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Streams `asset` to `dir`, enforcing fork origin, mandatory `size > 0`, PE `MZ` header,
/// and mandatory SHA-256 verification.
pub async fn download(asset: &ReleaseAsset, dir: &Path) -> Result<PathBuf> {
    let (_tx, rx) = watch::channel(false);
    download_with_progress(asset, dir, rx, |_| {}).await
}

/// Streams `asset` to `dir` while reporting throttled byte progress and supporting cancellation.
pub async fn download_with_progress<F>(
    asset: &ReleaseAsset,
    dir: &Path,
    cancel: watch::Receiver<bool>,
    on_progress: F,
) -> Result<PathBuf>
where
    F: FnMut(DownloadProgress) + Send,
{
    download_inner(
        asset,
        dir,
        true,
        #[cfg(test)]
        false,
        cancel,
        on_progress,
    )
    .await
}

async fn download_inner<F>(
    asset: &ReleaseAsset,
    dir: &Path,
    enforce_origin: bool,
    #[cfg(test)] allow_localhost: bool,
    mut cancel: watch::Receiver<bool>,
    mut on_progress: F,
) -> Result<PathBuf>
where
    F: FnMut(DownloadProgress) + Send,
{
    if *cancel.borrow() {
        return Err(anyhow::Error::new(DownloadCancelled));
    }
    if enforce_origin && !allowed_release_asset_url(&asset.url) {
        bail!("refused update download URL outside whyfoboss/yapfast-modified releases");
    }
    let expected_sha256 = valid_sha256_hex(&asset.sha256)
        .context("refused update download without a valid SHA-256 digest")?;
    if asset.size == 0 || asset.size > MAX_DOWNLOAD_BYTES {
        bail!("refused update download with invalid expected size");
    }
    let file_name = sanitized_file_name(&asset.name)?;
    tokio::fs::create_dir_all(dir)
        .await
        .context("could not create update directory")?;
    let final_path = dir.join(file_name);
    let unique = PART_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
    let temp_path = dir.join(format!("{file_name}.{}-{unique}.part", std::process::id()));

    let client = http_client_for_download(
        DOWNLOAD_TIMEOUT,
        #[cfg(test)]
        allow_localhost,
    )?;
    let mut response = tokio::select! {
        biased;
        _ = wait_cancel(&mut cancel) => return Err(anyhow::Error::new(DownloadCancelled)),
        res = client.get(&asset.url).send() => res.context("could not start update download")?,
    };
    if !response.status().is_success() {
        bail!("update download returned HTTP {}", response.status());
    }
    let progress_total = response.content_length();
    if let Some(len) = progress_total
        && (len > MAX_DOWNLOAD_BYTES || len != asset.size)
    {
        bail!("update download Content-Length did not match release metadata");
    }

    // Declare guard before `file` so `file` closes before `TempFileGuard::drop` deletes `.part`.
    let mut temp_guard = TempFileGuard::new(temp_path.clone());
    let mut file = tokio::fs::File::create(&temp_path)
        .await
        .context("could not create temporary update file")?;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut header = [0u8; 2];
    let mut header_len = 0usize;
    let mut last_report_at = Instant::now() - Duration::from_secs(1);
    let mut last_report_bytes = 0u64;
    on_progress(DownloadProgress {
        downloaded: 0,
        total: progress_total,
    });

    loop {
        let next = tokio::select! {
            biased;
            _ = wait_cancel(&mut cancel) => {
                return Err(anyhow::Error::new(DownloadCancelled));
            }
            chunk = response.chunk() => {
                chunk.context("failed while downloading update")?
            }
        };
        let Some(chunk) = next else {
            break;
        };
        total = total
            .checked_add(chunk.len() as u64)
            .filter(|&size| size <= MAX_DOWNLOAD_BYTES)
            .context("update file exceeds safety limit")?;
        if header_len < 2 {
            let take = (2 - header_len).min(chunk.len());
            header[header_len..header_len + take].copy_from_slice(&chunk[..take]);
            header_len += take;
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .context("failed while writing update file")?;
        if total.saturating_sub(last_report_bytes) >= 64 * 1024
            || last_report_at.elapsed() >= Duration::from_millis(100)
        {
            last_report_bytes = total;
            last_report_at = Instant::now();
            on_progress(DownloadProgress {
                downloaded: total,
                total: progress_total,
            });
        }
    }

    on_progress(DownloadProgress {
        downloaded: total,
        total: progress_total,
    });

    if total == 0 || header_len < 2 || header != *b"MZ" {
        bail!("downloaded update is not a valid Windows executable");
    }
    if total != asset.size {
        bail!("downloaded update size did not match release metadata");
    }
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected_sha256 {
        bail!("downloaded update SHA-256 verification failed");
    }

    file.flush().await.context("could not flush update file")?;
    drop(file);
    let _ = tokio::fs::remove_file(&final_path).await;
    tokio::fs::rename(&temp_path, &final_path)
        .await
        .context("could not finalize downloaded update file")?;
    temp_guard.disarm();
    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    const VALID_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn semver_ordering_and_strict_validation() {
        assert!(is_newer_version("v0.4.2", "0.4.1"));
        assert!(is_newer_version("0.5.0", "0.4.99"));
        assert!(is_newer_version("1.0.0", "0.99.99"));
        assert!(is_newer_version("0.4.2", "0.4.2-rc.1"));
        assert!(is_newer_version("0.4.2-rc.2", "0.4.2-rc.1"));
        assert!(is_newer_version("0.4.2-rc.10", "0.4.2-rc.2"));
        assert!(is_newer_version("1.0.0-alpha.1", "1.0.0-alpha"));
        assert!(is_newer_version("1.0.0-alpha", "1.0.0-1"));
        assert!(!is_newer_version("v0.4.1", "0.4.1"));
        assert!(!is_newer_version("0.4.0", "0.4.1"));
        assert!(!is_newer_version("0.4.1-rc.1", "0.4.1"));
        assert!(!is_newer_version("invalid", "0.4.1"));
        // Leading zeros and empty suffixes are rejected strictly.
        assert!(parse_semver("01.2.3").is_none());
        assert!(parse_semver("1.02.3").is_none());
        assert!(parse_semver("1.2.03").is_none());
        assert!(parse_semver("1.2.3-").is_none());
        assert!(parse_semver("1.2.3-01").is_none());
        assert!(parse_semver("1.2.3+").is_none());
        assert!(parse_semver("1.2.3-rc.1+build.42").is_some());
        // Fork `-modified` marker is release-equivalent to X.Y.Z, not below it.
        assert!(!is_newer_version("v0.7.1", "0.7.1-modified"));
        assert!(!is_newer_version("v0.7.1-modified", "0.7.1"));
        assert!(!is_newer_version("v0.7.1-rc.1", "0.7.1-modified"));
        assert!(is_newer_version("v0.7.1-modified.1", "0.7.1-modified"));
        assert!(is_newer_version("v0.7.1-modified.2", "0.7.1-modified.1"));
        assert!(is_newer_version("v0.7.2", "0.7.1-modified"));
        assert!(is_newer_version("v0.7.2-modified", "0.7.1-modified"));
    }

    #[test]
    fn url_allowlist_blocks_untrusted_origins_and_foreign_repos() {
        assert!(allowed_url(RELEASES_LATEST_URL));
        assert!(allowed_release_asset_url(
            "https://github.com/whyfoboss/yapfast-modified/releases/download/v0.4.2/Yapfast.exe"
        ));
        assert!(allowed_url(
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/abc"
        ));
        assert!(allowed_url(
            "https://release-assets.githubusercontent.com/github-production-release-asset/abc"
        ));
        assert!(!allowed_url(
            "http://github.com/whyfoboss/yapfast-modified/releases/download/v0.4.2/Yapfast.exe"
        ));
        assert!(!allowed_release_asset_url(
            "https://github.com/attacker/evil-repo/releases/download/v0.4.2/Yapfast.exe"
        ));
        assert!(!allowed_url(
            "https://github.com/attacker/evil-repo/releases/download/v0.4.2/Yapfast.exe"
        ));
        assert!(!allowed_release_asset_url(
            "https://github.com/whyfoboss/yapfast-modified/releases/download/../../../evil/Yapfast.exe"
        ));
        assert!(!allowed_url("https://github.com@evil.com/asset.exe"));
        assert!(!allowed_url("https://evil.com/Yapfast-setup.exe"));
        assert!(!allowed_url(
            "https://github.com:8443/whyfoboss/yapfast-modified/releases/download/v0.4.2/Yapfast.exe"
        ));
    }

    #[test]
    fn selects_windows_installer_and_enforces_digest_size_and_tag() {
        let release = json!({
            "tag_name": "v0.4.2",
            "html_url": "https://github.com/whyfoboss/yapfast-modified/releases/tag/v0.4.2",
            "body": "Bug fixes and updater support",
            "assets": [
                {
                    "name": "yapfast-linux-x86_64.AppImage",
                    "browser_download_url": "https://github.com/whyfoboss/yapfast-modified/releases/download/v0.4.2/yapfast.AppImage",
                    "size": 100
                },
                {
                    "name": "yapfast-0.4.2-windows-x64.exe",
                    "browser_download_url": "https://github.com/whyfoboss/yapfast-modified/releases/download/v0.4.2/yapfast-0.4.2-windows-x64.exe",
                    "size": 1024,
                    "digest": format!("sha256:{VALID_SHA}")
                },
                {
                    "name": "Yapfast-0.4.2-windows-x64-setup.exe",
                    "browser_download_url": "https://github.com/whyfoboss/yapfast-modified/releases/download/v0.4.2/Yapfast-0.4.2-windows-x64-setup.exe",
                    "size": 2048,
                    "digest": format!("sha256:{VALID_SHA}")
                }
            ]
        });
        let status = parse_release_status(&release, "0.4.1").unwrap();
        let UpdateStatus::Available(update) = status else {
            panic!("expected Available update");
        };
        assert_eq!(update.version, "0.4.2");
        assert_eq!(update.asset.name, "Yapfast-0.4.2-windows-x64-setup.exe");
        assert!(update.asset.is_installer);
        assert_eq!(update.asset.sha256, VALID_SHA);

        let same = parse_release_status(&release, "0.4.2").unwrap();
        assert!(matches!(same, UpdateStatus::UpToDate { .. }));

        // Malformed tag must return an error, never UpToDate.
        let bad_tag = json!({ "tag_name": "not-a-version", "assets": [] });
        assert!(parse_release_status(&bad_tag, "0.4.1").is_err());

        // Missing SHA-256 digest on a Windows asset must be rejected.
        let no_digest = json!({
            "tag_name": "v0.4.2",
            "assets": [{
                "name": "Yapfast-0.4.2-windows-x64-setup.exe",
                "browser_download_url": "https://github.com/whyfoboss/yapfast-modified/releases/download/v0.4.2/Yapfast-0.4.2-windows-x64-setup.exe",
                "size": 2048
            }]
        });
        assert!(parse_release_status(&no_digest, "0.4.1").is_err());

        // Zero-size Windows asset must be rejected.
        let zero_size = json!({
            "tag_name": "v0.4.2",
            "assets": [{
                "name": "Yapfast-0.4.2-windows-x64-setup.exe",
                "browser_download_url": "https://github.com/whyfoboss/yapfast-modified/releases/download/v0.4.2/Yapfast-0.4.2-windows-x64-setup.exe",
                "size": 0,
                "digest": format!("sha256:{VALID_SHA}")
            }]
        });
        assert!(parse_release_status(&zero_size, "0.4.1").is_err());

        // Foreign GitHub repository asset must be rejected.
        let foreign_repo = json!({
            "tag_name": "v0.4.2",
            "assets": [{
                "name": "Yapfast-0.4.2-windows-x64-setup.exe",
                "browser_download_url": "https://github.com/evil/yapfast-modified/releases/download/v0.4.2/Yapfast-0.4.2-windows-x64-setup.exe",
                "size": 2048,
                "digest": format!("sha256:{VALID_SHA}")
            }]
        });
        assert!(parse_release_status(&foreign_repo, "0.4.1").is_err());
    }

    async fn serve_once(status: &str, content_type: &str, body: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status.to_owned();
        let content_type = content_type.to_owned();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut req = [0u8; 2048];
                let _ = socket.read(&mut req).await;
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            }
        });
        format!("http://{addr}/mock")
    }

    #[tokio::test]
    async fn mock_http_check_download_and_disk_verify_end_to_end() {
        let payload = b"MZ\x90\x00yapfast-installer-payload".to_vec();
        let sha = format!("{:x}", Sha256::digest(&payload));

        // 1. Metadata check via local mock HTTP server
        let release_json = json!({
            "tag_name": "v0.9.0",
            "html_url": "https://github.com/whyfoboss/yapfast-modified/releases/tag/v0.9.0",
            "body": "Release notes",
            "assets": [{
                "name": "Yapfast-0.9.0-windows-x64-setup.exe",
                "browser_download_url": "https://github.com/whyfoboss/yapfast-modified/releases/download/v0.9.0/Yapfast-0.9.0-windows-x64-setup.exe",
                "size": payload.len(),
                "digest": format!("sha256:{sha}")
            }]
        });
        let api_url = serve_once(
            "200 OK",
            "application/json",
            serde_json::to_vec(&release_json).unwrap(),
        )
        .await;
        let status = check_endpoint(&api_url, "0.4.1", false).await.unwrap();
        let UpdateStatus::Available(mut update) = status else {
            panic!("expected available update from mock server");
        };
        assert_eq!(update.version, "0.9.0");
        assert_eq!(update.asset.sha256, sha);

        // 2. Download from local mock HTTP server and verify on disk
        let dl_url = serve_once("200 OK", "application/octet-stream", payload.clone()).await;
        update.asset.url = dl_url;
        let dir = tempfile::tempdir().unwrap();
        let mut updates = Vec::new();
        let (_tx, rx) = watch::channel(false);
        let path = download_inner(&update.asset, dir.path(), false, true, rx, |p| {
            updates.push(p)
        })
        .await
        .unwrap();
        assert!(verify_package_file(&path, &sha, payload.len() as u64).is_ok());
        assert!(!updates.is_empty());
        assert_eq!(
            updates.last().copied(),
            Some(DownloadProgress {
                downloaded: payload.len() as u64,
                total: Some(payload.len() as u64),
            })
        );

        // 3. Tampering on disk fails pre-launch SHA-256 verification
        let mut tampered = payload.clone();
        tampered[4] ^= 0xff;
        std::fs::write(&path, &tampered).unwrap();
        assert!(verify_package_file(&path, &sha, payload.len() as u64).is_err());

        // 4. Digest mismatch during download removes temporary file and fails
        let bad_dl_url = serve_once("200 OK", "application/octet-stream", tampered).await;
        update.asset.url = bad_dl_url;
        let dir2 = tempfile::tempdir().unwrap();
        let (_tx2, rx2) = watch::channel(false);
        assert!(
            download_inner(&update.asset, dir2.path(), false, true, rx2, |_| {})
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_dir(dir2.path()).unwrap().count(), 0);

        // 5. Oversized JSON response is rejected
        let huge = vec![b' '; MAX_RELEASE_JSON_BYTES + 16];
        let huge_url = serve_once("200 OK", "application/json", huge).await;
        assert!(check_endpoint(&huge_url, "0.4.1", false).await.is_err());
    }

    #[tokio::test]
    async fn download_supports_chunked_unknown_length_and_cancellation_cleanup() {
        let mut payload = b"MZ\x90\x00".to_vec();
        payload.resize(80 * 1024, b'U');
        let sha = format!("{:x}", Sha256::digest(&payload));

        // 1. Chunked transfer without Content-Length reports `total: None` and succeeds.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = payload.clone();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut req = [0u8; 1024];
                let _ = socket.read(&mut req).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                for chunk in body.chunks(16 * 1024) {
                    let hdr = format!("{:x}\r\n", chunk.len());
                    let _ = socket.write_all(hdr.as_bytes()).await;
                    let _ = socket.write_all(chunk).await;
                    let _ = socket.write_all(b"\r\n").await;
                }
                let _ = socket.write_all(b"0\r\n\r\n").await;
            }
        });
        let asset = ReleaseAsset {
            name: "Yapfast-0.9.1-windows-x64-setup.exe".into(),
            url: format!("http://{addr}/chunked"),
            size: payload.len() as u64,
            sha256: sha.clone(),
            is_installer: true,
        };
        let dir = tempfile::tempdir().unwrap();
        let mut events = Vec::new();
        let (_tx, rx) = watch::channel(false);
        let out = download_inner(&asset, dir.path(), false, true, rx, |p| events.push(p))
            .await
            .unwrap();
        assert!(verify_package_file(&out, &sha, payload.len() as u64).is_ok());
        assert!(events.iter().any(|e| e.total.is_none()));
        assert_eq!(
            events.last().copied(),
            Some(DownloadProgress {
                downloaded: payload.len() as u64,
                total: None,
            })
        );

        // 2. Cancelling mid-stream deletes `.part` files and returns DownloadCancelled.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut req = [0u8; 1024];
                let _ = socket.read(&mut req).await;
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = socket.write_all(hdr.as_bytes()).await;
                let _ = socket.write_all(&payload[..16]).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        let asset2 = ReleaseAsset {
            url: format!("http://{addr}/slow"),
            ..asset
        };
        let cancel_dir = tempfile::tempdir().unwrap();
        let (tx, rx) = watch::channel(false);
        let tx_clone = tx.clone();
        let err = download_inner(&asset2, cancel_dir.path(), false, true, rx, move |p| {
            if p.downloaded > 0 {
                let _ = tx_clone.send(true);
            }
        })
        .await
        .unwrap_err();
        assert!(err.is::<DownloadCancelled>());
        assert_eq!(std::fs::read_dir(cancel_dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn upstream_repo_urls_are_strictly_rejected() {
        assert!(!allowed_release_asset_url(
            "https://github.com/yapfast/yapfast/releases/download/v0.5.0/Yapfast-setup.exe"
        ));
        assert!(!allowed_url(
            "https://github.com/yapfast/yapfast/releases/tag/v0.5.0"
        ));
    }
}
