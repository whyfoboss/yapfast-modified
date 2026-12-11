//! Asynchronous HTTP message translation client with timeout, response-size cap,
//! proxy support, and panic-free JSON parsing.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::Client;
use serde_json::Value;
use url::Url;

/// Public Google Translate GTX JSON endpoint (zero API key required).
pub const DEFAULT_GTX_URL: &str = "https://translate.googleapis.com/translate_a/single";

/// Per-request network timeout.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

/// Maximum response body size read into memory (128 KiB).
pub const MAX_RESPONSE_BYTES: usize = 128 * 1024;

/// Maximum Unicode scalar values sent in a single translation request.
pub const MAX_INPUT_CHARS: usize = 4000;

/// Parsed translation result returned by the provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslationOutput {
    pub text: String,
    pub source_lang: Option<String>,
}

/// UTF-8 safe truncation to at most [`MAX_INPUT_CHARS`] scalar values.
pub fn truncate_for_translate(text: &str) -> &str {
    match text.char_indices().nth(MAX_INPUT_CHARS) {
        Some((byte_idx, _)) => &text[..byte_idx],
        None => text,
    }
}

fn valid_lang_code(code: &str) -> bool {
    let trimmed = code.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 16
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Safely parses a Google Translate GTX JSON payload (`[[["translated","orig",...]], null, "en", ...]`).
pub fn parse_gtx_response(bytes: &[u8]) -> Result<TranslationOutput> {
    let root: Value =
        serde_json::from_slice(bytes).context("Translation provider returned invalid JSON.")?;
    let segments = root
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Translation provider returned an unexpected response format."))?;

    let mut translated = String::new();
    for segment in segments {
        if let Some(part) = segment
            .as_array()
            .and_then(|pair| pair.first())
            .and_then(Value::as_str)
        {
            translated.push_str(part);
        }
    }

    if translated.trim().is_empty() {
        bail!("Translation provider returned an empty translation.");
    }

    let source_lang = root
        .as_array()
        .and_then(|arr| arr.get(2))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 16)
        .map(str::to_owned);

    Ok(TranslationOutput {
        text: translated,
        source_lang,
    })
}

static CACHED_CLIENT: Mutex<Option<(Option<crate::net::Proxy>, Client)>> = Mutex::new(None);

fn build_client(proxy: Option<&crate::net::Proxy>) -> Result<Client> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut builder = Client::builder()
        .user_agent(format!("yapfast-translate/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(6))
        .pool_idle_timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none());
    if let Some(proxy) = proxy {
        match proxy.for_reqwest() {
            Ok(reqwest_proxy) => builder = builder.proxy(reqwest_proxy),
            Err(error) => {
                tracing::warn!(
                    proxy = %proxy.redacted(),
                    %error,
                    "configured proxy could not be applied to translation client; connecting directly"
                );
            }
        }
    }
    builder
        .build()
        .context("Could not initialize HTTP client for translation.")
}

fn cached_client() -> Result<Client> {
    let current_proxy = crate::net::proxy();
    let mut guard = CACHED_CLIENT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((cached_proxy, client)) = guard.as_ref()
        && cached_proxy == &current_proxy
    {
        return Ok(client.clone());
    }
    let client = build_client(current_proxy.as_ref())?;
    *guard = Some((current_proxy, client.clone()));
    Ok(client)
}

/// Translates `text` into `target_lang` using the default GTX provider.
pub async fn translate(text: &str, target_lang: &str) -> Result<TranslationOutput> {
    translate_with_url(DEFAULT_GTX_URL, text, target_lang, REQUEST_TIMEOUT).await
}

/// Translates `text` against an explicit provider `base_url` and `timeout` (also used in tests).
pub async fn translate_with_url(
    base_url: &str,
    text: &str,
    target_lang: &str,
    timeout: Duration,
) -> Result<TranslationOutput> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        bail!("Nothing to translate.");
    }
    let target = target_lang.trim();
    if !valid_lang_code(target) {
        bail!("Invalid target language.");
    }
    let input = truncate_for_translate(trimmed);

    let mut url = Url::parse(base_url).context("Invalid translation endpoint URL.")?;
    if !matches!(url.scheme(), "https" | "http") {
        bail!("Translation endpoint must use HTTP or HTTPS.");
    }
    url.query_pairs_mut()
        .append_pair("client", "gtx")
        .append_pair("sl", "auto")
        .append_pair("tl", target)
        .append_pair("dt", "t")
        .append_pair("q", input);

    let client = cached_client()?;
    let mut response = client
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                anyhow!("Translation timed out.")
            } else {
                anyhow!("Translation request failed.")
            }
        })?;

    let status = response.status();
    if !status.is_success() {
        if status.as_u16() == 429 {
            bail!("Translation rate-limited. Try again shortly.");
        }
        bail!("Translation failed (HTTP {}).", status.as_u16());
    }

    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("Interrupted while reading translation response."))?
    {
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            bail!("Translation response exceeded size limit.");
        }
        body.extend_from_slice(&chunk);
    }

    parse_gtx_response(&body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn serve_once(response: &'static str, delay: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut req = [0u8; 2048];
                let _ = socket.read(&mut req).await;
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}/translate_a/single")
    }

    #[test]
    fn parse_gtx_joins_multiple_segments_and_source_language() {
        let raw = br#"[[["\u041f\u0440\u0438\u0432\u0435\u0442, ","Hello, ",null,null,1],["\u043c\u0438\u0440!","world!",null,null,1]],null,"en"]"#;
        let parsed = parse_gtx_response(raw).unwrap();
        assert_eq!(parsed.text, "Привет, мир!");
        assert_eq!(parsed.source_lang.as_deref(), Some("en"));
    }

    #[test]
    fn parse_gtx_rejects_malformed_empty_and_non_utf8_safely() {
        assert!(parse_gtx_response(b"").is_err());
        assert!(parse_gtx_response(b"{}").is_err());
        assert!(parse_gtx_response(b"[[], null, \"en\"]").is_err());
        assert!(parse_gtx_response(b"[[[\"   \", \"x\"]]]").is_err());
        assert!(parse_gtx_response(&[0xff, 0xfe, 0x00]).is_err());
    }

    #[test]
    fn truncate_for_translate_is_utf8_safe() {
        let text = "Привет😀".repeat(700);
        let cut = truncate_for_translate(&text);
        assert_eq!(cut.chars().count(), MAX_INPUT_CHARS);
    }

    #[tokio::test]
    async fn mock_http_provider_succeeds_handles_errors_and_timeouts() {
        let ok_body = r#"[[["Привет мир","Hello world",null,null,1]],null,"en"]"#;
        let ok_http: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                ok_body.len(),
                ok_body
            )
            .into_boxed_str(),
        );
        let url = serve_once(ok_http, Duration::ZERO).await;
        let out = translate_with_url(&url, "Hello world", "ru", Duration::from_secs(3))
            .await
            .unwrap();
        assert_eq!(out.text, "Привет мир");
        assert_eq!(out.source_lang.as_deref(), Some("en"));

        let rate_limited =
            "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let url_429 = serve_once(rate_limited, Duration::ZERO).await;
        let err = translate_with_url(&url_429, "Hello", "ru", Duration::from_secs(3))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("rate-limited"));

        let slow_url = serve_once(ok_http, Duration::from_millis(500)).await;
        let timeout_err = translate_with_url(&slow_url, "Hello", "ru", Duration::from_millis(80))
            .await
            .unwrap_err();
        assert!(timeout_err.to_string().contains("timed out"));
    }
}
