//! Network settings for regions where Discord or calls are blocked or throttled:
//! - A proxy (`http://`, `https://`, `socks5://`, `socks5h://`) for HTTPS requests,
//!   WebSockets, and the local hCaptcha relay ([`crate::captcha`]).
//! - Pre-discovery UDP priming packets before a voice/Go Live socket sends its
//!   74-byte address discovery datagram (the Drover technique).
//!
//! Call media UDP packets themselves are never sent through an HTTP/SOCKS proxy.
//! Credentials in proxy URLs are never logged, Debug-formatted, or echoed in errors.

use std::{
    fmt,
    pin::Pin,
    sync::{Arc, PoisonError, RwLock},
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use base64::Engine;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpStream, UdpSocket},
};

/// Default Drover priming packets in hex, in send order.
pub const DROVER_PACKETS: &str = "00, 01";
/// Default Drover pause after sending priming packets before IP discovery.
pub const DROVER_DELAY: Duration = Duration::from_millis(50);
/// Maximum allowed delay after priming before address discovery.
pub const MOST_DELAY: Duration = Duration::from_millis(500);
/// Maximum number of UDP priming packets allowed before discovery.
pub const MAX_PRIME_PACKETS: usize = 16;
/// Maximum payload size per priming datagram.
pub const MAX_PRIME_PACKET_BYTES: usize = 1200;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// How a configured proxy is spoken to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `http://`: plaintext TCP HTTP proxy using `CONNECT` for WebSockets.
    Http,
    /// `https://`: TLS-wrapped HTTP proxy using `CONNECT` for WebSockets.
    Https,
    /// `socks5://`: client resolves hostnames locally, then tunnels by IP.
    Socks5,
    /// `socks5h://`: proxy resolves hostnames remotely.
    Socks5h,
}

impl Kind {
    fn scheme(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Socks5 => "socks5",
            Self::Socks5h => "socks5h",
        }
    }

    fn default_port(self) -> u16 {
        match self {
            Self::Http => 8080,
            Self::Https => 443,
            Self::Socks5 | Self::Socks5h => 1080,
        }
    }
}

/// A validated proxy configuration with redacted formatting so credentials never leak.
#[derive(Clone, PartialEq, Eq)]
pub struct Proxy {
    pub kind: Kind,
    pub host: String,
    pub port: u16,
    login: Option<(String, String)>,
    url: String,
}

impl fmt::Debug for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Proxy").field(&self.redacted()).finish()
    }
}

