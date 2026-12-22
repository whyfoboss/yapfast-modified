//! Deterministic loopback integration tests for built-in Discord connectivity:
//! - Direct healthy path & Off mode behavior
//! - Poisoned DNS (unusable IP, HTTP block-page IP, wrong-cert TLS block-page IP)
//! - TLS ClientHello DPI reset & stall with real RFC 8446 record-fragmentation proof
//! - Combined DNS + TLS DPI across HTTPS (HTTP/2), WSS (upgrade + events), and CDN bytes
//! - Negative controls: bad certs, lookalikes, unsafe redirects, bridge auth/policy,
//!   DoH outage, manual proxy precedence/failure, 401/403/429 non-fallback, no POST replay
//! - Voice/Go Live UDP automatic Drover priming on a fresh socket + permanent silence
//! - Network switching (restricted -> healthy -> restricted), coalesced parallel downloads,
//!   logout/shutdown cleanup, and isolation of unrelated HTTP clients.

use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use rsa::{
    Pkcs1v15Sign, RsaPrivateKey,
    pkcs8::{EncodePrivateKey, EncodePublicKey},
    rand_core::OsRng,
};
use rustls::{
    ClientConfig, RootCertStore, ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::Mutex as AsyncMutex,
};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

use super::{
    BypassKind, BypassMode, FailureStage, FallbackBudget, FixtureGuard, Stage, StageStatus,
    Strategy, TestFixture, TransportKind, bridge, dns,
};
use crate::{api::Api, net, websocket};

/// Serializes tests that install process-global network fixtures/settings.
static TEST_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

fn fast_budget() -> FallbackBudget {
    FallbackBudget {
        system_dns_timeout: Duration::from_millis(250),
        tcp_connect_timeout: Duration::from_millis(450),
        tls_probe_timeout: Duration::from_millis(500),
        doh_timeout: Duration::from_millis(600),
        total_budget: Duration::from_millis(4000),
        fragment_delay: Duration::from_millis(2),
        udp_direct_wait: Duration::from_millis(120),
        udp_direct_asks: 2,
        udp_primed_wait: Duration::from_millis(150),
        udp_primed_asks: 3,
    }
}

struct NetReset;
impl Drop for NetReset {
    fn drop(&mut self) {
        net::set_proxy(None);
        net::set_prime(None);
        net::set_bypass_mode(BypassMode::AutoTurkey);
        net::reset_connectivity_session();
        net::shutdown_connectivity();
    }
}

// ---------------------------------------------------------------------------
// Minimal deterministic X.509 v3 DER certificate generator (zero extra deps)
// ---------------------------------------------------------------------------

fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 5);
    out.push(tag);
    if body.len() < 128 {
        out.push(body.len() as u8);
    } else if body.len() < 256 {
        out.push(0x81);
        out.push(body.len() as u8);
    } else {
        out.push(0x82);
        out.push((body.len() >> 8) as u8);
        out.push((body.len() & 0xff) as u8);
    }
    out.extend_from_slice(body);
    out
}

fn der_seq(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for p in parts {
        body.extend_from_slice(p);
    }
    der_tlv(0x30, &body)
}

fn der_set(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for p in parts {
        body.extend_from_slice(p);
    }
    der_tlv(0x31, &body)
}

fn der_int(bytes: &[u8]) -> Vec<u8> {
    let mut trimmed = bytes;
    while trimmed.len() > 1 && trimmed[0] == 0 {
        trimmed = &trimmed[1..];
    }
    let mut body = Vec::with_capacity(trimmed.len() + 1);
    if trimmed[0] & 0x80 != 0 {
        body.push(0);
    }
    body.extend_from_slice(trimmed);
    der_tlv(0x02, &body)
}

fn der_bit_string(bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(bytes.len() + 1);
    body.push(0);
    body.extend_from_slice(bytes);
    der_tlv(0x03, &body)
}

fn der_oid(oid_bytes: &[u8]) -> Vec<u8> {
    der_tlv(0x06, oid_bytes)
}

fn der_cn(cn: &str) -> Vec<u8> {
    // 2.5.4.3 = commonName
    let attr = der_seq(&[der_oid(&[0x55, 0x04, 0x03]), der_tlv(0x0c, cn.as_bytes())]);
    der_seq(&[der_set(&[attr])])
}

fn sha256_rsa_alg_id() -> Vec<u8> {
    // 1.2.840.113549.1.1.11 sha256WithRSAEncryption + NULL
    der_seq(&[
        der_oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b]),
        der_tlv(0x05, &[]),
    ])
}

struct TestPki {
    ca_key: RsaPrivateKey,
    ca_cert_der: Vec<u8>,
}

impl TestPki {
    fn new() -> Self {
        Self::with_cn("Yapfast Local Test CA")
    }

    fn with_cn(cn: &str) -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let ca_key = RsaPrivateKey::new(&mut OsRng, 2048).unwrap();
        let ca_spki = ca_key.to_public_key().to_public_key_der().unwrap();
        let ca_cert_der = build_x509_cert(&ca_key, cn, cn, ca_spki.as_bytes(), true, &[], 1);
        Self {
            ca_key,
            ca_cert_der,
        }
    }

    fn ws_client_tls(&self) -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(self.ca_cert_der.clone()))
            .unwrap();
        let cfg = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(cfg)
    }

    fn issue_server(&self, dns_names: &[&str], alpn: &[&[u8]]) -> Arc<ServerConfig> {
        self.issue_server_with_issuer("Yapfast Local Test CA", dns_names, alpn)
    }

    fn issue_server_with_issuer(
        &self,
        issuer_cn: &str,
        dns_names: &[&str],
        alpn: &[&[u8]],
    ) -> Arc<ServerConfig> {
        let leaf_key = RsaPrivateKey::new(&mut OsRng, 2048).unwrap();
        let leaf_spki = leaf_key.to_public_key().to_public_key_der().unwrap();
        let serial: u32 = rand::random::<u32>() | 2;
        let leaf_der = build_x509_cert(
            &self.ca_key,
            issuer_cn,
            dns_names[0],
            leaf_spki.as_bytes(),
            false,
            dns_names,
            serial,
        );
        let pkcs8 = leaf_key.to_pkcs8_der().unwrap();
        let mut srv = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![
                    CertificateDer::from(leaf_der),
                    CertificateDer::from(self.ca_cert_der.clone()),
                ],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8.as_bytes().to_vec())),
            )
            .unwrap();
        srv.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        Arc::new(srv)
    }
}

fn build_x509_cert(
    issuer_key: &RsaPrivateKey,
    issuer_cn: &str,
    subject_cn: &str,
    subject_spki_der: &[u8],
    is_ca: bool,
    dns_sans: &[&str],
    serial: u32,
) -> Vec<u8> {
    let version = der_tlv(0xa0, &der_int(&[2])); // v3
    let serial_der = der_int(&serial.to_be_bytes());
    let sig_alg = sha256_rsa_alg_id();
    let issuer = der_cn(issuer_cn);
    // Validity: 2024-01-01 to 2035-01-01 UTCTime
    let validity = der_seq(&[
        der_tlv(0x17, b"240101000000Z"),
        der_tlv(0x17, b"350101000000Z"),
    ]);
    let subject = der_cn(subject_cn);

    let mut exts = Vec::new();
    // BasicConstraints (2.5.29.19)
    let bc_val = if is_ca {
        der_seq(&[der_tlv(0x01, &[0xff])])
    } else {
        der_seq(&[])
    };
    exts.push(der_seq(&[
        der_oid(&[0x55, 0x1d, 0x13]),
        der_tlv(0x01, &[0xff]), // critical = true
        der_tlv(0x04, &bc_val),
    ]));
    // KeyUsage (2.5.29.15)
    let ku_bits = if is_ca {
        // keyCertSign (bit 5) + cRLSign (bit 6) => 0x06 with 1 unused bit
        vec![0x01, 0x06]
    } else {
        // digitalSignature (bit 0) + keyEncipherment (bit 2) => 0xa0 with 5 unused bits
        vec![0x05, 0xa0]
    };
    exts.push(der_seq(&[
        der_oid(&[0x55, 0x1d, 0x0f]),
        der_tlv(0x01, &[0xff]),
        der_tlv(0x04, &der_tlv(0x03, &ku_bits)),
    ]));
    if !dns_sans.is_empty() {
        // SubjectAltName (2.5.29.17)
        let mut names = Vec::new();
        for name in dns_sans {
            names.push(der_tlv(0x82, name.as_bytes())); // dNSName [2]
        }
        let san_val = der_seq(&names);
        exts.push(der_seq(&[
            der_oid(&[0x55, 0x1d, 0x11]),
            der_tlv(0x04, &san_val),
        ]));
    }
    let ext_seq = der_tlv(0xa3, &der_seq(&exts));

    let tbs = der_seq(&[
        version,
        serial_der,
        sig_alg.clone(),
        issuer,
        validity,
        subject,
        subject_spki_der.to_vec(),
        ext_seq,
    ]);

    // RFC 8017 §9.2 DigestInfo prefix for SHA-256
    const SHA256_PREFIX: &[u8] = &[
        0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01,
        0x05, 0x00, 0x04, 0x20,
    ];
    let digest = Sha256::digest(&tbs);
    let mut digest_info = Vec::with_capacity(SHA256_PREFIX.len() + digest.len());
    digest_info.extend_from_slice(SHA256_PREFIX);
    digest_info.extend_from_slice(&digest);
    let sig_bytes = issuer_key
        .sign(Pkcs1v15Sign::new_unprefixed(), &digest_info)
        .unwrap();
    der_seq(&[tbs, sig_alg, der_bit_string(&sig_bytes)])
}

