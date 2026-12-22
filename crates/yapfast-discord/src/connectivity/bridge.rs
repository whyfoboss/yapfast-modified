//! Restricted in-process loopback HTTP CONNECT bridge used exclusively by
//! `Api`'s `reqwest` client for verified Discord HTTPS destinations when
//! `BypassMode::AutoTurkey` is active and no manual proxy is configured.
//!
//! Security invariants:
//! - Listens only on `127.0.0.1:0` (ephemeral loopback port).
//! - Requires a per-session 256-bit random `Proxy-Authorization: Basic` token
//!   checked in constant time.
//! - Accepts only `CONNECT <host>:<port> HTTP/1.1` for destinations approved
//!   by [`super::policy::is_eligible_destination`].
//! - Never decrypts TLS, never caches HTTP payloads, and bounds concurrency,
//!   header size, and ClientHello buffering.

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use base64::Engine;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, watch},
    time::timeout,
};

use super::{policy, tls_frag};

const MAX_CONCURRENT_TUNNELS: usize = 64;
const MAX_CONNECT_HEADER_BYTES: usize = 8 * 1024;
const CONNECT_HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const CLIENT_HELLO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct BridgeEndpoint {
    pub addr: SocketAddr,
    pub proxy_url: String,
    pub expected_auth_header: String,
}

struct BridgeHandle {
    endpoint: BridgeEndpoint,
    runtime_id: tokio::runtime::Id,
    alive: Arc<AtomicBool>,
    shutdown: watch::Sender<bool>,
}

static BRIDGE: Mutex<Option<BridgeHandle>> = Mutex::new(None);

/// Returns a running loopback bridge endpoint bound on the current Tokio
/// runtime, starting one lazily if needed. Returns `None` if called outside
/// any Tokio runtime.
pub fn ensure_bridge() -> Option<BridgeEndpoint> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    let runtime_id = handle.id();

    let mut slot = BRIDGE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(existing) = slot.as_ref()
        && existing.alive.load(Ordering::Acquire)
        && existing.runtime_id == runtime_id
        && !*existing.shutdown.borrow()
    {
        return Some(existing.endpoint.clone());
    }

    // Retire any stale handle from a previous runtime or shutdown.
    if let Some(old) = slot.take() {
        let _ = old.shutdown.send(true);
    }

    let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).ok()?;
    std_listener.set_nonblocking(true).ok()?;
    let addr = std_listener.local_addr().ok()?;
    let _enter = handle.enter();
    let listener = TcpListener::from_std(std_listener).ok()?;

    let secret_bytes: [u8; 32] = rand::random();
    let mut secret_hex = String::with_capacity(64);
    for b in secret_bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut secret_hex, "{b:02x}");
    }
    let basic_b64 = base64::engine::general_purpose::STANDARD.encode(format!("yf:{secret_hex}"));
    let expected_auth_header = format!("Basic {basic_b64}");
    let proxy_url = format!("http://yf:{secret_hex}@{addr}");
    let endpoint = BridgeEndpoint {
        addr,
        proxy_url,
        expected_auth_header: expected_auth_header.clone(),
    };

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let alive = Arc::new(AtomicBool::new(true));
    let task_alive = alive.clone();
    let expected_auth = Arc::new(expected_auth_header);
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_TUNNELS));

    handle.spawn(async move {
        struct AliveGuard(Arc<AtomicBool>);
        impl Drop for AliveGuard {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _alive_guard = AliveGuard(task_alive);

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    let Ok((stream, peer)) = accepted else {
                        break;
                    };
                    if !peer.ip().is_loopback() {
                        continue;
                    }
                    let Ok(permit) = permits.clone().try_acquire_owned() else {
                        let mut s = stream;
                        let _ = s.write_all(b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n").await;
                        continue;
                    };
                    let auth = expected_auth.clone();
                    let mut tunnel_shutdown = shutdown_rx.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        tokio::select! {
                            _ = handle_client(stream, &auth) => {}
                            _ = tunnel_shutdown.changed() => {}
                        }
                    });
                }
            }
        }
    });

    *slot = Some(BridgeHandle {
        endpoint: endpoint.clone(),
        runtime_id,
        alive,
        shutdown: shutdown_tx,
    });
    Some(endpoint)
}