impl Proxy {
    /// Parses `http://`, `https://`, `socks5://`, or `socks5h://` proxy URLs.
    /// Rejects empty values, unsupported schemes, missing hosts, port `0`,
    /// non-root paths, queries, and fragments without echoing credentials.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        if text.is_empty() {
            bail!("Proxy URL is empty.");
        }
        let url = url::Url::parse(text).map_err(|_| {
            anyhow::anyhow!(
                "Invalid proxy URL. Use http://, https://, socks5:// or socks5h://host:port."
            )
        })?;
        let kind = match url.scheme() {
            "http" => Kind::Http,
            "https" => Kind::Https,
            "socks5" => Kind::Socks5,
            "socks5h" => Kind::Socks5h,
            _ => {
                bail!("Unsupported proxy scheme. Use http://, https://, socks5:// or socks5h://.");
            }
        };
        let Some(raw_host) = url.host_str().filter(|host| !host.is_empty()) else {
            bail!("Proxy URL must include a host.");
        };
        if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
            bail!("Proxy URL cannot include a path, query, or fragment.");
        }
        let host = raw_host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned();
        if host.is_empty() {
            bail!("Proxy URL must include a host.");
        }
        let port = match url.port() {
            Some(0) => bail!("Proxy port cannot be 0."),
            Some(port) => port,
            None => kind.default_port(),
        };
        let decode = |part: &str| {
            percent_decode(part)
                .map_err(|_| anyhow::anyhow!("Proxy credentials must be valid UTF-8."))
        };
        let has_login = !url.username().is_empty() || url.password().is_some();
        let login = has_login
            .then(|| -> Result<_> {
                Ok((
                    decode(url.username())?,
                    decode(url.password().unwrap_or(""))?,
                ))
            })
            .transpose()?;
        if let Some((user, password)) = &login
            && matches!(kind, Kind::Socks5 | Kind::Socks5h)
            && (user.len() > 255 || password.len() > 255)
        {
            bail!("SOCKS5 username and password must be at most 255 bytes each.");
        }
        Ok(Self {
            kind,
            host,
            port,
            login,
            url: text.to_owned(),
        })
    }

    /// Returns a display/log-safe proxy URL with any username/password replaced by `***@`.
    pub fn redacted(&self) -> String {
        let auth = if self.login.is_some() { "***@" } else { "" };
        if self.host.contains(':') {
            format!(
                "{}://{}[{}]:{}",
                self.kind.scheme(),
                auth,
                self.host,
                self.port
            )
        } else {
            format!(
                "{}://{}{}:{}",
                self.kind.scheme(),
                auth,
                self.host,
                self.port
            )
        }
    }

    /// Returns the reqwest proxy configuration for HTTP/HTTPS clients.
    pub(crate) fn for_reqwest(&self) -> reqwest::Result<reqwest::Proxy> {
        reqwest::Proxy::all(&self.url)
    }

    /// Opens a tunneled stream to `host:port` through the proxy.
    pub(crate) async fn tunnel(
        &self,
        host: &str,
        port: u16,
        tls: &Arc<rustls::ClientConfig>,
    ) -> Result<Transport> {
        let redacted = self.redacted();
        let tcp = tokio::time::timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect((self.host.as_str(), self.port)),
        )
        .await
        .with_context(|| format!("timed out connecting to proxy {redacted}"))?
        .with_context(|| format!("could not reach proxy {redacted}"))?;
        let mut transport = match self.kind {
            Kind::Https => {
                let server_name = rustls::pki_types::ServerName::try_from(self.host.clone())
                    .map_err(|_| anyhow::anyhow!("invalid TLS server name for proxy {redacted}"))?;
                let stream = tokio::time::timeout(
                    CONNECT_TIMEOUT,
                    tokio_rustls::TlsConnector::from(tls.clone()).connect(server_name, tcp),
                )
                .await
                .with_context(|| format!("timed out during TLS handshake with proxy {redacted}"))?
                .with_context(|| format!("TLS handshake with proxy {redacted} failed"))?;
                Transport::Tls(Box::new(stream))
            }
            Kind::Http | Kind::Socks5 | Kind::Socks5h => Transport::Plain(tcp),
        };
        match self.kind {
            Kind::Http | Kind::Https => {
                tokio::time::timeout(
                    CONNECT_TIMEOUT,
                    self.http_connect(&mut transport, host, port),
                )
                .await
                .with_context(|| format!("timed out opening CONNECT tunnel via {redacted}"))??;
            }
            Kind::Socks5 | Kind::Socks5h => {
                tokio::time::timeout(
                    CONNECT_TIMEOUT,
                    self.socks5_connect(&mut transport, host, port),
                )
                .await
                .with_context(|| format!("timed out opening SOCKS5 tunnel via {redacted}"))??;
            }
        }
        Ok(transport)
    }

    async fn http_connect<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        stream: &mut S,
        host: &str,
        port: u16,
    ) -> Result<()> {
        let target = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
        if let Some((user, password)) = &self.login {
            let encoded =
                base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
            request.push_str("Proxy-Authorization: Basic ");
            request.push_str(&encoded);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await?;
        stream.flush().await?;
        // Read response header a byte at a time so no tunneled application bytes are consumed early.
        let mut head = Vec::with_capacity(128);
        while !head.ends_with(b"\r\n\r\n") {
            if head.len() > 8 * 1024 {
                bail!("proxy response header to CONNECT is too large");
            }
            let byte = stream
                .read_u8()
                .await
                .context("proxy closed connection during CONNECT")?;
            head.push(byte);
        }
        let status = String::from_utf8_lossy(&head);
        let line = status.lines().next().unwrap_or_default();
        let code = line.split_whitespace().nth(1).unwrap_or_default();
        if code != "200" {
            bail!("proxy refused CONNECT tunnel: {line}");
        }
        Ok(())
    }

    async fn socks5_connect<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        stream: &mut S,
        host: &str,
        port: u16,
    ) -> Result<()> {
        let greeting: &[u8] = if self.login.is_some() {
            &[5, 2, 0, 2]
        } else {
            &[5, 1, 0]
        };
        stream.write_all(greeting).await?;
        stream.flush().await?;
        let mut chosen = [0u8; 2];
        stream.read_exact(&mut chosen).await?;
        match (chosen, &self.login) {
            ([5, 0], _) => {}
            ([5, 2], Some((user, password))) => {
                let (user, password) = (user.as_bytes(), password.as_bytes());
                let (Ok(user_len), Ok(password_len)) =
                    (u8::try_from(user.len()), u8::try_from(password.len()))
                else {
                    bail!("SOCKS5 username and password must be at most 255 bytes each");
                };
                let mut login = Vec::with_capacity(3 + user.len() + password.len());
                login.push(1);
                login.push(user_len);
                login.extend_from_slice(user);
                login.push(password_len);
                login.extend_from_slice(password);
                stream.write_all(&login).await?;
                stream.flush().await?;
                let mut answer = [0u8; 2];
                stream.read_exact(&mut answer).await?;
                if answer[1] != 0 {
                    bail!("SOCKS5 proxy rejected credentials");
                }
            }
            ([5, 0xff], _) => bail!("SOCKS5 proxy rejected authentication methods"),
            (other, _) => bail!("invalid SOCKS5 greeting reply ({other:?})"),
        }

        let mut request = vec![5, 1, 0];
        let ip = match self.kind {
            Kind::Socks5h => host.parse::<std::net::IpAddr>().ok(),
            Kind::Socks5 => match host.parse() {
                Ok(ip) => Some(ip),
                Err(_) => Some(
                    tokio::net::lookup_host((host, port))
                        .await
                        .with_context(|| format!("could not resolve {host}"))?
                        .next()
                        .with_context(|| format!("{host} has no resolved address"))?
                        .ip(),
                ),
            },
            Kind::Http | Kind::Https => unreachable!(),
        };
        match ip {
            Some(std::net::IpAddr::V4(ip)) => {
                request.push(1);
                request.extend_from_slice(&ip.octets());
            }
            Some(std::net::IpAddr::V6(ip)) => {
                request.push(4);
                request.extend_from_slice(&ip.octets());
            }
            None => {
                let Ok(length) = u8::try_from(host.len()) else {
                    bail!("target hostname is too long for SOCKS5");
                };
                request.push(3);
                request.push(length);
                request.extend_from_slice(host.as_bytes());
            }
        }
        request.extend_from_slice(&port.to_be_bytes());
        stream.write_all(&request).await?;
        stream.flush().await?;

        let mut answer = [0u8; 4];
        stream.read_exact(&mut answer).await?;
        if answer[1] != 0 {
            bail!(
                "SOCKS5 proxy failed to connect ({})",
                socks5_reply(answer[1])
            );
        }
        let rest = match answer[3] {
            1 => 4,
            4 => 16,
            3 => usize::from(stream.read_u8().await?),
            other => bail!("SOCKS5 proxy returned unsupported address type {other}"),
        };
        let mut bound = vec![0u8; rest + 2];
        stream.read_exact(&mut bound).await?;
        Ok(())
    }
}