// ---------------------------------------------------------------------------
// Local RFC 8484 DoH Server Fixture
// ---------------------------------------------------------------------------

struct LocalDohStats {
    queries: AtomicUsize,
    saw_forbidden_header: AtomicBool,
}

async fn spawn_local_doh(
    pki: &TestPki,
    answer_ip: IpAddr,
    outage: Arc<AtomicBool>,
) -> (SocketAddr, Arc<LocalDohStats>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = TlsAcceptor::from(pki.issue_server(&["cloudflare-dns.com"], &[b"http/1.1"]));
    let stats = Arc::new(LocalDohStats {
        queries: AtomicUsize::new(0),
        saw_forbidden_header: AtomicBool::new(false),
    });
    let stats_bg = stats.clone();

    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            if outage.load(Ordering::Relaxed) {
                drop(tcp);
                continue;
            }
            let acceptor = acceptor.clone();
            let stats = stats_bg.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut raw = Vec::new();
                let mut buf = [0u8; 2048];
                let header_end = loop {
                    let Ok(n) = tls.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head = String::from_utf8_lossy(&raw[..header_end]).to_ascii_lowercase();
                if head.contains("authorization:") || head.contains("cookie:") {
                    stats.saw_forbidden_header.store(true, Ordering::Relaxed);
                }
                let content_len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                let mut body = raw.split_off(header_end);
                while body.len() < content_len {
                    let Ok(n) = tls.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&buf[..n]);
                }
                body.truncate(content_len);
                stats.queries.fetch_add(1, Ordering::Relaxed);
                let reply_dns = dns::build_test_dns_response(&body, &[answer_ip], 60);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/dns-message\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply_dns.len()
                );
                let _ = tls.write_all(resp.as_bytes()).await;
                let _ = tls.write_all(&reply_dns).await;
                let _ = tls.flush().await;
            });
        }
    });
    (addr, stats)
}

// ---------------------------------------------------------------------------
// DPI-aware TLS HTTPS (HTTP/1.1 + HTTP/2) & WebSocket Peer Fixture
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DpiMode {
    AllowAll,
    ResetUnfragmentedSni,
    StallUnfragmentedSni,
    StallUntilEarlySplit,
}

#[derive(Default)]
struct PeerObservations {
    tcp_accepts: AtomicUsize,
    dpi_blocked_attempts: AtomicUsize,
    fragmented_hellos_seen: AtomicUsize,
    unfragmented_hellos_seen: AtomicUsize,
    h2_connections: AtomicUsize,
    post_count: AtomicUsize,
    last_record_count: AtomicUsize,
}

/// Inspects initial TLS bytes arriving from the client, enforces `dpi_mode`,
/// and replays the exact wire bytes into a local loopback pipe feeding a real
/// `tokio_rustls::TlsAcceptor`.
async fn inspect_client_hello_and_bridge_to_tls(
    mut client: TcpStream,
    dpi_mode: DpiMode,
    obs: &PeerObservations,
    acceptor: TlsAcceptor,
) -> Option<tokio_rustls::server::TlsStream<TcpStream>> {
    obs.tcp_accepts.fetch_add(1, Ordering::Relaxed);

    // Read initial TLS ClientHello record(s) until a complete ClientHello handshake
    // message has arrived across 1 or more RFC 8446 TLSPlaintext records.
    let mut raw_wire = Vec::with_capacity(2048);
    let mut reassembled = Vec::with_capacity(2048);
    let mut record_count = 0usize;
    let mut any_record_has_discord = false;
    let mut expected_hs_total: Option<usize> = None;

    loop {
        let mut hdr = [0u8; 5];
        if client.read_exact(&mut hdr).await.is_err() {
            return None;
        }
        if hdr[0] != 0x16 || hdr[1] != 0x03 {
            return None;
        }
        let len = usize::from(u16::from_be_bytes([hdr[3], hdr[4]]));
        if len == 0 || len > 16_384 {
            return None;
        }
        let mut frag = vec![0u8; len];
        if client.read_exact(&mut frag).await.is_err() {
            return None;
        }
        record_count += 1;
        let lower: Vec<u8> = frag.iter().map(u8::to_ascii_lowercase).collect();
        if lower.windows(7).any(|w| w == b"discord") {
            any_record_has_discord = true;
        }
        raw_wire.extend_from_slice(&hdr);
        raw_wire.extend_from_slice(&frag);
        reassembled.extend_from_slice(&frag);

        if expected_hs_total.is_none() && reassembled.len() >= 4 {
            let hs_len = ((usize::from(reassembled[1])) << 16)
                | ((usize::from(reassembled[2])) << 8)
                | usize::from(reassembled[3]);
            expected_hs_total = Some(4 + hs_len);
        }
        if let Some(total) = expected_hs_total
            && reassembled.len() >= total
        {
            break;
        }
    }

    obs.last_record_count.store(record_count, Ordering::Relaxed);
    if record_count >= 2 && !any_record_has_discord {
        obs.fragmented_hellos_seen.fetch_add(1, Ordering::Relaxed);
    } else {
        obs.unfragmented_hellos_seen.fetch_add(1, Ordering::Relaxed);
    }

    let early_split = raw_wire[3..5] == [0, 1] && record_count >= 3;
    let blocked = if dpi_mode == DpiMode::StallUntilEarlySplit {
        !early_split || any_record_has_discord
    } else {
        any_record_has_discord && record_count == 1
    };
    if blocked {
        match dpi_mode {
            DpiMode::AllowAll => {}
            DpiMode::ResetUnfragmentedSni => {
                obs.dpi_blocked_attempts.fetch_add(1, Ordering::Relaxed);
                drop(client);
                return None;
            }
            DpiMode::StallUnfragmentedSni | DpiMode::StallUntilEarlySplit => {
                obs.dpi_blocked_attempts.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_secs(10)).await;
                return None;
            }
        }
    }

    // Feed the exact observed wire bytes + remainder of `client` into a real `TlsAcceptor`.
    let relay_listener = TcpListener::bind(("127.0.0.1", 0)).await.ok()?;
    let relay_addr = relay_listener.local_addr().ok()?;
    let feed = tokio::spawn(async move {
        if let Ok(mut to_tls) = TcpStream::connect(relay_addr).await {
            let _ = to_tls.set_nodelay(true);
            if to_tls.write_all(&raw_wire).await.is_ok() {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut to_tls).await;
            }
        }
    });
    let (tls_side, _) = relay_listener.accept().await.ok()?;
    match acceptor.accept(tls_side).await {
        Ok(tls) => Some(tls),
        Err(_) => {
            feed.abort();
            None
        }
    }
}

async fn spawn_discord_https_and_ws_peer(
    server_tls: Arc<ServerConfig>,
    dpi_mode: Arc<Mutex<DpiMode>>,
    media_bytes: Arc<Vec<u8>>,
) -> (SocketAddr, Arc<PeerObservations>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = TlsAcceptor::from(server_tls);
    let obs = Arc::new(PeerObservations::default());
    let obs_bg = obs.clone();

    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let mode = *dpi_mode.lock().unwrap();
            let obs = obs_bg.clone();
            let acceptor = acceptor.clone();
            let media = media_bytes.clone();
            tokio::spawn(async move {
                let Some(tls) =
                    inspect_client_hello_and_bridge_to_tls(client, mode, &obs, acceptor).await
                else {
                    return;
                };
                let alpn = tls.get_ref().1.alpn_protocol().map(|p| p.to_vec());
                if alpn.as_deref() == Some(b"h2") {
                    obs.h2_connections.fetch_add(1, Ordering::Relaxed);
                    serve_h2(tls, obs, media).await;
                } else {
                    serve_h1_or_ws(tls, obs, media).await;
                }
            });
        }
    });
    (addr, obs)
}

async fn serve_h2(
    mut tls: tokio_rustls::server::TlsStream<TcpStream>,
    _obs: Arc<PeerObservations>,
    _media: Arc<Vec<u8>>,
) {
    // Minimal RFC 9113 HTTP/2 server for testing ALPN negotiation and stream reuse.
    const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    let mut preface = [0u8; 24];
    if tls.read_exact(&mut preface).await.is_err() || &preface != PREFACE {
        return;
    }
    // Empty server SETTINGS frame.
    if tls
        .write_all(&[0, 0, 0, 0x04, 0x00, 0, 0, 0, 0])
        .await
        .is_err()
    {
        return;
    }
    let _ = tls.flush().await;

    let body = br#"{"id":"42","username":"tr-tester"}"#;
    let mut hdr = [0u8; 9];
    while tls.read_exact(&mut hdr).await.is_ok() {
        let len =
            ((usize::from(hdr[0])) << 16) | ((usize::from(hdr[1])) << 8) | usize::from(hdr[2]);
        let frame_type = hdr[3];
        let flags = hdr[4];
        let stream_id = u32::from_be_bytes([hdr[5] & 0x7f, hdr[6], hdr[7], hdr[8]]);
        if len > 65_536 {
            return;
        }
        let mut payload = vec![0u8; len];
        if len > 0 && tls.read_exact(&mut payload).await.is_err() {
            return;
        }
        match frame_type {
            // SETTINGS -> ACK if not already ACK.
            0x04 if (flags & 0x01) == 0 => {
                if tls
                    .write_all(&[0, 0, 0, 0x04, 0x01, 0, 0, 0, 0])
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = tls.flush().await;
            }
            // PING -> PING ACK.
            0x06 if (flags & 0x01) == 0 && payload.len() == 8 => {
                let mut ack = [0u8; 17];
                ack[2] = 8;
                ack[3] = 0x06;
                ack[4] = 0x01;
                ack[9..17].copy_from_slice(&payload);
                if tls.write_all(&ack).await.is_err() {
                    return;
                }
                let _ = tls.flush().await;
            }
            // HEADERS (GET request) -> HPACK `:status: 200` (static index 8 = 0x88) + DATA(END_STREAM).
            0x01 if stream_id > 0 => {
                let sid = stream_id.to_be_bytes();
                let headers_frame = [0, 0, 1, 0x01, 0x04, sid[0], sid[1], sid[2], sid[3], 0x88];
                let blen = body.len();
                let data_hdr = [
                    ((blen >> 16) & 0xff) as u8,
                    ((blen >> 8) & 0xff) as u8,
                    (blen & 0xff) as u8,
                    0x00,
                    0x01,
                    sid[0],
                    sid[1],
                    sid[2],
                    sid[3],
                ];
                if tls.write_all(&headers_frame).await.is_err()
                    || tls.write_all(&data_hdr).await.is_err()
                    || tls.write_all(body).await.is_err()
                {
                    return;
                }
                let _ = tls.flush().await;
            }
            // GOAWAY
            0x07 => return,
            _ => {}
        }
    }
}

