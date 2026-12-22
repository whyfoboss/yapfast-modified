//! Opening WebSockets to Discord: linking, the gateway and voice. They trust
//! the certificates the system trusts, as HTTPS requests do, so a CA added
//! for a reverse proxy works for both, and go through any proxy set in
//! Settings -> Advanced -> Network ([`crate::net`]).
//!
//! When no manual proxy is configured and built-in connectivity recovery is set
//! to `AutoTurkey`, eligible `wss://` Discord endpoints use the in-process
//! connectivity engine (system DNS -> DoH fallback + RFC 8446 ClientHello
//! fragmentation) while preserving full TLS verification and hostname SNI.

use std::sync::{Arc, OnceLock};

use rustls::ClientConfig;
use rustls_platform_verifier::ConfigVerifierExt;
use tokio::net::TcpStream;
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, client_async, client_async_tls_with_config,
    tungstenite::{self, client::IntoClientRequest, error::TlsError, handshake::client::Response},
};

use crate::connectivity::{self, FailureStage, policy};

pub(crate) type Socket = WebSocketStream<MaybeTlsStream<crate::net::Transport>>;

/// Opens a WebSocket to `request`, honoring manual proxy precedence first, then
/// built-in automatic connectivity for eligible Discord `wss://` endpoints.
pub(crate) async fn connect(
    request: impl IntoClientRequest + Unpin,
) -> tungstenite::Result<(Socket, Response)> {
    let fixture = policy::active_fixture();
    let tls = match fixture.as_ref().and_then(|f| f.tls_config.clone()) {
        Some(custom) => custom,
        None => config().map_err(TlsError::Rustls)?,
    };
    let request = request.into_client_request()?;
    let uri = request.uri();
    let scheme = uri.scheme_str().unwrap_or("wss");
    let host = uri
        .host()
        .unwrap_or_default()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = uri
        .port_u16()
        .unwrap_or(if scheme == "ws" { 80 } else { 443 });

    // 1. Explicit manual proxy always takes precedence (including socks5h remote DNS).
    if let Some(proxy) = crate::net::proxy() {
        let connector = Connector::Rustls(tls.clone());
        let stream = match proxy.tunnel(&host, port, &tls).await {
            Ok(stream) => stream,
            Err(error) => {
                connectivity::note_manual_proxy_result(&host, false);
                return Err(tungstenite::Error::Io(std::io::Error::other(format!(
                    "{error:#}"
                ))));
            }
        };
        let result = client_async_tls_with_config(request, stream, None, Some(connector)).await;
        connectivity::note_manual_proxy_result(&host, result.is_ok());
        return result;
    }

    // 2. Built-in automatic connectivity for eligible Discord wss:// endpoints.
    if connectivity::bypass_mode().is_auto() && policy::is_eligible_ws_endpoint(scheme, &host, port)
    {
        let (tls_stream, _strategy) = connectivity::connect_websocket_tls(&host, port, &tls)
            .await
            .map_err(|error| tungstenite::Error::Io(std::io::Error::other(format!("{error:#}"))))?;
        let transport = MaybeTlsStream::Plain(crate::net::Transport::AutoTls(Box::new(tls_stream)));
        return client_async(request, transport).await;
    }

    // 3. Direct path (Off mode, or non-eligible/localhost endpoints).
    let connector = Connector::Rustls(tls.clone());
    let tcp = if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        TcpStream::connect((ip, port))
            .await
            .map_err(tungstenite::Error::Io)?
    } else if let Some(fixture) = fixture.as_ref() {
        let addrs = (fixture.system_dns)(&host, port).ok_or_else(|| {
            connectivity::note_direct_result(&host, false, FailureStage::Dns);
            tungstenite::Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("fixture DNS failed for {host}"),
            ))
        })?;
        let Some(first) = addrs.into_iter().next() else {
            connectivity::note_direct_result(&host, false, FailureStage::Dns);
            return Err(tungstenite::Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("fixture DNS returned no addresses for {host}"),
            )));
        };
        tokio::time::timeout(
            fixture.budget.tcp_connect_timeout,
            TcpStream::connect(first),
        )
        .await
        .map_err(|_| {
            connectivity::note_direct_result(&host, false, FailureStage::Tcp);
            tungstenite::Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "TCP connect timed out",
            ))
        })?
        .map_err(|err| {
            connectivity::note_direct_result(&host, false, FailureStage::Tcp);
            tungstenite::Error::Io(err)
        })?
    } else {
        TcpStream::connect((host.as_str(), port))
            .await
            .map_err(|err| {
                connectivity::note_direct_result(&host, false, FailureStage::Tcp);
                tungstenite::Error::Io(err)
            })?
    };

    let connect_fut = client_async_tls_with_config(
        request,
        crate::net::Transport::Plain(tcp),
        None,
        Some(connector),
    );
    let result = if let Some(fixture) = fixture.as_ref() {
        tokio::time::timeout(fixture.budget.tls_probe_timeout, connect_fut)
            .await
            .map_err(|_| {
                tungstenite::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "TLS handshake timed out",
                ))
            })?
    } else {
        connect_fut.await
    };
    match &result {
        Ok(_) => connectivity::note_direct_result(&host, true, FailureStage::TlsHandshake),
        Err(err) => {
            let failure = if err.to_string().to_ascii_lowercase().contains("certificate") {
                FailureStage::Certificate
            } else {
                FailureStage::TlsHandshake
            };
            connectivity::note_direct_result(&host, false, failure);
        }
    }
    result
}

/// The one TLS setup every socket shares: on Linux, making it reads and parses
/// the system's certificates. Without one, every reconnect would.
pub(crate) fn config() -> Result<Arc<ClientConfig>, rustls::Error> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(config.clone());
    }
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let config = Arc::new(ClientConfig::with_platform_verifier()?);
    Ok(CONFIG.get_or_init(|| config).clone())
}