/// Underlying stream for WebSockets (direct TCP, HTTP/SOCKS5 tunnel,
/// TLS-wrapped HTTPS tunnel, or in-process auto-connectivity TLS stream).
#[derive(Debug)]
pub(crate) enum Transport {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    AutoTls(
        Box<tokio_rustls::client::TlsStream<crate::connectivity::tls_frag::FragmentingTcpStream>>,
    ),
}

impl AsyncRead for Transport {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
            Self::AutoTls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Transport {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
            Self::AutoTls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
            Self::AutoTls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
            Self::AutoTls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}

fn socks5_reply(code: u8) -> &'static str {
    match code {
        1 => "general failure",
        2 => "not allowed by ruleset",
        3 => "network unreachable",
        4 => "host unreachable",
        5 => "connection refused",
        6 => "TTL expired",
        7 => "command not supported",
        8 => "address type not supported",
        _ => "unknown reply",
    }
}

fn percent_decode(text: &str) -> Result<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%'
            && let Some(hex) = text.get(at + 1..at + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    Ok(String::from_utf8(out)?)
}

/// Packets and delay sent before a call socket's 74-byte UDP address discovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prime {
    pub packets: Vec<Vec<u8>>,
    pub delay: Duration,
}

impl Prime {
    /// Default Drover sequence (`00`, `01`, 50 ms delay).
    pub fn drover() -> Self {
        Self {
            packets: vec![vec![0], vec![1]],
            delay: DROVER_DELAY,
        }
    }