async fn serve_h1_or_ws(
    mut tls: tokio_rustls::server::TlsStream<TcpStream>,
    obs: Arc<PeerObservations>,
    media: Arc<Vec<u8>>,
) {
    loop {
        let mut head = Vec::with_capacity(512);
        let mut byte = [0u8; 1];
        let mut closed = false;
        while !head.ends_with(b"\r\n\r\n") {
            match tls.read(&mut byte).await {
                Ok(0) | Err(_) => {
                    closed = true;
                    break;
                }
                Ok(_) => head.push(byte[0]),
            }
            if head.len() > 16 * 1024 {
                return;
            }
        }
        if closed || head.is_empty() {
            return;
        }
        let head_str = String::from_utf8_lossy(&head);
        let req_line = head_str.lines().next().unwrap_or_default().to_owned();
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let path = parts.next().unwrap_or_default().to_owned();

        // Check WebSocket upgrade
        if head_str.to_ascii_lowercase().contains("upgrade: websocket") {
            let ws_key = head_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_owned())
                })
                .unwrap_or_default();
            let accept =
                tokio_tungstenite::tungstenite::handshake::derive_accept_key(ws_key.as_bytes());
            let upgrade = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            if tls.write_all(upgrade.as_bytes()).await.is_err() {
                return;
            }
            let _ = tls.flush().await;
            let mut ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
                tls,
                tokio_tungstenite::tungstenite::protocol::Role::Server,
                None,
            )
            .await;
            let _ = ws
                .send(Message::text(
                    r#"{"op":10,"d":{"heartbeat_interval":41250}}"#,
                ))
                .await;
            if let Some(Ok(Message::Text(txt))) = ws.next().await {
                let _ = ws
                    .send(Message::text(format!(
                        r#"{{"op":0,"t":"READY","d":{{"echo":{txt}}}}}"#
                    )))
                    .await;
            }
            let _ = ws.close(None).await;
            return;
        }

        // Read optional Content-Length body
        let content_len = head_str
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        if content_len > 0 {
            let mut body = vec![0u8; content_len];
            if tls.read_exact(&mut body).await.is_err() {
                return;
            }
        }

        if method == "POST" {
            obs.post_count.fetch_add(1, Ordering::Relaxed);
        }

        let (status, extra_headers, body_bytes): (&str, &str, Vec<u8>) = match path.as_str() {
            "/api/v9/users/@me" => (
                "200 OK",
                "Content-Type: application/json\r\n",
                br#"{"id":"42","username":"tr-tester"}"#.to_vec(),
            ),
            "/api/v9/status/401" => (
                "401 Unauthorized",
                "Content-Type: application/json\r\n",
                br#"{"code":0,"message":"401: Unauthorized"}"#.to_vec(),
            ),
            "/api/v9/status/403" => (
                "403 Forbidden",
                "Content-Type: application/json\r\n",
                br#"{"code":50013,"message":"Missing Permissions"}"#.to_vec(),
            ),
            "/api/v9/status/429" => (
                "429 Too Many Requests",
                "Content-Type: application/json\r\nRetry-After: 0.05\r\n",
                br#"{"retry_after":0.05,"global":false}"#.to_vec(),
            ),
            "/api/v9/redirect-evil" => (
                "302 Found",
                "Location: https://evil.example/steal\r\n",
                Vec::new(),
            ),
            "/api/v9/post-drop-after-recv" => {
                // Simulate interrupted connection AFTER the server already accepted the POST write.
                return;
            }
            p if p.starts_with("/attachments/") => (
                "200 OK",
                "Content-Type: application/octet-stream\r\n",
                (*media).clone(),
            ),
            _ => ("200 OK", "Content-Type: text/plain\r\n", b"ok".to_vec()),
        };

        let resp = format!(
            "HTTP/1.1 {status}\r\n{extra_headers}Content-Length: {}\r\nConnection: keep-alive\r\n\r\n",
            body_bytes.len()
        );
        if tls.write_all(resp.as_bytes()).await.is_err() {
            return;
        }
        if !body_bytes.is_empty() && tls.write_all(&body_bytes).await.is_err() {
            return;
        }
        if tls.flush().await.is_err() {
            return;
        }
    }
}

/// Simulates a poisoned ISP block-page server serving plaintext HTTP 302 on `bind_addr`.
async fn spawn_http_blockpage_server_on(bind_addr: SocketAddr) -> SocketAddr {
    let listener = TcpListener::bind(bind_addr).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(b"HTTP/1.1 302 Found\r\nLocation: http://block.isp.invalid/\r\nConnection: close\r\n\r\n")
                    .await;
            });
        }
    });
    addr
}

/// Simulates a server with an untrusted / mismatched TLS certificate on `bind_addr`.
async fn spawn_bad_cert_tls_server_on(bind_addr: SocketAddr) -> SocketAddr {
    let other_pki = TestPki::with_cn("Untrusted ISP Blockpage CA");
    let server_tls = other_pki.issue_server_with_issuer(
        "Untrusted ISP Blockpage CA",
        &["blockpage.isp.invalid"],
        &[b"http/1.1"],
    );
    let listener = TcpListener::bind(bind_addr).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let acceptor = TlsAcceptor::from(server_tls);
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(mut tls) = acceptor.accept(s).await {
                    let mut buf = [0u8; 256];
                    let _ = tls.read(&mut buf).await;
                    let _ = tls
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nwrong")
                        .await;
                }
            });
        }
    });
    addr
}

