//! HTTPS catalog and URL theme fetcher with strict validation, disabled redirects,
//! streaming byte limits, and proxy support via [`crate::net`].

use std::{net::IpAddr, time::Duration};

use anyhow::{Context, Result, bail};
use reqwest::{Client, Url, redirect::Policy};

/// Default Yapfast fork theme marketplace catalog endpoint.
pub const DEFAULT_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/whyfoboss/yapfast-modified/main/themes/catalog.json";

/// Maximum accepted marketplace catalog payload size (512 KiB).
pub const MAX_CATALOG_BYTES: usize = 512 * 1024;
/// Maximum accepted single theme JSON payload fetched from a URL (256 KiB).
pub const MAX_IMPORT_THEME_BYTES: usize = 256 * 1024;

const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                || a == 0
                || (a == 100 && (b & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_disallowed_ip(IpAddr::V4(v4));
            }
            if !v6.is_unspecified() && !v6.is_loopback() {
                let segs = v6.segments();
                if segs[0..6] == [0; 6] {
                    let octets = v6.octets();
                    let v4 =
                        std::net::Ipv4Addr::new(octets[12], octets[13], octets[14], octets[15]);
                    if is_disallowed_ip(IpAddr::V4(v4)) {
                        return true;
                    }
                }
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
        }
    }
}

/// Validates that `raw` is a safe external HTTPS URL without embedded credentials,
/// loopback/local targets, or path traversal segments.
pub fn validate_url(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Theme URL is empty.");
    }
    if let Some(after_scheme) = trimmed.strip_prefix("https://") {
        let raw_path = after_scheme
            .split_once(['?', '#'])
            .map_or(after_scheme, |(before, _)| before)
            .split_once('/')
            .map_or("", |(_, path)| path);
        if raw_path.split('/').any(|seg| {
            let lower = seg.to_ascii_lowercase();
            seg == "."
                || seg == ".."
                || lower == "%2e"
                || lower == "%2e%2e"
                || lower == ".%2e"
                || lower == "%2e."
        }) {
            bail!("Theme URL contains invalid path segments.");
        }
    }
    let url = Url::parse(trimmed).map_err(|_| anyhow::anyhow!("Invalid HTTPS URL."))?;
    if url.scheme() != "https" {
        bail!("Only HTTPS theme URLs are supported.");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("Theme URLs must not contain embedded credentials.");
    }
    let Some(host) = url.host_str().filter(|h| !h.is_empty()) else {
        bail!("Theme URL is missing a host.");
    };
    let lower_host = host.to_ascii_lowercase();
    if lower_host == "localhost"
        || lower_host.ends_with(".localhost")
        || lower_host.ends_with(".local")
    {
        bail!("Localhost and .local theme URLs are not allowed.");
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>()
        && is_disallowed_ip(ip)
    {
        bail!("Loopback, private, or non-routable IP theme URLs are not allowed.");
    }
    if url
        .path_segments()
        .is_some_and(|mut segs| segs.any(|seg| seg == "." || seg == ".."))
    {
        bail!("Theme URL contains invalid path segments.");
    }
    Ok(url)
}

fn build_client() -> Result<Client> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let builder = Client::builder()
        .user_agent(concat!("yapfast/", env!("CARGO_PKG_VERSION")))
        .redirect(Policy::none())
        .timeout(FETCH_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT);
    crate::net::with_proxy(builder)
        .build()
        .context("could not initialize HTTPS client for themes")
}

/// Fetches the remote theme marketplace catalog JSON.
pub async fn fetch_catalog() -> Result<String> {
    let url = validate_url(DEFAULT_CATALOG_URL)?;
    let client = build_client()?;
    fetch_text_limited(&client, &url, MAX_CATALOG_BYTES).await
}

/// Fetches a single theme JSON document from an explicit HTTPS `raw_url`.
pub async fn fetch_theme_url(raw_url: &str) -> Result<String> {
    let url = validate_url(raw_url)?;
    let client = build_client()?;
    fetch_text_limited(&client, &url, MAX_IMPORT_THEME_BYTES).await
}

async fn fetch_text_limited(client: &Client, url: &Url, max_bytes: usize) -> Result<String> {
    let mut response = client
        .get(url.clone())
        .send()
        .await
        .map_err(|error| anyhow::anyhow!("theme request failed: {}", error.without_url()))?;
    let status = response.status();
    if status.is_redirection() {
        bail!("theme server attempted a redirect ({status}), which is blocked");
    }
    if !status.is_success() {
        bail!("theme server returned HTTP {status}");
    }
    if let Some(len) = response.content_length()
        && len as usize > max_bytes
    {
        bail!("theme payload exceeds {} KiB limit", max_bytes / 1024);
    }

    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| anyhow::anyhow!("failed reading theme payload: {}", error.without_url()))?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            bail!("theme payload exceeds {} KiB limit", max_bytes / 1024);
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).context("theme payload is not valid UTF-8")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn validates_external_https_urls_strictly() {
        assert!(validate_url(DEFAULT_CATALOG_URL).is_ok());
        assert!(validate_url("https://example.com/themes/neon.json").is_ok());
        assert!(validate_url("https://1.1.1.1/theme.json").is_ok());
        assert!(validate_url("https://[2606:4700:4700::1111]/theme.json").is_ok());

        for bad in [
            "",
            "   ",
            "http://example.com/theme.json",
            "file:///C:/theme.json",
            "https://user:pass@example.com/theme.json",
            "https://localhost/theme.json",
            "https://127.0.0.1/theme.json",
            "https://10.0.0.1/theme.json",
            "https://172.16.0.5/theme.json",
            "https://192.168.1.1/theme.json",
            "https://169.254.169.254/latest/meta-data/",
            "https://100.64.0.1/theme.json",
            "https://[::1]/theme.json",
            "https://[fe80::1]/theme.json",
            "https://[fc00::1]/theme.json",
            "https://[fd12:3456::1]/theme.json",
            "https://[::ffff:127.0.0.1]/theme.json",
            "https://[::ffff:192.168.1.1]/theme.json",
            "https://[::ffff:169.254.169.254]/theme.json",
            "https://example.com/a/../secret.json",
        ] {
            assert!(validate_url(bad).is_err(), "expected rejection for {bad}");
        }
    }

    async fn serve_once(response: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        format!("http://{addr}/test.json")
    }

    #[tokio::test]
    async fn fetch_text_enforces_size_limit_and_blocks_redirects() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let client = Client::builder().redirect(Policy::none()).build().unwrap();

        // Valid JSON response within limit.
        let ok_url = Url::parse(
            &serve_once(
                "HTTP/1.1 200 OK\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"hello\":\"ok\"}",
            )
            .await,
        )
        .unwrap();
        let text = fetch_text_limited(&client, &ok_url, 64).await.unwrap();
        assert_eq!(text, r#"{"hello":"ok"}"#);

        // Redirect must fail cleanly rather than following.
        let redir_url = Url::parse(
            &serve_once(
                "HTTP/1.1 302 Found\r\nLocation: https://evil.example/x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await,
        )
        .unwrap();
        assert!(fetch_text_limited(&client, &redir_url, 1024).await.is_err());

        // Oversized payload must fail cleanly.
        let big_url = Url::parse(
            &serve_once(
                "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\":1}",
            )
            .await,
        )
        .unwrap();
        assert!(fetch_text_limited(&client, &big_url, 32).await.is_err());
    }
}