    /// Parses one hex packet (allowing optional `0x` prefix and whitespace).
    pub fn parse_packet(text: &str) -> Result<Vec<u8>> {
        let digits: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        let digits = digits
            .strip_prefix("0x")
            .or_else(|| digits.strip_prefix("0X"))
            .unwrap_or(&digits);
        if digits.is_empty() {
            bail!("Priming packet is empty.");
        }
        if !digits.len().is_multiple_of(2) {
            bail!("Hex packet must have an even number of digits.");
        }
        if digits.len() > 2 * MAX_PRIME_PACKET_BYTES {
            bail!("Priming packet must be at most {MAX_PRIME_PACKET_BYTES} bytes.");
        }
        (0..digits.len())
            .step_by(2)
            .map(|at| {
                u8::from_str_radix(&digits[at..at + 2], 16)
                    .map_err(|_| anyhow::anyhow!("Priming packet must contain valid hex bytes."))
            })
            .collect()
    }

    /// Parses comma- or newline-separated hex packets (`00, 01`).
    pub fn parse_packets(text: &str) -> Result<Vec<Vec<u8>>> {
        let mut packets = Vec::new();
        for part in text
            .split([',', '\n'])
            .map(str::trim)
            .filter(|part| !part.is_empty())
        {
            if packets.len() >= MAX_PRIME_PACKETS {
                bail!("At most {MAX_PRIME_PACKETS} priming packets may be sent.");
            }
            packets.push(Self::parse_packet(part)?);
        }
        Ok(packets)
    }

    /// Builds a [`Prime`] from the settings fields (`first_custom`, `packets_csv`, `delay_ms`).
    pub fn from_inputs(first_custom: &str, packets_csv: &str, delay_ms: u32) -> Result<Self> {
        let mut packets = Vec::new();
        let first = first_custom.trim();
        if !first.is_empty() {
            packets.push(Self::parse_packet(first)?);
        }
        for packet in Self::parse_packets(packets_csv)? {
            if packets.len() >= MAX_PRIME_PACKETS {
                bail!("At most {MAX_PRIME_PACKETS} priming packets may be sent.");
            }
            packets.push(packet);
        }
        Ok(Self {
            packets,
            delay: Duration::from_millis(u64::from(delay_ms)).min(MOST_DELAY),
        })
    }
}

static PROXY: RwLock<Option<Proxy>> = RwLock::new(None);
static PRIME: RwLock<Option<Prime>> = RwLock::new(None);

/// Sets the process-wide proxy used by subsequent Discord HTTP/WS/hCaptcha clients.
pub fn set_proxy(proxy: Option<Proxy>) {
    let has_proxy = proxy.is_some();
    *PROXY.write().unwrap_or_else(PoisonError::into_inner) = proxy;
    if has_proxy {
        crate::connectivity::bridge::shutdown_bridge();
    }
    crate::connectivity::invalidate_caches();
}