async fn assert_wss_exchange(url: &str) {
    let req = url.into_client_request().unwrap();
    let (mut ws, resp) = websocket::connect(req)
        .await
        .expect("WSS connect must succeed");
    assert_eq!(resp.status().as_u16(), 101);
    let hello = ws.next().await.unwrap().unwrap().into_text().unwrap();
    assert!(hello.contains("\"op\":10"), "{hello}");
    ws.send(Message::text(r#"{"op":2}"#)).await.unwrap();
    let ready = ws.next().await.unwrap().unwrap().into_text().unwrap();
    assert!(ready.contains("\"t\":\"READY\""), "{ready}");
    let _ = ws.close(None).await;
}

// ---------------------------------------------------------------------------
// 1. Healthy Direct Path & Off Mode
// ---------------------------------------------------------------------------

#[tokio::test]
async fn direct_healthy_route_has_zero_fallback_traffic_and_no_bypass_claim() {
    let _lock = TEST_LOCK.lock().await;
    let _reset = NetReset;
    let pki = TestPki::new();
    let dpi = Arc::new(Mutex::new(DpiMode::AllowAll));
    let media = Arc::new(b"uncached-media-payload-direct-0123456789".to_vec());
    let server_tls = pki.issue_server(
        &["discord.com", "cdn.discordapp.com", "gateway.discord.gg"],
        &[b"http/1.1"],
    );
    let (peer_addr, peer_obs) =
        spawn_discord_https_and_ws_peer(server_tls, dpi, media.clone()).await;
    let doh_outage = Arc::new(AtomicBool::new(false));
    let (doh_addr, doh_stats) = spawn_local_doh(&pki, peer_addr.ip(), doh_outage).await;

    let fixture = TestFixture {
        allowed_destinations: vec![
            ("discord.com".into(), peer_addr.port()),
            ("cdn.discordapp.com".into(), peer_addr.port()),
            ("gateway.discord.gg".into(), peer_addr.port()),
        ],
        system_dns: Arc::new(move |_, _| Some(vec![peer_addr])),
        doh_endpoints: vec![(doh_addr, "cloudflare-dns.com".into(), "/dns-query".into())],
        tls_config: Some(pki.ws_client_tls()),
        budget: fast_budget(),
        port_override: Some(peer_addr.port()),
        allow_loopback_ips: true,
        unusable_ips: vec![],
    };
    let _guard = FixtureGuard::install(fixture);
    net::set_bypass_mode(BypassMode::AutoTurkey);
    net::reset_connectivity_session();

    let api = Api::new("token".into()).unwrap();
    let resp = api
        .http()
        .get(format!(
            "https://discord.com:{}/api/v9/users/@me",
            peer_addr.port()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("tr-tester"), "{body}");

    let cdn = api
        .http()
        .get(format!(
            "https://cdn.discordapp.com:{}/attachments/1/2/a.bin",
            peer_addr.port()
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(cdn.as_ref(), media.as_slice());

    assert_wss_exchange(&format!(
        "wss://gateway.discord.gg:{}/?v=10",
        peer_addr.port()
    ))
    .await;

    // Zero fallback traffic on healthy direct path.
    assert_eq!(doh_stats.queries.load(Ordering::Relaxed), 0);
    assert_eq!(peer_obs.fragmented_hellos_seen.load(Ordering::Relaxed), 0);
    assert!(peer_obs.unfragmented_hellos_seen.load(Ordering::Relaxed) >= 3);

    // Diagnostics MUST show Direct, NEVER claim bypass was used.
    let snap = net::connectivity_snapshot();
    assert_eq!(snap.dns, StageStatus::Direct);
    assert_eq!(snap.api, StageStatus::Direct);
    assert_eq!(snap.cdn, StageStatus::Direct);
    assert_eq!(snap.gateway, StageStatus::Direct);
    assert_eq!(snap.first_failure, None);
}

// ---------------------------------------------------------------------------
// 2. DNS Poisoning (Wrong DNS with Successful Lookup) — Off vs Auto
// ---------------------------------------------------------------------------

#[tokio::test]
async fn poisoned_dns_successful_lookup_fails_when_off_and_recovers_via_doh_when_auto() {
    let _lock = TEST_LOCK.lock().await;
    let _reset = NetReset;
    let pki = TestPki::new();
    let dpi = Arc::new(Mutex::new(DpiMode::AllowAll));
    let media = Arc::new(b"uncached-cdn-bytes-after-doh-recovery".to_vec());
    let server_tls = pki.issue_server(
        &["discord.com", "cdn.discordapp.com", "gateway.discord.gg"],
        &[b"http/1.1"],
    );
    let (real_addr, _peer_obs) =
        spawn_discord_https_and_ws_peer(server_tls, dpi, media.clone()).await;
    let blockpage_addr =
        spawn_http_blockpage_server_on(SocketAddr::from(([127, 0, 0, 2], real_addr.port()))).await;
    let doh_outage = Arc::new(AtomicBool::new(false));
    let (doh_addr, doh_stats) = spawn_local_doh(&pki, real_addr.ip(), doh_outage).await;

    // System DNS "succeeds" with the wrong IP/port (the ISP block-page server!).
    let fixture = TestFixture {
        allowed_destinations: vec![
            ("discord.com".into(), real_addr.port()),
            ("cdn.discordapp.com".into(), real_addr.port()),
            ("gateway.discord.gg".into(), real_addr.port()),
        ],
        system_dns: Arc::new(move |_, _| Some(vec![blockpage_addr])),
        doh_endpoints: vec![(doh_addr, "cloudflare-dns.com".into(), "/dns-query".into())],
        tls_config: Some(pki.ws_client_tls()),
        budget: fast_budget(),
        port_override: Some(real_addr.port()),
        allow_loopback_ips: true,
        unusable_ips: vec![],
    };
    let _guard = FixtureGuard::install(fixture);

    // Off reproduces the controlled failure.
    net::set_bypass_mode(BypassMode::Off);
    net::reset_connectivity_session();
    let api_off = Api::new("token".into()).unwrap();
    assert!(
        api_off
            .http()
            .get(format!(
                "https://discord.com:{}/api/v9/users/@me",
                real_addr.port()
            ))
            .send()
            .await
            .is_err(),
        "Off mode must fail against poisoned DNS block-page server"
    );
    let req = format!("wss://gateway.discord.gg:{}/?v=10", real_addr.port())
        .into_client_request()
        .unwrap();
    assert!(websocket::connect(req).await.is_err());
    assert_eq!(doh_stats.queries.load(Ordering::Relaxed), 0);

    // Auto recovers via validated DoH for HTTPS API, WSS Gateway, and CDN media.
    net::set_bypass_mode(BypassMode::AutoTurkey);
    net::reset_connectivity_session();
    let api_auto = Api::new("token".into()).unwrap();
    let body = api_auto
        .http()
        .get(format!(
            "https://discord.com:{}/api/v9/users/@me",
            real_addr.port()
        ))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("tr-tester"));

    let cdn_bytes = api_auto
        .http()
        .get(format!(
            "https://cdn.discordapp.com:{}/attachments/9/9/img.png",
            real_addr.port()
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(cdn_bytes.as_ref(), media.as_slice());

    assert_wss_exchange(&format!(
        "wss://gateway.discord.gg:{}/?v=10",
        real_addr.port()
    ))
    .await;

    assert!(doh_stats.queries.load(Ordering::Relaxed) >= 3);
    assert!(
        !doh_stats.saw_forbidden_header.load(Ordering::Relaxed),
        "DoH requests must never send cookies or Authorization headers"
    );
    let snap = net::connectivity_snapshot();
    assert_eq!(snap.dns, StageStatus::BypassUsed(BypassKind::Doh));
    assert_eq!(snap.api, StageStatus::BypassUsed(BypassKind::Doh));
    assert_eq!(snap.gateway, StageStatus::BypassUsed(BypassKind::Doh));
    assert_eq!(snap.cdn, StageStatus::BypassUsed(BypassKind::Doh));
}

// ---------------------------------------------------------------------------
// 3. TLS Handshake DPI Reset & Stall with Correct DNS — Off vs Auto
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tls_dpi_reset_and_stall_fail_when_off_and_recover_via_record_fragmentation() {
    let _lock = TEST_LOCK.lock().await;
    let _reset = NetReset;
    let pki = TestPki::new();
    let media = Arc::new(b"uncached-cdn-bytes-after-tls-frag".to_vec());

    for dpi_kind in [DpiMode::ResetUnfragmentedSni, DpiMode::StallUnfragmentedSni] {
        let dpi = Arc::new(Mutex::new(dpi_kind));
        let server_tls = pki.issue_server(
            &["discord.com", "cdn.discordapp.com", "gateway.discord.gg"],
            &[b"http/1.1"],
        );
        let (peer_addr, peer_obs) =
            spawn_discord_https_and_ws_peer(server_tls, dpi, media.clone()).await;
        let doh_outage = Arc::new(AtomicBool::new(false));
        let (doh_addr, doh_stats) = spawn_local_doh(&pki, peer_addr.ip(), doh_outage).await;

        let fixture = TestFixture {
            allowed_destinations: vec![
                ("discord.com".into(), peer_addr.port()),
                ("cdn.discordapp.com".into(), peer_addr.port()),
                ("gateway.discord.gg".into(), peer_addr.port()),
            ],
            system_dns: Arc::new(move |_, _| Some(vec![peer_addr])),
            doh_endpoints: vec![(doh_addr, "cloudflare-dns.com".into(), "/dns-query".into())],
            tls_config: Some(pki.ws_client_tls()),
            budget: fast_budget(),
            port_override: Some(peer_addr.port()),
            allow_loopback_ips: true,
            unusable_ips: vec![],
        };
        let _guard = FixtureGuard::install(fixture);

        // Off fails against DPI RST / stall.
        net::set_bypass_mode(BypassMode::Off);
        net::reset_connectivity_session();
        let api_off = Api::new("token".into()).unwrap();
        assert!(
            api_off
                .http()
                .get(format!(
                    "https://discord.com:{}/api/v9/users/@me",
                    peer_addr.port()
                ))
                .send()
                .await
                .is_err(),
            "Off must fail for {dpi_kind:?}"
        );

        // Auto recovers via RFC 8446 record fragmentation with ZERO DoH queries.
        net::set_bypass_mode(BypassMode::AutoTurkey);
        net::reset_connectivity_session();
        let api_auto = Api::new("token".into()).unwrap();
        let resp = api_auto
            .http()
            .get(format!(
                "https://discord.com:{}/api/v9/users/@me",
                peer_addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let cdn = api_auto
            .http()
            .get(format!(
                "https://cdn.discordapp.com:{}/attachments/1/2/file.bin",
                peer_addr.port()
            ))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(cdn.as_ref(), media.as_slice());
        assert_wss_exchange(&format!(
            "wss://gateway.discord.gg:{}/?v=10",
            peer_addr.port()
        ))
        .await;

        // Prove peer actually received >=2 RFC 8446 TLSPlaintext records without contiguous SNI.
        assert!(
            peer_obs.fragmented_hellos_seen.load(Ordering::Relaxed) >= 3,
            "expected fragmented ClientHello observed by peer for {dpi_kind:?}"
        );
        assert!(peer_obs.last_record_count.load(Ordering::Relaxed) >= 2);
        assert_eq!(
            doh_stats.queries.load(Ordering::Relaxed),
            0,
            "DNS was healthy, so DoH must not have been queried for {dpi_kind:?}"
        );
        let snap = net::connectivity_snapshot();
        assert_eq!(snap.api, StageStatus::BypassUsed(BypassKind::TlsFragment));
        assert_eq!(
            snap.gateway,
            StageStatus::BypassUsed(BypassKind::TlsFragment)
        );
        assert_eq!(snap.cdn, StageStatus::BypassUsed(BypassKind::TlsFragment));
    }
}

#[tokio::test]
async fn stalled_primary_resolvers_leave_time_for_a_verified_secondary_doh_query() {
    let _lock = TEST_LOCK.lock().await;
    let _reset = NetReset;
    let pki = TestPki::new();
    let answer = IpAddr::from([127, 0, 0, 42]);
    let (doh, stats) = spawn_local_doh(&pki, answer, Arc::new(AtomicBool::new(false))).await;
    // TCP connects, but neither primary answers the TLS handshake.
    let stalled = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = stalled.local_addr().unwrap();
    let budget = FallbackBudget {
        doh_timeout: Duration::from_millis(1200),
        ..fast_budget()
    };
    let _guard = FixtureGuard::install(TestFixture {
        allowed_destinations: vec![("discord.com".into(), 443)],
        system_dns: Arc::new(|_, _| None),
        doh_endpoints: [addr, addr, doh]
            .into_iter()
            .map(|ip| (ip, "cloudflare-dns.com".into(), "/dns-query".into()))
            .collect(),
        tls_config: Some(pki.ws_client_tls()),
        budget,
        port_override: None,
        allow_loopback_ips: true,
        unusable_ips: vec![],
    });
    net::reset_connectivity_session();
    let (addrs, _) = dns::resolve_doh(
        "discord.com",
        443,
        budget,
        Instant::now() + budget.doh_timeout,
    )
    .await
    .unwrap();
    assert_eq!(addrs, [SocketAddr::new(answer, 443)]);
    assert_eq!(stats.queries.load(Ordering::Relaxed), 1);
    assert!(!stats.saw_forbidden_header.load(Ordering::Relaxed));
}

#[tokio::test]
async fn stalled_direct_and_sni_split_recover_on_api_cdn_and_gateway_and_cache_the_winner() {
    let _lock = TEST_LOCK.lock().await;
    let _reset = NetReset;
    let pki = TestPki::new();
    let media = Arc::new(vec![0x42; 64 * 1024]);
    let hosts = ["discord.com", "cdn.discordapp.com", "gateway.discord.gg"];
    let (peer, obs) = spawn_discord_https_and_ws_peer(
        pki.issue_server(&hosts, &[b"http/1.1"]),
        Arc::new(Mutex::new(DpiMode::StallUntilEarlySplit)),
        media.clone(),
    )
    .await;
    let (doh, stats) = spawn_local_doh(&pki, peer.ip(), Arc::new(AtomicBool::new(false))).await;
    let port = peer.port();
    let _guard = FixtureGuard::install(TestFixture {
        allowed_destinations: hosts.iter().map(|h| (h.to_string(), port)).collect(),
        system_dns: Arc::new(move |host, _| (host != "cdn.discordapp.com").then_some(vec![peer])),
        doh_endpoints: vec![(doh, "cloudflare-dns.com".into(), "/dns-query".into())],
        tls_config: Some(pki.ws_client_tls()),
        budget: FallbackBudget {
            total_budget: Duration::from_millis(1800),
            tls_probe_timeout: Duration::from_millis(950),
            ..fast_budget()
        },
        port_override: Some(port),
        allow_loopback_ips: true,
        unusable_ips: vec![],
    });
    net::set_bypass_mode(BypassMode::AutoTurkey);
    net::reset_connectivity_session();

    for round in 1..=2 {
        let api = Api::new("token".into()).unwrap();
        let user = api
            .http()
            .get(format!("https://discord.com:{port}/api/v9/users/@me"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(user.contains("tr-tester"));
        let bytes = api
            .http()
            .get(format!(
                "https://cdn.discordapp.com:{port}/attachments/1/2/a.bin"
            ))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(bytes.as_ref(), media.as_slice());
        assert_wss_exchange(&format!("wss://gateway.discord.gg:{port}/?v=10")).await;
        assert_eq!(obs.dpi_blocked_attempts.load(Ordering::Relaxed), 6);
        assert_eq!(obs.tcp_accepts.load(Ordering::Relaxed), 6 + round * 3);
    }
    assert_eq!(stats.queries.load(Ordering::Relaxed), 1);
    let snap = net::connectivity_snapshot();
    assert_eq!(snap.api, StageStatus::BypassUsed(BypassKind::TlsFragment));
    assert_eq!(
        snap.gateway,
        StageStatus::BypassUsed(BypassKind::TlsFragment)
    );
    assert_eq!(
        snap.cdn,
        StageStatus::BypassUsed(BypassKind::DohAndTlsFragment)
    );
}

// ---------------------------------------------------------------------------
// 4. Combined DNS Poisoning + TLS DPI — Off vs Auto
// ---------------------------------------------------------------------------

#[tokio::test]
async fn combined_dns_and_tls_dpi_recovers_across_https_wss_and_cdn() {
    let _lock = TEST_LOCK.lock().await;
    let _reset = NetReset;
    let pki = TestPki::new();
    let dpi = Arc::new(Mutex::new(DpiMode::ResetUnfragmentedSni));
    let media = Arc::new(b"combined-dns-plus-tls-frag-media-bytes".to_vec());
    let server_tls = pki.issue_server(
        &["discord.com", "cdn.discordapp.com", "gateway.discord.gg"],
        &[b"http/1.1"],
    );
    let (real_addr, peer_obs) =
        spawn_discord_https_and_ws_peer(server_tls, dpi, media.clone()).await;
    let blockpage_addr =
        spawn_http_blockpage_server_on(SocketAddr::from(([127, 0, 0, 2], real_addr.port()))).await;
    let doh_outage = Arc::new(AtomicBool::new(false));
    let (doh_addr, doh_stats) = spawn_local_doh(&pki, real_addr.ip(), doh_outage).await;

    let fixture = TestFixture {
        allowed_destinations: vec![
            ("discord.com".into(), real_addr.port()),
            ("cdn.discordapp.com".into(), real_addr.port()),
            ("gateway.discord.gg".into(), real_addr.port()),
        ],
        system_dns: Arc::new(move |_, _| Some(vec![blockpage_addr])),
        doh_endpoints: vec![(doh_addr, "cloudflare-dns.com".into(), "/dns-query".into())],
        tls_config: Some(pki.ws_client_tls()),
        budget: fast_budget(),
        port_override: Some(real_addr.port()),
        allow_loopback_ips: true,
        unusable_ips: vec![],
    };
    let _guard = FixtureGuard::install(fixture);

    net::set_bypass_mode(BypassMode::Off);
    net::reset_connectivity_session();
    let api_off = Api::new("token".into()).unwrap();
    assert!(
        api_off
            .http()
            .get(format!(
                "https://discord.com:{}/api/v9/users/@me",
                real_addr.port()
            ))
            .send()
            .await
            .is_err()
    );

    net::set_bypass_mode(BypassMode::AutoTurkey);
    net::reset_connectivity_session();
    let api = Api::new("token".into()).unwrap();
    let api_resp = api
        .http()
        .get(format!(
            "https://discord.com:{}/api/v9/users/@me",
            real_addr.port()
        ))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(api_resp.contains("tr-tester"));

    let cdn_bytes = api
        .http()
        .get(format!(
            "https://cdn.discordapp.com:{}/attachments/1/2/photo.png",
            real_addr.port()
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(cdn_bytes.as_ref(), media.as_slice());

    assert_wss_exchange(&format!(
        "wss://gateway.discord.gg:{}/?v=10",
        real_addr.port()
    ))
    .await;

    assert!(doh_stats.queries.load(Ordering::Relaxed) >= 3);
    assert!(peer_obs.fragmented_hellos_seen.load(Ordering::Relaxed) >= 3);
    assert_eq!(
        super::cached_strategy_for("discord.com", TransportKind::Https),
        Some(Strategy::DohTlsFragment)
    );
    assert_eq!(
        super::cached_strategy_for("gateway.discord.gg", TransportKind::WebSocket),
        Some(Strategy::DohTlsFragment)
    );
    let snap = net::connectivity_snapshot();
    assert_eq!(
        snap.api,
        StageStatus::BypassUsed(BypassKind::DohAndTlsFragment)
    );
    assert_eq!(
        snap.gateway,
        StageStatus::BypassUsed(BypassKind::DohAndTlsFragment)
    );
    assert_eq!(
        snap.cdn,
        StageStatus::BypassUsed(BypassKind::DohAndTlsFragment)
    );
}

// ---------------------------------------------------------------------------
// 5. Negative Controls: Bad Certs, Lookalikes, Bridge Auth, Redirects,
//    DoH Outage, Manual Proxy Precedence, 401/403/429, Interrupted Writes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn negative_controls_reject_bad_certs_bridge_abuse_redirects_and_manual_proxy_failure() {
    let _lock = TEST_LOCK.lock().await;
    let _reset = NetReset;
    let pki = TestPki::new();
    let bad_cert_addr = spawn_bad_cert_tls_server_on(SocketAddr::from(([127, 0, 0, 1], 0))).await;
    let doh_outage = Arc::new(AtomicBool::new(false));
    let (doh_addr, _doh_stats) =
        spawn_local_doh(&pki, bad_cert_addr.ip(), doh_outage.clone()).await;

    let fixture = TestFixture {
        allowed_destinations: vec![
            ("discord.com".into(), bad_cert_addr.port()),
            ("gateway.discord.gg".into(), bad_cert_addr.port()),
        ],
        system_dns: Arc::new(move |_, _| Some(vec![bad_cert_addr])),
        doh_endpoints: vec![(doh_addr, "cloudflare-dns.com".into(), "/dns-query".into())],
        tls_config: Some(pki.ws_client_tls()),
        budget: fast_budget(),
        port_override: Some(bad_cert_addr.port()),
        allow_loopback_ips: true,
        unusable_ips: vec![],
    };
    let _guard = FixtureGuard::install(fixture);
    net::set_bypass_mode(BypassMode::AutoTurkey);
    net::reset_connectivity_session();

    // 1. Invalid certificate on authoritative IP MUST be rejected (HTTPS + WSS).
    let api = Api::new("token".into()).unwrap();
    let err = api
        .http()
        .get(format!(
            "https://discord.com:{}/api/v9/users/@me",
            bad_cert_addr.port()
        ))
        .send()
        .await
        .unwrap_err();
    assert!(
        !super::maybe_recover_https_cert_via_doh(
            &url::Url::parse(&format!(
                "https://discord.com:{}/api/v9/users/@me",
                bad_cert_addr.port()
            ))
            .unwrap(),
            &err
        )
        .await,
        "must not retry when authoritative DoH IP has the same bad cert"
    );
    let ws_req = format!("wss://gateway.discord.gg:{}/?v=10", bad_cert_addr.port())
        .into_client_request()
        .unwrap();
    assert!(websocket::connect(ws_req).await.is_err());
    assert_eq!(
        net::connectivity_snapshot().gateway,
        StageStatus::Failed(FailureStage::Certificate)
    );

    // 2. Restricted loopback bridge rejects missing auth, wrong auth, non-CONNECT, lookalikes, bad ports.
    let ep = bridge::ensure_bridge().expect("bridge must start");
    let raw_send = |req: &str| {
        let addr = ep.addr;
        let req = req.to_owned();
        async move {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut out = vec![0u8; 256];
            let n = s.read(&mut out).await.unwrap();
            String::from_utf8_lossy(&out[..n]).to_string()
        }
    };
    assert!(
        raw_send("GET http://discord.com/ HTTP/1.1\r\n\r\n")
            .await
            .starts_with("HTTP/1.1 405")
    );
    assert!(
        raw_send("CONNECT discord.com:443 HTTP/1.1\r\n\r\n")
            .await
            .starts_with("HTTP/1.1 407")
    );
    assert!(
        raw_send("CONNECT discord.com:443 HTTP/1.1\r\nProxy-Authorization: Basic d3Jvbmc=\r\n\r\n")
            .await
            .starts_with("HTTP/1.1 407")
    );
    assert!(
        raw_send(&format!(
            "CONNECT discord.com.evil.com:443 HTTP/1.1\r\nProxy-Authorization: {}\r\n\r\n",
            ep.expected_auth_header
        ))
        .await
        .starts_with("HTTP/1.1 403")
    );
    assert!(
        raw_send(&format!(
            "CONNECT discord.com:8443 HTTP/1.1\r\nProxy-Authorization: {}\r\n\r\n",
            ep.expected_auth_header
        ))
        .await
        .starts_with("HTTP/1.1 403")
    );
    assert!(
        raw_send(&format!(
            "CONNECT 127.0.0.1:443 HTTP/1.1\r\nProxy-Authorization: {}\r\n\r\n",
            ep.expected_auth_header
        ))
        .await
        .starts_with("HTTP/1.1 400")
    );

    // 3. Resolver outage terminates cleanly within bounded fallback budget.
    drop(_guard);
    doh_outage.store(true, Ordering::Relaxed);
    let outage_fixture = TestFixture {
        allowed_destinations: vec![("discord.com".into(), 443)],
        system_dns: Arc::new(|_, _| None),
        doh_endpoints: vec![(doh_addr, "cloudflare-dns.com".into(), "/dns-query".into())],
        tls_config: Some(pki.ws_client_tls()),
        budget: fast_budget(),
        port_override: None,
        allow_loopback_ips: true,
        unusable_ips: vec![],
    };
    let _outage_guard = FixtureGuard::install(outage_fixture);
    net::reset_connectivity_session();
    let started = Instant::now();
    let api_outage = Api::new("token".into()).unwrap();
    assert!(
        api_outage
            .http()
            .get("https://discord.com/api/v9/users/@me")
            .send()
            .await
            .is_err()
    );
    assert!(started.elapsed() < Duration::from_secs(4));
    assert_eq!(
        net::connectivity_snapshot().dns,
        StageStatus::Failed(FailureStage::Dns)
    );

    // 4. Manual proxy failure takes precedence and is NEVER silently bypassed by AutoTurkey.
    let closed_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let dead_proxy_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);
    let secret_proxy =
        net::Proxy::parse(&format!("http://alice:SuperSecret99@{dead_proxy_addr}")).unwrap();
    net::set_proxy(Some(secret_proxy));
    assert!(
        !bridge::is_bridge_alive(),
        "manual proxy must shut down auto bridge"
    );
    let ws_err = websocket::connect(
        "wss://gateway.discord.gg/?v=10"
            .into_client_request()
            .unwrap(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        !ws_err.contains("SuperSecret99"),
        "proxy credentials must never leak: {ws_err}"
    );
    assert_eq!(
        net::connectivity_snapshot().gateway,
        StageStatus::Failed(FailureStage::ManualProxy)
    );
}

#[tokio::test]
async fn http_401_403_429_redirects_and_interrupted_writes_never_trigger_bypass_or_replay() {
    let _lock = TEST_LOCK.lock().await;
    let _reset = NetReset;
    let pki = TestPki::new();
    let dpi = Arc::new(Mutex::new(DpiMode::AllowAll));
    let media = Arc::new(b"x".to_vec());
    let server_tls = pki.issue_server(&["discord.com"], &[b"http/1.1"]);
    let (peer_addr, peer_obs) = spawn_discord_https_and_ws_peer(server_tls, dpi, media).await;
    let doh_outage = Arc::new(AtomicBool::new(false));
    let (doh_addr, doh_stats) = spawn_local_doh(&pki, peer_addr.ip(), doh_outage).await;

    let fixture = TestFixture {
        allowed_destinations: vec![("discord.com".into(), peer_addr.port())],
        system_dns: Arc::new(move |_, _| Some(vec![peer_addr])),
        doh_endpoints: vec![(doh_addr, "cloudflare-dns.com".into(), "/dns-query".into())],
        tls_config: Some(pki.ws_client_tls()),
        budget: fast_budget(),
        port_override: Some(peer_addr.port()),
        allow_loopback_ips: true,
        unusable_ips: vec![],
    };
    let _guard = FixtureGuard::install(fixture);
    net::set_bypass_mode(BypassMode::AutoTurkey);
    net::reset_connectivity_session();

    let api = Api::new("token".into()).unwrap();
    for (path, expected) in [
        ("/api/v9/status/401", 401),
        ("/api/v9/status/403", 403),
        ("/api/v9/status/429", 429),
    ] {
        let r = api
            .http()
            .get(format!("https://discord.com:{}{path}", peer_addr.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), expected);
    }

    // Unsafe redirect to evil.example is stopped by Api's redirect policy (returns 302, never follows).
    let redir = api
        .http()
        .get(format!(
            "https://discord.com:{}/api/v9/redirect-evil",
            peer_addr.port()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(redir.status().as_u16(), 302);

    // Interrupted POST after server already received it must NEVER be replayed.
    let post_res = api
        .http()
        .post(format!(
            "https://discord.com:{}/api/v9/post-drop-after-recv",
            peer_addr.port()
        ))
        .body("unique-message-body")
        .send()
        .await;
    assert!(post_res.is_err());
    assert_eq!(
        peer_obs.post_count.load(Ordering::Relaxed),
        1,
        "interrupted POST write must never be replayed"
    );

    // Zero fallback traffic caused by 401/403/429/302/interrupted write.
    assert_eq!(doh_stats.queries.load(Ordering::Relaxed), 0);
    assert_eq!(peer_obs.fragmented_hellos_seen.load(Ordering::Relaxed), 0);
    assert_eq!(
        super::cached_strategy_for("discord.com", TransportKind::Https),
        Some(Strategy::Direct)
    );
}

// ---------------------------------------------------------------------------
// 6. Recovery Switching (Restricted -> Healthy -> Restricted),
//    Parallel Coalescing, Shutdown Cleanup & Non-Discord Isolation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn switches_between_restricted_and_healthy_coalesces_parallel_downloads_and_cleans_up() {
    let _lock = TEST_LOCK.lock().await;
    let _reset = NetReset;
    let pki = TestPki::new();
    let dpi = Arc::new(Mutex::new(DpiMode::ResetUnfragmentedSni));
    let media = Arc::new(b"parallel-cdn-media-bytes-payload".to_vec());
    let server_tls = pki.issue_server(&["cdn.discordapp.com"], &[b"http/1.1"]);
    let (real_addr, peer_obs) =
        spawn_discord_https_and_ws_peer(server_tls, dpi.clone(), media.clone()).await;
    let blockpage_addr =
        spawn_http_blockpage_server_on(SocketAddr::from(([127, 0, 0, 2], real_addr.port()))).await;
    let dns_poisoned = Arc::new(AtomicBool::new(true));
    let dns_flag = dns_poisoned.clone();
    let doh_outage = Arc::new(AtomicBool::new(false));
    let (doh_addr, doh_stats) = spawn_local_doh(&pki, real_addr.ip(), doh_outage).await;

    let fixture = TestFixture {
        allowed_destinations: vec![("cdn.discordapp.com".into(), real_addr.port())],
        system_dns: Arc::new(move |_, _| {
            if dns_flag.load(Ordering::Relaxed) {
                Some(vec![blockpage_addr])
            } else {
                Some(vec![real_addr])
            }
        }),
        doh_endpoints: vec![(doh_addr, "cloudflare-dns.com".into(), "/dns-query".into())],
        tls_config: Some(pki.ws_client_tls()),
        budget: fast_budget(),
        port_override: Some(real_addr.port()),
        allow_loopback_ips: true,
        unusable_ips: vec![],
    };
    let _guard = FixtureGuard::install(fixture);
    net::set_bypass_mode(BypassMode::AutoTurkey);
    net::reset_connectivity_session();

    // 8 parallel CDN downloads on a cold restricted route coalesce into 1 DoH lookup.
    let api = Arc::new(Api::new("token".into()).unwrap());
    let mut tasks = Vec::new();
    for idx in 0..8 {
        let api = api.clone();
        let port = real_addr.port();
        tasks.push(tokio::spawn(async move {
            api.http()
                .get(format!(
                    "https://cdn.discordapp.com:{port}/attachments/1/{idx}/a.bin"
                ))
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap()
        }));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap().as_ref(), media.as_slice());
    }
    drop(api);
    assert_eq!(
        doh_stats.queries.load(Ordering::Relaxed),
        1,
        "8 parallel cold downloads must coalesce into exactly 1 DoH query"
    );

    // Switch network back to healthy -> invalidate cache -> returns to Direct!
    dns_poisoned.store(false, Ordering::Relaxed);
    *dpi.lock().unwrap() = DpiMode::AllowAll;
    super::invalidate_caches();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let doh_before_healthy = doh_stats.queries.load(Ordering::Relaxed);
    let frag_before_healthy = peer_obs.fragmented_hellos_seen.load(Ordering::Relaxed);
    let unfrag_before_healthy = peer_obs.unfragmented_hellos_seen.load(Ordering::Relaxed);

    let api_healthy = Api::new("token".into()).unwrap();
    let ok = api_healthy
        .http()
        .get(format!(
            "https://cdn.discordapp.com:{}/attachments/2/1/healthy.bin",
            real_addr.port()
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(ok.as_ref(), media.as_slice());
    assert_eq!(
        doh_stats.queries.load(Ordering::Relaxed),
        doh_before_healthy
    );
    assert_eq!(
        peer_obs.fragmented_hellos_seen.load(Ordering::Relaxed),
        frag_before_healthy
    );
    assert!(
        peer_obs.unfragmented_hellos_seen.load(Ordering::Relaxed) > unfrag_before_healthy,
        "healthy switch must observe a direct unfragmented ClientHello"
    );
    assert_eq!(
        super::cached_strategy_for("cdn.discordapp.com", TransportKind::Https),
        Some(Strategy::Direct)
    );

    // Switch network BACK to restricted while `Direct` is cached -> recovers automatically!
    dns_poisoned.store(true, Ordering::Relaxed);
    *dpi.lock().unwrap() = DpiMode::ResetUnfragmentedSni;
    let api_restricted_again = Api::new("token".into()).unwrap();
    let ok2 = api_restricted_again
        .http()
        .get(format!(
            "https://cdn.discordapp.com:{}/attachments/3/1/restricted.bin",
            real_addr.port()
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(ok2.as_ref(), media.as_slice());
    assert_eq!(
        super::cached_strategy_for("cdn.discordapp.com", TransportKind::Https),
        Some(Strategy::DohTlsFragment)
    );

    // Shutdown cleanly tears down the loopback bridge.
    assert!(bridge::is_bridge_alive());
    net::shutdown_connectivity();
    assert!(!bridge::is_bridge_alive());
}

// ---------------------------------------------------------------------------
// 7. Voice & Go Live Automatic UDP Priming Recovery & Permanent Silence
// ---------------------------------------------------------------------------

#[tokio::test]
async fn voice_udp_auto_priming_recovers_on_fresh_socket_and_reports_permanent_silence() {
    let _lock = TEST_LOCK.lock().await;
    let _reset = NetReset;
    let pki = TestPki::new();
    let fixture = TestFixture {
        allowed_destinations: vec![],
        system_dns: Arc::new(|_, _| None),
        doh_endpoints: vec![],
        tls_config: Some(pki.ws_client_tls()),
        budget: fast_budget(),
        port_override: None,
        allow_loopback_ips: true,
        unusable_ips: vec![],
    };
    let _guard = FixtureGuard::install(fixture);

    // Local UDP voice fixture: ignores discovery unless a socket FIRST sent Drover [0x00], [0x01].
    let udp_server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp_addr = udp_server.local_addr().unwrap();
    type SeenPorts = Arc<Mutex<Vec<(u16, Vec<Vec<u8>>)>>>;
    let seen_ports: SeenPorts = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = seen_ports.clone();

    let server_task = tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        let mut primed_ports: std::collections::HashMap<u16, Vec<Vec<u8>>> =
            std::collections::HashMap::new();
        while let Ok((len, from)) = udp_server.recv_from(&mut buf).await {
            let pkt = buf[..len].to_vec();
            let entry = primed_ports.entry(from.port()).or_default();
            entry.push(pkt.clone());
            // Record in shared log
            {
                let mut log = seen_bg.lock().unwrap();
                if let Some(existing) = log.iter_mut().find(|(p, _)| *p == from.port()) {
                    existing.1.push(pkt.clone());
                } else {
                    log.push((from.port(), vec![pkt.clone()]));
                }
            }
            if len == 74 && entry.len() >= 3 && entry[0] == vec![0u8] && entry[1] == vec![1u8] {
                let mut reply = [0u8; 74];
                reply[..2].copy_from_slice(&2u16.to_be_bytes());
                reply[2..4].copy_from_slice(&70u16.to_be_bytes());
                let ip_str = b"127.0.0.1";
                reply[8..8 + ip_str.len()].copy_from_slice(ip_str);
                reply[72..74].copy_from_slice(&from.port().to_be_bytes());
                let _ = udp_server.send_to(&reply, from).await;
                break;
            }
        }
    });

    // Helper WS server offering our priming-required UDP endpoint.
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_task = tokio::spawn(async move {
        let (stream, _) = ws_listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let _identify = ws.next().await;
        ws.send(Message::text(
            r#"{"op":8,"d":{"heartbeat_interval":41250}}"#,
        ))
        .await
        .unwrap();
        ws.send(Message::text(format!(
            r#"{{"op":2,"d":{{"ssrc":7,"ip":"127.0.0.1","port":{},"modes":["aead_xchacha20_poly1305_rtpsize"],"streams":[{{"ssrc":8,"rtx_ssrc":9}}]}}}}"#,
            udp_addr.port()
        )))
        .await
        .unwrap();
        let select = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(select.contains("\"op\":1"), "{select}");
        let key: Vec<u8> = (0u8..32u8).collect();
        ws.send(Message::text(
            serde_json::json!({
                "op": 4,
                "d": {
                    "mode": "aead_xchacha20_poly1305_rtpsize",
                    "secret_key": key,
                    "dave_protocol_version": 0
                }
            })
            .to_string(),
        ))
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    net::set_bypass_mode(BypassMode::AutoTurkey);
    net::set_prime(None);
    net::reset_connectivity_session();

    let identity = crate::voice_connection::Identity {
        endpoint: format!("ws://127.0.0.1:{}", ws_addr.port()),
        server_id: "1".into(),
        user_id: "2".into(),
        session_id: "3".into(),
        token: "tok".into(),
        streams: serde_json::json!([]),
        user: 2,
        group: 1,
    };
    let conn = crate::voice_connection::Connection::open(&identity, serde_json::json!([]), &[])
        .await
        .expect("AutoTurkey must recover UDP discovery via fresh primed socket");
    let _ = server_task.await;
    let _ = ws_task.await;

    {
        let ports = seen_ports.lock().unwrap();
        assert_eq!(
            ports.len(),
            2,
            "must try direct socket first, then open a fresh UDP socket (different port): {ports:?}"
        );
        assert_ne!(ports[0].0, ports[1].0);
        // First socket sent only 74-byte discovery asks (no priming).
        assert!(ports[0].1.iter().all(|p| p.len() == 74));
        // Second fresh socket sent exact Drover priming [0], [1] ONCE then 74-byte discovery on the same socket.
        assert_eq!(ports[1].1[0], vec![0u8]);
        assert_eq!(ports[1].1[1], vec![1u8]);
        assert_eq!(ports[1].1[2].len(), 74);
        assert_eq!(conn.udp.local_addr().unwrap().port(), ports[1].0);
    }
    assert_eq!(
        net::connectivity_snapshot().voice_stream,
        StageStatus::BypassUsed(BypassKind::AutoUdpPrime)
    );

    // Permanent UDP silence fails cleanly and reports UDP discovery failure stage.
    let silent_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let silent_port = silent_udp.local_addr().unwrap().port();
    let ws_listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr2 = ws_listener2.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = ws_listener2.accept().await
            && let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await
        {
            let _ = ws.next().await;
            let _ = ws
                .send(Message::text(
                    r#"{"op":8,"d":{"heartbeat_interval":41250}}"#,
                ))
                .await;
            let _ = ws
                .send(Message::text(format!(
                    r#"{{"op":2,"d":{{"ssrc":7,"ip":"127.0.0.1","port":{silent_port},"modes":["aead_xchacha20_poly1305_rtpsize"],"streams":[{{"ssrc":8,"rtx_ssrc":9}}]}}}}"#
                )))
                .await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
    net::reset_connectivity_session();
    let identity2 = crate::voice_connection::Identity {
        endpoint: format!("ws://127.0.0.1:{}", ws_addr2.port()),
        server_id: "1".into(),
        user_id: "2".into(),
        session_id: "3".into(),
        token: "tok".into(),
        streams: serde_json::json!([]),
        user: 2,
        group: 1,
    };
    let err = crate::voice_connection::Connection::open(&identity2, serde_json::json!([]), &[])
        .await
        .err()
        .expect("permanent UDP silence must fail")
        .to_string();
    assert!(
        err.to_ascii_lowercase().contains("udp") || err.to_ascii_lowercase().contains("discovery"),
        "{err}"
    );
    let snap = net::connectivity_snapshot();
    assert_eq!(
        snap.voice_stream,
        StageStatus::Failed(FailureStage::UdpDiscovery)
    );
    assert_eq!(
        snap.first_failure,
        Some((Stage::VoiceStream, FailureStage::UdpDiscovery))
    );
}

#[tokio::test]
async fn poisoned_dns_wrong_cert_blockpage_recovers_via_doh_without_relaxing_tls() {
    let _lock = TEST_LOCK.lock().await;
    let _reset = NetReset;
    let pki = TestPki::new();
    let dpi = Arc::new(Mutex::new(DpiMode::AllowAll));
    let media = Arc::new(b"valid-after-wrong-cert-dns-recovery".to_vec());
    let server_tls = pki.issue_server(
        &["discord.com", "cdn.discordapp.com", "gateway.discord.gg"],
        &[b"http/1.1"],
    );
    let (real_addr, _peer_obs) = spawn_discord_https_and_ws_peer(server_tls, dpi, media).await;
    // Poisoned system DNS returns a DIFFERENT IP speaking TLS with a wrong block-page cert.
    let wrong_cert_addr =
        spawn_bad_cert_tls_server_on(SocketAddr::from(([127, 0, 0, 3], real_addr.port()))).await;
    let doh_outage = Arc::new(AtomicBool::new(false));
    let (doh_addr, doh_stats) = spawn_local_doh(&pki, real_addr.ip(), doh_outage).await;

    let fixture = TestFixture {
        allowed_destinations: vec![
            ("discord.com".into(), real_addr.port()),
            ("gateway.discord.gg".into(), real_addr.port()),
        ],
        system_dns: Arc::new(move |_, _| Some(vec![wrong_cert_addr])),
        doh_endpoints: vec![(doh_addr, "cloudflare-dns.com".into(), "/dns-query".into())],
        tls_config: Some(pki.ws_client_tls()),
        budget: fast_budget(),
        port_override: Some(real_addr.port()),
        allow_loopback_ips: true,
        unusable_ips: vec![],
    };
    let _guard = FixtureGuard::install(fixture);
    net::set_bypass_mode(BypassMode::AutoTurkey);
    net::reset_connectivity_session();

    // WebSocket immediately recovers by moving from poisoned system IP to DoH IP (with strict TLS check).
    assert_wss_exchange(&format!(
        "wss://gateway.discord.gg:{}/?v=10",
        real_addr.port()
    ))
    .await;
    assert!(doh_stats.queries.load(Ordering::Relaxed) >= 1);
    assert_eq!(
        super::cached_strategy_for("gateway.discord.gg", TransportKind::WebSocket),
        Some(Strategy::DohDirect)
    );
}

#[tokio::test]
async fn manual_udp_priming_takes_precedence_and_is_never_duplicated() {
    let _lock = TEST_LOCK.lock().await;
    let _reset = NetReset;
    let pki = TestPki::new();
    let fixture = TestFixture {
        allowed_destinations: vec![],
        system_dns: Arc::new(|_, _| None),
        doh_endpoints: vec![],
        tls_config: Some(pki.ws_client_tls()),
        budget: fast_budget(),
        port_override: None,
        allow_loopback_ips: true,
        unusable_ips: vec![],
    };
    let _guard = FixtureGuard::install(fixture);

    let udp_server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp_addr = udp_server.local_addr().unwrap();
    let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let packets_bg = packets.clone();
    let udp_task = tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((len, from)) = udp_server.recv_from(&mut buf).await {
            let pkt = buf[..len].to_vec();
            packets_bg.lock().unwrap().push(pkt);
            if len == 74 {
                let mut reply = [0u8; 74];
                reply[..2].copy_from_slice(&2u16.to_be_bytes());
                reply[2..4].copy_from_slice(&70u16.to_be_bytes());
                reply[8..17].copy_from_slice(b"127.0.0.1");
                reply[72..74].copy_from_slice(&from.port().to_be_bytes());
                let _ = udp_server.send_to(&reply, from).await;
                break;
            }
        }
    });

    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_task = tokio::spawn(async move {
        let (stream, _) = ws_listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let _ = ws.next().await;
        ws.send(Message::text(
            r#"{"op":8,"d":{"heartbeat_interval":41250}}"#,
        ))
        .await
        .unwrap();
        ws.send(Message::text(format!(
            r#"{{"op":2,"d":{{"ssrc":7,"ip":"127.0.0.1","port":{},"modes":["aead_xchacha20_poly1305_rtpsize"],"streams":[{{"ssrc":8,"rtx_ssrc":9}}]}}}}"#,
            udp_addr.port()
        )))
        .await
        .unwrap();
        let _ = ws.next().await;
        let key: Vec<u8> = (0u8..32u8).collect();
        ws.send(Message::text(
            serde_json::json!({
                "op": 4,
                "d": {
                    "mode": "aead_xchacha20_poly1305_rtpsize",
                    "secret_key": key,
                    "dave_protocol_version": 0
                }
            })
            .to_string(),
        ))
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
    });

    net::set_bypass_mode(BypassMode::AutoTurkey);
    net::set_prime(Some(net::Prime::from_inputs("de ad", "be ef", 20).unwrap()));
    net::reset_connectivity_session();

    let identity = crate::voice_connection::Identity {
        endpoint: format!("ws://127.0.0.1:{}", ws_addr.port()),
        server_id: "1".into(),
        user_id: "2".into(),
        session_id: "3".into(),
        token: "tok".into(),
        streams: serde_json::json!([]),
        user: 2,
        group: 1,
    };
    let _conn = crate::voice_connection::Connection::open(&identity, serde_json::json!([]), &[])
        .await
        .unwrap();
    let _ = udp_task.await;
    let _ = ws_task.await;

    let seen = packets.lock().unwrap();
    assert_eq!(
        seen.len(),
        3,
        "manual priming must not duplicate Drover: {seen:?}"
    );
    assert_eq!(seen[0], vec![0xde, 0xad]);
    assert_eq!(seen[1], vec![0xbe, 0xef]);
    assert_eq!(seen[2].len(), 74);
    assert_eq!(
        net::connectivity_snapshot().voice_stream,
        StageStatus::BypassUsed(BypassKind::ManualUdpPrime)
    );
}

#[tokio::test]
async fn unrelated_with_proxy_clients_do_not_start_or_use_discord_auto_bridge() {
    let _lock = TEST_LOCK.lock().await;
    let _reset = NetReset;
    net::set_bypass_mode(BypassMode::AutoTurkey);
    net::set_proxy(None);
    net::shutdown_connectivity();
    assert!(!bridge::is_bridge_alive());

    // Simulate a non-Discord HTTP endpoint (such as updater / themes / localhost).
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = listener.accept().await {
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfree")
                .await;
        }
    });

    let unrelated = net::with_proxy(reqwest::Client::builder()).build().unwrap();
    let body = unrelated
        .get(format!("http://{addr}/releases"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "free");
    assert!(
        !bridge::is_bridge_alive(),
        "non-Discord clients using net::with_proxy must stay outside the Discord auto bridge"
    );
}

#[tokio::test]
async fn https_bridge_preserves_http2_alpn_and_connection_reuse_under_tls_fragmentation() {
    let _lock = TEST_LOCK.lock().await;
    let _reset = NetReset;
    let pki = TestPki::new();
    let dpi = Arc::new(Mutex::new(DpiMode::ResetUnfragmentedSni));
    let media = Arc::new(b"h2-reused-payload".to_vec());
    let server_tls = pki.issue_server(&["discord.com"], &[b"h2", b"http/1.1"]);
    let (peer_addr, peer_obs) = spawn_discord_https_and_ws_peer(server_tls, dpi, media).await;

    let fixture = TestFixture {
        allowed_destinations: vec![("discord.com".into(), peer_addr.port())],
        system_dns: Arc::new(move |_, _| Some(vec![peer_addr])),
        doh_endpoints: vec![],
        tls_config: Some(pki.ws_client_tls()),
        budget: fast_budget(),
        port_override: Some(peer_addr.port()),
        allow_loopback_ips: true,
        unusable_ips: vec![],
    };
    let _guard = FixtureGuard::install(fixture);
    net::set_bypass_mode(BypassMode::AutoTurkey);
    net::reset_connectivity_session();

    let api = Api::new("token".into()).unwrap();
    for _ in 0..3 {
        let resp = api
            .http()
            .get(format!(
                "https://discord.com:{}/api/v9/users/@me",
                peer_addr.port()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.version(), reqwest::Version::HTTP_2);
        let body = resp.text().await.unwrap();
        assert!(body.contains("tr-tester"));
    }

    assert_eq!(
        peer_obs.h2_connections.load(Ordering::Relaxed),
        1,
        "three sequential HTTPS API requests must reuse one HTTP/2 connection through the bridge"
    );
    assert_eq!(
        peer_obs.fragmented_hellos_seen.load(Ordering::Relaxed),
        1,
        "connection reuse should handshake once with fragmented ClientHello"
    );
}