/// Shuts down the loopback bridge listener and tears down active bridge tasks.
pub fn shutdown_bridge() {
    let mut slot = BRIDGE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(handle) = slot.take() {
        let _ = handle.shutdown.send(true);
        handle.alive.store(false, Ordering::Release);
    }
}

/// Returns whether a loopback bridge instance is currently alive (for tests).
pub fn is_bridge_alive() -> bool {
    let slot = BRIDGE.lock().unwrap_or_else(PoisonError::into_inner);
    slot.as_ref()
        .is_some_and(|h| h.alive.load(Ordering::Acquire) && !*h.shutdown.borrow())
}

async fn handle_client(mut client: TcpStream, expected_auth: &str) {
    let _ = client.set_nodelay(true);
    let head = match timeout(CONNECT_HEADER_TIMEOUT, read_connect_headers(&mut client)).await {
        Ok(Ok(head)) => head,
        _ => return,
    };

    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let authority = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or_default();

    if method != "CONNECT" || (!version.starts_with("HTTP/1.")) {
        let _ = client
            .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n")
            .await;
        return;
    }

    // Constant-time per-session authentication check.
    let mut auth_ok = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("proxy-authorization")
        {
            if constant_time_eq(value.trim().as_bytes(), expected_auth.as_bytes()) {
                auth_ok = true;
            }
            break;
        }
    }
    if !auth_ok {
        let _ = client
            .write_all(
                b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"yapfast\"\r\nConnection: close\r\n\r\n",
            )
            .await;
        return;
    }

    // Reject if manual proxy or Off mode took over after connect started.
    if crate::net::proxy().is_some() || !crate::net::bypass_mode().is_auto() {
        let _ = client
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n")
            .await;
        return;
    }

    let Some((host, port)) = parse_connect_authority(authority) else {
        let _ = client
            .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
            .await;
        return;
    };

    if !policy::is_eligible_destination(&host, port) {
        let _ = client
            .write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n")
            .await;
        return;
    }

    // Establish CONNECT tunnel so reqwest's rustls emits its ClientHello.
    // No HTTP bytes or credentials exist until TLS handshake succeeds.
    if client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .is_err()
    {
        return;
    }
    if client.flush().await.is_err() {
        return;
    }

    let client_hello = match timeout(
        CLIENT_HELLO_TIMEOUT,
        tls_frag::read_initial_tls_record(&mut client),
    )
    .await
    {
        Ok(Ok(record)) => record,
        _ => return,
    };

    let epoch = super::current_epoch();
    let established = match super::establish_https_tunnel(&host, port, &client_hello, epoch).await {
        Ok(established) => established,
        Err(error) => {
            tracing::debug!(host = %host, %error, "Discord HTTPS tunnel establishment failed");
            return;
        }
    };

    let mut upstream = established.stream;
    if client.write_all(&established.first_reply).await.is_err() {
        return;
    }
    if client.flush().await.is_err() {
        return;
    }

    let mut epoch_rx = super::subscribe_epoch();
    tokio::select! {
        _ = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {}
        _ = wait_epoch_change(&mut epoch_rx, epoch) => {}
    }
}

async fn wait_epoch_change(rx: &mut watch::Receiver<u64>, started_epoch: u64) {
    loop {
        if *rx.borrow() != started_epoch {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn read_connect_headers(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut buf = Vec::with_capacity(256);
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() >= MAX_CONNECT_HEADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "CONNECT request headers too large",
            ));
        }
        let byte = stream.read_u8().await?;
        buf.push(byte);
    }
    String::from_utf8(buf).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "CONNECT headers are not UTF-8",
        )
    })
}

fn parse_connect_authority(authority: &str) -> Option<(String, u16)> {
    // Reject IPv6 bracketed literals and raw IPv4 addresses via normalize_dns_host.
    if authority.starts_with('[') {
        return None;
    }
    let (raw_host, raw_port) = authority.rsplit_once(':')?;
    let port: u16 = raw_port.parse().ok()?;
    if port == 0 {
        return None;
    }
    let host = policy::normalize_dns_host(raw_host)?;
    Some((host, port))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