/// Returns the active proxy configuration, if any.
pub fn proxy() -> Option<Proxy> {
    PROXY.read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Sets the built-in Discord block bypass mode (`AutoTurkey` by default, or `Off`).
pub fn set_bypass_mode(mode: crate::connectivity::BypassMode) {
    crate::connectivity::set_bypass_mode(mode);
}

/// Returns the active built-in Discord block bypass mode.
pub fn bypass_mode() -> crate::connectivity::BypassMode {
    crate::connectivity::bypass_mode()
}

/// Resets per-session connectivity caches and diagnostics on logout, account
/// switch, or explicit retry.
pub fn reset_connectivity_session() {
    crate::connectivity::reset_session();
}

/// Cancels active transport probes and shuts down the restricted loopback bridge.
pub fn shutdown_connectivity() {
    crate::connectivity::shutdown();
}

/// Returns an anonymized snapshot of local Discord connectivity diagnostics.
pub fn connectivity_snapshot() -> crate::connectivity::DiagnosticsSnapshot {
    crate::connectivity::diagnostics_snapshot()
}

/// Snapshots the effective process-wide network settings for child stream
/// workers (sent only over private stdin IPC, never via argv).
pub fn worker_config() -> crate::connectivity::WorkerNetworkConfig {
    let proxy_url = proxy().map(|p| p.url);
    let prime = prime_setting().map(|p| crate::connectivity::PrimeConfig::from(&p));
    crate::connectivity::WorkerNetworkConfig {
        bypass_mode: bypass_mode(),
        proxy_url,
        prime,
    }
}

/// Applies a [`crate::connectivity::WorkerNetworkConfig`] received over IPC
/// inside `--stream-worker` before any sockets are opened.
pub fn apply_worker_config(config: crate::connectivity::WorkerNetworkConfig) {
    set_bypass_mode(config.bypass_mode);
    match config.proxy_url.as_deref().map(Proxy::parse) {
        Some(Ok(proxy)) => set_proxy(Some(proxy)),
        Some(Err(error)) => {
            tracing::warn!(%error, "ignoring invalid proxy URL in stream worker IPC");
            set_proxy(None);
        }
        None => set_proxy(None),
    }
    set_prime(config.prime.map(Prime::from));
}

/// Sets the UDP priming configuration for subsequent voice/stream connections.
pub fn set_prime(prime: Option<Prime>) {
    *PRIME.write().unwrap_or_else(PoisonError::into_inner) = prime;
}

/// Returns the active UDP priming configuration, if any.
pub fn prime_setting() -> Option<Prime> {
    PRIME.read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Attaches the configured proxy to a `reqwest::ClientBuilder` without logging secrets.
/// Used by non-Discord clients (updater, themes, hCaptcha relay) which stay
/// outside automatic Discord bypass handling.
pub(crate) fn with_proxy(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    match proxy().map(|p| (p.redacted(), p.for_reqwest())) {
        Some((_, Ok(proxy))) => builder.proxy(proxy),
        Some((redacted, Err(error))) => {
            tracing::warn!(proxy = %redacted, %error, "configured proxy could not be applied; connecting directly");
            builder
        }
        None => builder,
    }
}

/// Attaches Discord transport handling to `Api`'s `reqwest::ClientBuilder`:
/// - An explicitly configured manual proxy always takes precedence.
/// - Otherwise, eligible Discord HTTPS destinations use the restricted
///   in-process loopback CONNECT bridge when `BypassMode::AutoTurkey` is active,
///   preserving HTTP/2 reuse, full TLS certificate validation, and cookies.
/// - Non-Discord hosts and `BypassMode::Off` stay direct with zero bridge use.
pub(crate) fn with_discord_transport(
    mut builder: reqwest::ClientBuilder,
) -> reqwest::ClientBuilder {
    if let Some(fixture) = crate::connectivity::policy::active_fixture() {
        builder = builder.dns_resolver(Arc::new(FixtureDnsResolver(fixture.clone())));
        if let Some(tls) = fixture.tls_config.as_ref() {
            let mut tls = (**tls).clone();
            if tls.alpn_protocols.is_empty() {
                tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            }
            builder = builder.tls_backend_preconfigured(tls);
        }
        builder = builder.connect_timeout(fixture.budget.total_budget);
    }
    if proxy().is_some() {
        return with_proxy(builder);
    }
    builder.proxy(reqwest::Proxy::custom(|url| {
        if proxy().is_some() || !crate::connectivity::bypass_mode().is_auto() {
            return None;
        }
        if !crate::connectivity::policy::is_eligible_https_url(url) {
            return None;
        }
        crate::connectivity::bridge::ensure_bridge().map(|ep| ep.proxy_url)
    }))
}

struct FixtureDnsResolver(Arc<crate::connectivity::TestFixture>);

impl reqwest::dns::Resolve for FixtureDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let fixture = self.0.clone();
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let port = fixture.port_override.unwrap_or(0);
            match (fixture.system_dns)(&host, port) {
                Some(addrs) if !addrs.is_empty() => {
                    Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
                }
                _ => Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("fixture DNS failed for {host}"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>),
            }
        })
    }
}

/// Sends `prime.packets` on `udp` before address discovery and sleeps `prime.delay` (capped).
pub(crate) async fn prime(udp: &UdpSocket, prime: &Prime) {
    for packet in &prime.packets {
        if let Err(error) = udp.send(packet).await {
            tracing::debug!(%error, length = packet.len(), "a priming packet could not be sent");
        }
    }
    tracing::debug!(
        packets = prime.packets.len(),
        delay_ms = prime.delay.min(MOST_DELAY).as_millis() as u64,
        "voice UDP primed before address discovery"
    );
    tokio::time::sleep(prime.delay.min(MOST_DELAY)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn reads_proxy_urls() {
        let proxy = Proxy::parse("socks5h://me:p%40ss@127.0.0.1:9050").unwrap();
        assert_eq!(proxy.kind, Kind::Socks5h);
        assert_eq!((proxy.host.as_str(), proxy.port), ("127.0.0.1", 9050));
        assert_eq!(proxy.login, Some(("me".into(), "p@ss".into())));

        let https = Proxy::parse(" https://[::1]:8443 ").unwrap();
        assert_eq!(
            (https.kind, https.host.as_str(), https.port),
            (Kind::Https, "::1", 8443)
        );

        let http = Proxy::parse("http://proxy.example/").unwrap();
        assert_eq!((http.kind, http.port, http.login), (Kind::Http, 8080, None));

        assert!(Proxy::parse("").is_err());
        assert!(Proxy::parse("ftp://x:21").is_err());
        assert!(Proxy::parse("http://proxy.example:0").is_err());
        assert!(Proxy::parse("http://proxy.example/path").is_err());
        assert!(Proxy::parse("not a url").is_err());
    }

    #[test]
    fn redacts_proxy_credentials_in_debug_and_errors() {
        let proxy = Proxy::parse("http://alice:TopSecret99@127.0.0.1:8080").unwrap();
        let debug = format!("{proxy:?}");
        let redacted = proxy.redacted();
        assert!(!debug.contains("TopSecret99"), "{debug}");
        assert!(!debug.contains("alice"), "{debug}");
        assert!(!redacted.contains("TopSecret99"), "{redacted}");
        assert_eq!(redacted, "http://***@127.0.0.1:8080");

        let err = Proxy::parse("http://alice:TopSecret99@127.0.0.1:8080/badpath")
            .unwrap_err()
            .to_string();
        assert!(!err.contains("TopSecret99"), "{err}");
        assert!(!err.contains("alice"), "{err}");
    }

    #[test]
    fn reads_packets_in_hex_and_validates_inputs() {
        assert_eq!(
            Prime::parse_packets(DROVER_PACKETS).unwrap(),
            vec![vec![0], vec![1]]
        );
        assert_eq!(
            Prime::parse_packets("0xdeadbeef, 00 ff\n").unwrap(),
            vec![vec![0xde, 0xad, 0xbe, 0xef], vec![0, 0xff]]
        );
        assert_eq!(
            Prime::from_inputs("aa bb", "00, 01", 9999).unwrap(),
            Prime {
                packets: vec![vec![0xaa, 0xbb], vec![0], vec![1]],
                delay: MOST_DELAY,
            }
        );
        assert!(Prime::parse_packets("abc").is_err());
        assert!(Prime::parse_packets("zz").is_err());
        assert!(Prime::parse_packets("").unwrap().is_empty());
        assert!(Prime::from_inputs("zz", "00", 50).is_err());
    }

    #[tokio::test]
    async fn primes_then_discovers_from_the_same_port() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        udp.connect(server.local_addr().unwrap()).await.unwrap();
        let started = std::time::Instant::now();
        prime(&udp, &Prime::drover()).await;
        udp.send(&[7u8; 74]).await.unwrap();
        let mut got = Vec::new();
        let mut buffer = [0u8; 1500];
        for _ in 0..3 {
            let (length, from) = server.recv_from(&mut buffer).await.unwrap();
            assert_eq!(from, udp.local_addr().unwrap());
            got.push((buffer[..length].to_vec(), started.elapsed()));
        }
        assert_eq!(got[0].0, vec![0]);
        assert_eq!(got[1].0, vec![1]);
        assert_eq!(got[2].0, vec![7u8; 74]);
        assert!(got[2].1 >= DROVER_DELAY, "discovery came {:?} in", got[2].1);
    }

    async fn socks5_proxy(to: std::net::SocketAddr) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut greeting = [0u8; 4];
            client.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 2, 0, 2]);
            client.write_all(&[5, 2]).await.unwrap();
            let mut head = [0u8; 2];
            client.read_exact(&mut head).await.unwrap();
            let mut user = vec![0u8; usize::from(head[1])];
            client.read_exact(&mut user).await.unwrap();
            let length = client.read_u8().await.unwrap();
            let mut password = vec![0u8; usize::from(length)];
            client.read_exact(&mut password).await.unwrap();
            assert_eq!(
                (user.as_slice(), password.as_slice()),
                (&b"me"[..], &b"pw"[..])
            );
            client.write_all(&[1, 0]).await.unwrap();
            let mut request = [0u8; 4];
            client.read_exact(&mut request).await.unwrap();
            assert_eq!(&request[..3], &[5, 1, 0]);
            assert_eq!(request[3], 3);
            let length = client.read_u8().await.unwrap();
            let mut name = vec![0u8; usize::from(length) + 2];
            client.read_exact(&mut name).await.unwrap();
            assert_eq!(&name[..usize::from(length)], b"localhost");
            client
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                .await
                .unwrap();
            let mut server = TcpStream::connect(to).await.unwrap();
            tokio::io::copy_bidirectional(&mut client, &mut server)
                .await
                .ok();
        });
        at
    }

    async fn http_proxy(to: std::net::SocketAddr) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(client.read_u8().await.unwrap());
            }
            let head = String::from_utf8(head).unwrap();
            assert!(head.starts_with("CONNECT localhost:"), "{head}");
            assert!(
                head.contains("Proxy-Authorization: Basic bWU6cHc=\r\n"),
                "{head}"
            );
            client
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .unwrap();
            let mut server = TcpStream::connect(to).await.unwrap();
            tokio::io::copy_bidirectional(&mut client, &mut server)
                .await
                .ok();
        });
        at
    }

    async fn echo() -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (mut read, mut write) = stream.split();
            tokio::io::copy(&mut read, &mut write).await.ok();
        });
        at
    }

    async fn round_trip(proxy: &Proxy, to: std::net::SocketAddr) {
        let tls = crate::websocket::config().unwrap();
        let mut stream = proxy.tunnel("localhost", to.port(), &tls).await.unwrap();
        stream.write_all(b"hello discord").await.unwrap();
        stream.flush().await.unwrap();
        let mut back = [0u8; 13];
        stream.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"hello discord");
    }

    #[tokio::test]
    async fn tunnels_through_socks5_with_a_login() {
        let to = echo().await;
        let at = socks5_proxy(to).await;
        let proxy = Proxy::parse(&format!("socks5h://me:pw@{at}")).unwrap();
        round_trip(&proxy, to).await;
    }

    #[tokio::test]
    async fn tunnels_through_an_http_proxy_with_a_login() {
        let to = echo().await;
        let at = http_proxy(to).await;
        let proxy = Proxy::parse(&format!("http://me:pw@{at}")).unwrap();
        round_trip(&proxy, to).await;
    }

    #[tokio::test]
    async fn a_refused_tunnel_says_so() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(client.read_u8().await.unwrap());
            }
            client
                .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                .await
                .unwrap();
        });
        let tls = crate::websocket::config().unwrap();
        let proxy = Proxy::parse(&format!("http://{at}")).unwrap();
        let error = proxy.tunnel("localhost", 443, &tls).await.unwrap_err();
        assert!(error.to_string().contains("407"), "{error}");
    }
}
