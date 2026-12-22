//! Built-in, driverless, process-scoped Discord connectivity engine.
//!
//! Coordinates healthy direct access, validated RFC 8484 DNS-over-HTTPS
//! fallback, RFC 8446 §5.1 TLS ClientHello record fragmentation, UDP priming
//! recovery diagnostics, strategy caching with single-flight coalescing, and
//! worker IPC parity.

pub mod bridge;
pub mod dns;
pub mod policy;
pub mod tls_frag;

#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    fmt,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex, OnceLock, PoisonError, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::watch,
    time::timeout,
};
use tokio_rustls::client::TlsStream;

pub use policy::{BypassMode, FallbackBudget, FixtureGuard, Stage, TestFixture, TransportKind};

const STRATEGY_CACHE_TTL: Duration = Duration::from_secs(300);
const MAX_STRATEGY_ENTRIES: usize = 128;

/// Ordered transport strategies per `(host, transport)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    Direct,
    DirectTlsFragment,
    DirectTlsEarlyFragment,
    DohDirect,
    DohTlsFragment,
    DohTlsEarlyFragment,
}

impl Strategy {
    const SYSTEM: [Self; 3] = [
        Self::Direct,
        Self::DirectTlsFragment,
        Self::DirectTlsEarlyFragment,
    ];
    const DOH: [Self; 3] = [
        Self::DohDirect,
        Self::DohTlsFragment,
        Self::DohTlsEarlyFragment,
    ];

    pub const fn uses_doh(self) -> bool {
        matches!(
            self,
            Self::DohDirect | Self::DohTlsFragment | Self::DohTlsEarlyFragment
        )
    }

    pub const fn uses_tls_fragment(self) -> bool {
        self.split().is_some()
    }

    const fn split(self) -> Option<tls_frag::Split> {
        match self {
            Self::Direct | Self::DohDirect => None,
            Self::DirectTlsFragment | Self::DohTlsFragment => Some(tls_frag::Split::Sni),
            Self::DirectTlsEarlyFragment | Self::DohTlsEarlyFragment => {
                Some(tls_frag::Split::EarlyAndSni)
            }
        }
    }

    // Reserve time for the remaining profiles even when a filter silently drops packets.
    fn probe_deadline(self, deadline: Instant) -> Instant {
        let now = Instant::now();
        let slots = match self.split() {
            None => 3,
            Some(tls_frag::Split::Sni) => 2,
            Some(tls_frag::Split::EarlyAndSni) => 1,
        };
        now + deadline.saturating_duration_since(now) / slots
    }

    pub const fn is_bypass(self) -> bool {
        !matches!(self, Self::Direct)
    }
}

/// Specific bypass mechanism actually used to recover a stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BypassKind {
    Doh,
    TlsFragment,
    DohAndTlsFragment,
    AutoUdpPrime,
    ManualUdpPrime,
}

/// First failing stage surfaced in concise local diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureStage {
    Dns,
    Tcp,
    TlsHandshake,
    Certificate,
    UdpDiscovery,
    ManualProxy,
    Cancelled,
}

/// Concise anonymized status for a single connectivity stage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageStatus {
    #[default]
    Untested,
    Direct,
    BypassUsed(BypassKind),
    ManualProxy,
    Failed(FailureStage),
}

/// Anonymized local connectivity diagnostics snapshot (no IPs, URLs, tokens,
/// account IDs, or proxy credentials).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticsSnapshot {
    pub mode: BypassMode,
    pub manual_proxy_active: bool,
    pub manual_udp_prime_active: bool,
    pub dns: StageStatus,
    pub api: StageStatus,
    pub gateway: StageStatus,
    pub cdn: StageStatus,
    pub voice_stream: StageStatus,
    pub voice_media_outbound: bool,
    pub voice_media_inbound: bool,
    pub first_failure: Option<(Stage, FailureStage)>,
}

/// Compact IPC update sent from `--stream-worker` back to the parent process
/// so Go Live share/watch transport and media status appear in diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerConnectivityUpdate {
    VoiceStage(StageStatus),
    MediaFlow { outbound: bool, inbound: bool },
    DnsStage(StageStatus),
}

/// Serializable UDP priming config transported to `--stream-worker`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrimeConfig {
    pub packets: Vec<Vec<u8>>,
    pub delay_ms: u64,
}

impl From<&crate::net::Prime> for PrimeConfig {
    fn from(prime: &crate::net::Prime) -> Self {
        Self {
            packets: prime.packets.clone(),
            delay_ms: prime.delay.min(crate::net::MOST_DELAY).as_millis() as u64,
        }
    }
}

impl From<PrimeConfig> for crate::net::Prime {
    fn from(cfg: PrimeConfig) -> Self {
        Self {
            packets: cfg
                .packets
                .into_iter()
                .take(crate::net::MAX_PRIME_PACKETS)
                .map(|mut p| {
                    p.truncate(crate::net::MAX_PRIME_PACKET_BYTES);
                    p
                })
                .collect(),
            delay: Duration::from_millis(cfg.delay_ms).min(crate::net::MOST_DELAY),
        }
    }
}

/// Effective network configuration carried over the private stdin IPC pipe to
/// `--stream-worker` (never via process argv or logs).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerNetworkConfig {
    #[serde(default)]
    pub bypass_mode: BypassMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prime: Option<PrimeConfig>,
}

impl Default for WorkerNetworkConfig {
    fn default() -> Self {
        Self {
            bypass_mode: BypassMode::AutoTurkey,
            proxy_url: None,
            prime: None,
        }
    }
}

impl fmt::Debug for WorkerNetworkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let proxy = self.proxy_url.as_deref().map(|raw| {
            crate::net::Proxy::parse(raw)
                .map(|p| p.redacted())
                .unwrap_or_else(|_| "<redacted>".to_owned())
        });
        f.debug_struct("WorkerNetworkConfig")
            .field("bypass_mode", &self.bypass_mode)
            .field("proxy", &proxy)
            .field("has_prime", &self.prime.is_some())
            .finish()
    }
}

#[derive(Clone, Copy, Debug)]
struct CachedStrategy {
    strategy: Strategy,
    expires_at: Instant,
    failures: u8,
}

#[derive(Clone, Debug)]
struct LastHttpsAttempt {
    used_system_dns: bool,
    tried_ips: Vec<IpAddr>,
    at: Instant,
}

#[derive(Default)]
struct EngineState {
    strategies: HashMap<(String, TransportKind), CachedStrategy>,
    probe_locks: HashMap<(String, TransportKind), Arc<tokio::sync::Mutex<()>>>,
    last_https: HashMap<String, LastHttpsAttempt>,
    dns: StageStatus,
    api: StageStatus,
    gateway: StageStatus,
    cdn: StageStatus,
    voice_stream: StageStatus,
    voice_media_outbound: bool,
    voice_media_inbound: bool,
    first_failure: Option<(Stage, FailureStage)>,
}

type WorkerReporter = Arc<dyn Fn(WorkerConnectivityUpdate) + Send + Sync>;

static BYPASS_MODE: RwLock<BypassMode> = RwLock::new(BypassMode::AutoTurkey);
static ENGINE: Mutex<Option<EngineState>> = Mutex::new(None);
static EPOCH: AtomicU64 = AtomicU64::new(1);
static EPOCH_TX: OnceLock<watch::Sender<u64>> = OnceLock::new();
static WORKER_REPORTER: RwLock<Option<WorkerReporter>> = RwLock::new(None);

fn epoch_sender() -> &'static watch::Sender<u64> {
    EPOCH_TX.get_or_init(|| watch::channel(EPOCH.load(Ordering::Acquire)).0)
}

pub fn current_epoch() -> u64 {
    *epoch_sender().borrow()
}

pub fn subscribe_epoch() -> watch::Receiver<u64> {
    epoch_sender().subscribe()
}

fn bump_epoch() {
    let next = EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
    epoch_sender().send_replace(next);
}

fn with_engine<T>(f: impl FnOnce(&mut EngineState) -> T) -> T {
    let mut guard = ENGINE.lock().unwrap_or_else(PoisonError::into_inner);
    f(guard.get_or_insert_with(EngineState::default))
}

/// Registers an optional child-process callback to forward anonymized stage
/// updates over stdout IPC to the parent process.
pub fn set_worker_reporter(reporter: Option<Arc<dyn Fn(WorkerConnectivityUpdate) + Send + Sync>>) {
    *WORKER_REPORTER
        .write()
        .unwrap_or_else(PoisonError::into_inner) = reporter;
}

fn emit_worker_update(update: WorkerConnectivityUpdate) {
    if let Some(reporter) = WORKER_REPORTER
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
    {
        reporter(update);
    }
}

/// Applies an anonymized connectivity status update received from a child
/// stream worker into the parent's diagnostics snapshot.
pub fn merge_worker_update(update: WorkerConnectivityUpdate) {
    match update {
        WorkerConnectivityUpdate::VoiceStage(status) => record_stage(Stage::VoiceStream, status),
        WorkerConnectivityUpdate::DnsStage(status) => record_stage(Stage::Dns, status),
        WorkerConnectivityUpdate::MediaFlow { outbound, inbound } => {
            note_media_flow(outbound, inbound);
        }
    }
}

pub fn bypass_mode() -> BypassMode {
    *BYPASS_MODE.read().unwrap_or_else(PoisonError::into_inner)
}

pub fn set_bypass_mode(mode: BypassMode) {
    let mut slot = BYPASS_MODE.write().unwrap_or_else(PoisonError::into_inner);
    let changed = *slot != mode;
    *slot = mode;
    drop(slot);
    if changed {
        if !mode.is_auto() {
            bridge::shutdown_bridge();
        }
        invalidate_caches();
    }
}

/// Clears cached strategies, DoH answers, and bumps the cancellation epoch so
/// stale in-flight attempts abort cleanly.
pub fn invalidate_caches() {
    bump_epoch();
    dns::clear_cache();
    with_engine(|state| {
        state.strategies.clear();
        state.last_https.clear();
        state.first_failure = None;
    });
}

/// Resets per-session connectivity state on logout, account switch, or manual retry.
pub fn reset_session() {
    bump_epoch();
    dns::clear_cache();
    with_engine(|state| {
        state.strategies.clear();
        state.last_https.clear();
        state.dns = StageStatus::Untested;
        state.api = StageStatus::Untested;
        state.gateway = StageStatus::Untested;
        state.cdn = StageStatus::Untested;
        state.voice_stream = StageStatus::Untested;
        state.voice_media_outbound = false;
        state.voice_media_inbound = false;
        state.first_failure = None;
    });
}

/// Cancels active tasks and cleanly shuts down the restricted loopback bridge.
pub fn shutdown() {
    bump_epoch();
    bridge::shutdown_bridge();
    dns::clear_cache();
}

/// Returns the current anonymized local diagnostics snapshot.
pub fn diagnostics_snapshot() -> DiagnosticsSnapshot {
    let mode = bypass_mode();
    let manual_proxy_active = crate::net::proxy().is_some();
    let manual_udp_prime_active = crate::net::prime_setting().is_some();
    with_engine(|state| DiagnosticsSnapshot {
        mode,
        manual_proxy_active,
        manual_udp_prime_active,
        dns: state.dns,
        api: state.api,
        gateway: state.gateway,
        cdn: state.cdn,
        voice_stream: state.voice_stream,
        voice_media_outbound: state.voice_media_outbound,
        voice_media_inbound: state.voice_media_inbound,
        first_failure: state.first_failure,
    })
}

pub fn record_stage(stage: Stage, status: StageStatus) {
    with_engine(|state| {
        let slot = match stage {
            Stage::Dns => &mut state.dns,
            Stage::Api => &mut state.api,
            Stage::Gateway => &mut state.gateway,
            Stage::Cdn => &mut state.cdn,
            Stage::VoiceStream => &mut state.voice_stream,
        };
        *slot = status;
        match status {
            StageStatus::Failed(reason) => {
                if state.first_failure.is_none() {
                    state.first_failure = Some((stage, reason));
                }
            }
            StageStatus::Direct | StageStatus::BypassUsed(_) | StageStatus::ManualProxy => {
                if state.first_failure.is_some_and(|(s, _)| s == stage) {
                    state.first_failure = None;
                }
            }
            StageStatus::Untested => {}
        }
    });
    match stage {
        Stage::VoiceStream => emit_worker_update(WorkerConnectivityUpdate::VoiceStage(status)),
        Stage::Dns => emit_worker_update(WorkerConnectivityUpdate::DnsStage(status)),
        _ => {}
    }
}

/// Records confirmed actual encrypted RTP outbound/inbound media activity
/// independently of WebSocket connection state.
pub fn note_media_flow(outbound: bool, inbound: bool) {
    if !outbound && !inbound {
        return;
    }
    let changed = with_engine(|state| {
        let before = (state.voice_media_outbound, state.voice_media_inbound);
        if outbound {
            state.voice_media_outbound = true;
        }
        if inbound {
            state.voice_media_inbound = true;
        }
        before != (state.voice_media_outbound, state.voice_media_inbound)
    });
    if changed {
        emit_worker_update(WorkerConnectivityUpdate::MediaFlow { outbound, inbound });
    }
}

pub fn note_manual_proxy_result(host: &str, ok: bool) {
    let stage = policy::stage_for_host(host);
    if ok {
        record_stage(stage, StageStatus::ManualProxy);
    } else {
        record_stage(stage, StageStatus::Failed(FailureStage::ManualProxy));
    }
}

pub fn note_direct_result(host: &str, ok: bool, failure: FailureStage) {
    if !policy::is_eligible_discord_host(host) && policy::active_fixture().is_none() {
        return;
    }
    let stage = policy::stage_for_host(host);
    if ok {
        record_stage(stage, StageStatus::Direct);
    } else {
        record_stage(stage, StageStatus::Failed(failure));
    }
}

/// Records the outcome of voice/Go Live UDP address discovery.
pub fn note_udp_discovery_result(outcome: UdpDiscoveryOutcome) {
    match outcome {
        UdpDiscoveryOutcome::Direct => {
            // Preserve a bypass status if the voice WebSocket itself required bypass.
            let keep_bypass =
                with_engine(|state| matches!(state.voice_stream, StageStatus::BypassUsed(_)));
            if !keep_bypass {
                record_stage(Stage::VoiceStream, StageStatus::Direct);
            }
        }
        UdpDiscoveryOutcome::AutoPrimed => {
            record_stage(
                Stage::VoiceStream,
                StageStatus::BypassUsed(BypassKind::AutoUdpPrime),
            );
        }
        UdpDiscoveryOutcome::ManualPrimed => {
            record_stage(
                Stage::VoiceStream,
                StageStatus::BypassUsed(BypassKind::ManualUdpPrime),
            );
        }
        UdpDiscoveryOutcome::Failed => {
            record_stage(
                Stage::VoiceStream,
                StageStatus::Failed(FailureStage::UdpDiscovery),
            );
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UdpDiscoveryOutcome {
    Direct,
    AutoPrimed,
    ManualPrimed,
    Failed,
}

fn strategy_status(strategy: Strategy) -> StageStatus {
    match strategy {
        Strategy::Direct => StageStatus::Direct,
        Strategy::DirectTlsFragment | Strategy::DirectTlsEarlyFragment => {
            StageStatus::BypassUsed(BypassKind::TlsFragment)
        }
        Strategy::DohDirect => StageStatus::BypassUsed(BypassKind::Doh),
        Strategy::DohTlsFragment | Strategy::DohTlsEarlyFragment => {
            StageStatus::BypassUsed(BypassKind::DohAndTlsFragment)
        }
    }
}

fn cached_strategy(host: &str, transport: TransportKind) -> Option<Strategy> {
    with_engine(|state| {
        let entry = state.strategies.get(&(host.to_owned(), transport))?;
        if entry.expires_at > Instant::now() {
            Some(entry.strategy)
        } else {
            None
        }
    })
}

fn store_strategy(host: &str, transport: TransportKind, strategy: Strategy) {
    with_engine(|state| {
        let now = Instant::now();
        if state.strategies.len() >= MAX_STRATEGY_ENTRIES {
            state.strategies.retain(|_, v| v.expires_at > now);
            if state.strategies.len() >= MAX_STRATEGY_ENTRIES {
                state.strategies.clear();
            }
        }
        state.strategies.insert(
            (host.to_owned(), transport),
            CachedStrategy {
                strategy,
                expires_at: now + STRATEGY_CACHE_TTL,
                failures: 0,
            },
        );
    });
}

fn note_cached_strategy_failure(host: &str, transport: TransportKind) {
    with_engine(|state| {
        let key = (host.to_owned(), transport);
        if let Some(entry) = state.strategies.get_mut(&key) {
            entry.failures = entry.failures.saturating_add(1);
            // Invalidate promptly on failure so recovery runs immediately.
            if entry.failures >= 1 {
                state.strategies.remove(&key);
            }
        }
    });
}

fn probe_lock_for(host: &str, transport: TransportKind) -> Arc<tokio::sync::Mutex<()>> {
    with_engine(|state| {
        if state.probe_locks.len() >= MAX_STRATEGY_ENTRIES {
            state
                .probe_locks
                .retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        state
            .probe_locks
            .entry((host.to_owned(), transport))
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    })
}

/// Returns the cached strategy for `(host, transport)`, if any (used in tests).
pub fn cached_strategy_for(host: &str, transport: TransportKind) -> Option<Strategy> {
    let normalized = policy::normalize_dns_host(host)?;
    cached_strategy(&normalized, transport)
}

/// Result of establishing an HTTPS raw TCP tunnel inside the loopback bridge.
pub struct EstablishedHttpsTunnel {
    pub stream: TcpStream,
    pub first_reply: Vec<u8>,
    pub strategy: Strategy,
}

/// Establishes an upstream TCP connection for the restricted loopback CONNECT
/// bridge, forwarding `client_hello` (directly or RFC 8446 fragmented) and
/// confirming a valid TLS Handshake record (`0x16`) arrives before handing any
/// bytes back to `reqwest`.
pub async fn establish_https_tunnel(
    host: &str,
    port: u16,
    client_hello: &[u8],
    started_epoch: u64,
) -> Result<EstablishedHttpsTunnel> {
    let normalized = policy::normalize_dns_host(host).context("invalid Discord host")?;
    let budget = policy::current_budget();
    let deadline = Instant::now() + budget.total_budget;
    let stage = policy::stage_for_host(&normalized);

    // Fast path: strategy already cached.
    if let Some(strategy) = cached_strategy(&normalized, TransportKind::Https) {
        if current_epoch() != started_epoch {
            record_stage(stage, StageStatus::Failed(FailureStage::Cancelled));
            bail!("connection attempt cancelled");
        }
        match try_https_strategy(&normalized, port, client_hello, strategy, budget, deadline).await
        {
            Ok(established) => {
                record_success_metrics(stage, strategy);
                return Ok(established);
            }
            Err(err) => {
                tracing::debug!(host = %normalized, ?strategy, %err, "cached HTTPS strategy failed; re-probing");
                note_cached_strategy_failure(&normalized, TransportKind::Https);
                if strategy.uses_doh() {
                    dns::clear_cache();
                }
            }
        }
    }

    // Coalesce cold strategy probes per `(host, Https)` so concurrent downloads
    // share one probe sequence instead of multiplying fallback traffic.
    let lock = probe_lock_for(&normalized, TransportKind::Https);
    let remaining = deadline.saturating_duration_since(Instant::now());
    let _guard = timeout(remaining, lock.lock())
        .await
        .context("timed out waiting on coalesced connectivity probe")?;

    if current_epoch() != started_epoch {
        record_stage(stage, StageStatus::Failed(FailureStage::Cancelled));
        bail!("connection attempt cancelled");
    }

    // Another concurrent caller may have already found and cached the winner.
    if let Some(strategy) = cached_strategy(&normalized, TransportKind::Https)
        && let Ok(established) =
            try_https_strategy(&normalized, port, client_hello, strategy, budget, deadline).await
    {
        record_success_metrics(stage, strategy);
        return Ok(established);
    }

    let res = probe_https_ordered(
        &normalized,
        port,
        client_hello,
        budget,
        deadline,
        started_epoch,
    )
    .await;
    match res {
        Ok(established) => {
            store_strategy(&normalized, TransportKind::Https, established.strategy);
            record_success_metrics(stage, established.strategy);
            Ok(established)
        }
        Err((failure, err)) => {
            record_stage(stage, StageStatus::Failed(failure));
            Err(err)
        }
    }
}

fn record_success_metrics(stage: Stage, strategy: Strategy) {
    if strategy.uses_doh() {
        record_stage(Stage::Dns, StageStatus::BypassUsed(BypassKind::Doh));
    } else {
        record_stage(Stage::Dns, StageStatus::Direct);
    }
    record_stage(stage, strategy_status(strategy));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeOutcome {
    TcpFailed,
    TlsResetOrStall,
    NonTlsResponse,
}

async fn probe_https_single_addr(
    addr: SocketAddr,
    client_hello: &[u8],
    strategy: Strategy,
    budget: FallbackBudget,
    deadline: Instant,
) -> std::result::Result<(TcpStream, Vec<u8>), (ProbeOutcome, anyhow::Error)> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err((
            ProbeOutcome::TcpFailed,
            anyhow!("fallback budget exhausted"),
        ));
    }

    let connect_limit = budget.tcp_connect_timeout.min(remaining);
    let mut tcp = match timeout(connect_limit, TcpStream::connect(addr)).await {
        Ok(Ok(tcp)) => tcp,
        Ok(Err(err)) => return Err((ProbeOutcome::TcpFailed, err.into())),
        Err(_) => return Err((ProbeOutcome::TcpFailed, anyhow!("TCP connect timed out"))),
    };
    let _ = tcp.set_nodelay(true);

    let write_res = if let Some(split) = strategy.split() {
        tls_frag::write_fragmented_client_hello(
            &mut tcp,
            client_hello,
            budget.fragment_delay,
            split,
        )
        .await
        .map(|_| ())
    } else {
        async {
            tcp.write_all(client_hello).await?;
            tcp.flush().await
        }
        .await
    };
    if let Err(err) = write_res {
        return Err((ProbeOutcome::TlsResetOrStall, err.into()));
    }

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err((
            ProbeOutcome::TlsResetOrStall,
            anyhow!("fallback budget exhausted waiting for ServerHello"),
        ));
    }
    let probe_limit = budget.tls_probe_timeout.min(remaining);
    let mut reply = vec![0u8; 4096];
    let n = match timeout(probe_limit, tcp.read(&mut reply)).await {
        Ok(Ok(0)) => {
            return Err((
                ProbeOutcome::TlsResetOrStall,
                anyhow!("peer closed connection before ServerHello"),
            ));
        }
        Ok(Ok(n)) => n,
        Ok(Err(err)) => return Err((ProbeOutcome::TlsResetOrStall, err.into())),
        Err(_) => {
            return Err((
                ProbeOutcome::TlsResetOrStall,
                anyhow!("TLS ServerHello timed out"),
            ));
        }
    };
    reply.truncate(n);

    // Valid TLS ServerHello starts with ContentType = 0x16 (Handshake) and legacy major version 0x03.
    // A plaintext HTTP block page (e.g. `HTTP/1.1 302`) or pre-ServerHello fatal alert is rejected.
    if reply.len() < 2 || reply[0] != tls_frag::TLS_CONTENT_TYPE_HANDSHAKE || reply[1] != 0x03 {
        return Err((
            ProbeOutcome::NonTlsResponse,
            anyhow!("peer answered with non-TLS or rejected handshake bytes"),
        ));
    }
    Ok((tcp, reply))
}

async fn try_https_strategy(
    host: &str,
    port: u16,
    client_hello: &[u8],
    strategy: Strategy,
    budget: FallbackBudget,
    deadline: Instant,
) -> Result<EstablishedHttpsTunnel> {
    let addrs = if strategy.uses_doh() {
        let (addrs, _) = dns::resolve_doh(host, port, budget, deadline).await?;
        addrs
    } else {
        let lookup = dns::resolve_system(host, port, budget).await;
        if lookup.usable.is_empty() {
            bail!(
                "{}",
                lookup
                    .error
                    .unwrap_or_else(|| "system DNS returned no usable addresses".to_owned())
            );
        }
        lookup.usable
    };

    let mut last_err = anyhow!("no addresses available");
    let mut tried_ips = Vec::with_capacity(addrs.len());
    for addr in addrs.into_iter().take(2) {
        tried_ips.push(addr.ip());
        match probe_https_single_addr(addr, client_hello, strategy, budget, deadline).await {
            Ok((stream, first_reply)) => {
                record_last_https(host, !strategy.uses_doh(), tried_ips);
                return Ok(EstablishedHttpsTunnel {
                    stream,
                    first_reply,
                    strategy,
                });
            }
            Err((_, err)) => last_err = err,
        }
    }
    Err(last_err)
}

async fn probe_https_profiles(
    addr: SocketAddr,
    client_hello: &[u8],
    profiles: [Strategy; 3],
    budget: FallbackBudget,
    deadline: Instant,
    started_epoch: u64,
) -> std::result::Result<EstablishedHttpsTunnel, (FailureStage, anyhow::Error)> {
    // A stalled TLS handshake can affect every IP for the host. Change the record
    // layout on the responding address first, without retrying TCP or certificate errors.
    let mut last = (FailureStage::TlsHandshake, anyhow!("TLS attempt timed out"));
    for strategy in profiles {
        if current_epoch() != started_epoch {
            return Err((FailureStage::Cancelled, anyhow!("cancelled")));
        }
        let limit = strategy.probe_deadline(deadline);
        match probe_https_single_addr(addr, client_hello, strategy, budget, limit).await {
            Ok((stream, first_reply)) => {
                return Ok(EstablishedHttpsTunnel {
                    stream,
                    first_reply,
                    strategy,
                });
            }
            Err((ProbeOutcome::TcpFailed, err)) => return Err((FailureStage::Tcp, err)),
            Err((ProbeOutcome::NonTlsResponse, err)) => {
                return Err((FailureStage::TlsHandshake, err));
            }
            Err((ProbeOutcome::TlsResetOrStall, err)) => last = (FailureStage::TlsHandshake, err),
        }
    }
    Err(last)
}

async fn probe_https_ordered(
    host: &str,
    port: u16,
    client_hello: &[u8],
    budget: FallbackBudget,
    deadline: Instant,
    started_epoch: u64,
) -> std::result::Result<EstablishedHttpsTunnel, (FailureStage, anyhow::Error)> {
    let sys = dns::resolve_system(host, port, budget).await;
    if current_epoch() != started_epoch {
        return Err((FailureStage::Cancelled, anyhow!("cancelled")));
    }

    let mut tried_sys_ips = Vec::new();
    let mut first_failure = FailureStage::Dns;
    let mut last_err = anyhow!("could not reach Discord");

    if !sys.usable.is_empty() {
        for addr in sys.usable.iter().copied().take(2) {
            tried_sys_ips.push(addr.ip());
            match probe_https_profiles(
                addr,
                client_hello,
                Strategy::SYSTEM,
                budget,
                deadline,
                started_epoch,
            )
            .await
            {
                Ok(tunnel) => {
                    record_last_https(host, true, tried_sys_ips);
                    return Ok(tunnel);
                }
                Err((FailureStage::Cancelled, err)) => return Err((FailureStage::Cancelled, err)),
                Err((stage, err)) => {
                    first_failure = stage;
                    last_err = err;
                }
            }
        }
    } else {
        first_failure = FailureStage::Dns;
        last_err = anyhow!(
            "{}",
            sys.error
                .unwrap_or_else(|| "system DNS returned no usable Discord address".to_owned())
        );
    }

    // Only consult encrypted DNS after the system addresses fail.
    if current_epoch() != started_epoch {
        return Err((FailureStage::Cancelled, anyhow!("cancelled")));
    }
    let doh_addrs = match dns::resolve_doh(host, port, budget, deadline).await {
        Ok((addrs, _)) if !addrs.is_empty() => addrs,
        Ok(_) => {
            record_stage(Stage::Dns, StageStatus::Failed(FailureStage::Dns));
            return Err((
                FailureStage::Dns,
                anyhow!("encrypted DNS returned no usable addresses"),
            ));
        }
        Err(err) => {
            record_stage(Stage::Dns, StageStatus::Failed(FailureStage::Dns));
            return Err((
                if sys.usable.is_empty() {
                    FailureStage::Dns
                } else {
                    first_failure
                },
                err,
            ));
        }
    };

    // Prioritize DoH IPs that differ from already-failed system DNS IPs.
    let mut fresh_doh: Vec<SocketAddr> = doh_addrs
        .iter()
        .copied()
        .filter(|a| !tried_sys_ips.contains(&a.ip()))
        .collect();
    if fresh_doh.is_empty() {
        fresh_doh = doh_addrs;
    }

    let mut doh_tried = Vec::new();
    for addr in fresh_doh.iter().copied().take(2) {
        doh_tried.push(addr.ip());
        match probe_https_profiles(
            addr,
            client_hello,
            Strategy::DOH,
            budget,
            deadline,
            started_epoch,
        )
        .await
        {
            Ok(tunnel) => {
                record_last_https(host, false, doh_tried);
                return Ok(tunnel);
            }
            Err((FailureStage::Cancelled, err)) => return Err((FailureStage::Cancelled, err)),
            Err((stage, err)) => {
                first_failure = stage;
                last_err = err;
            }
        }
    }

    Err((first_failure, last_err))
}

fn record_last_https(host: &str, used_system_dns: bool, tried_ips: Vec<IpAddr>) {
    with_engine(|state| {
        if state.last_https.len() >= MAX_STRATEGY_ENTRIES {
            state.last_https.clear();
        }
        state.last_https.insert(
            host.to_owned(),
            LastHttpsAttempt {
                used_system_dns,
                tried_ips,
                at: Instant::now(),
            },
        );
    });
}

/// Inspects a failed `reqwest` connect/TLS error for an eligible Discord host.
/// If the error happened during TLS handshake (zero HTTP bytes transmitted)
/// against a System-DNS IP (such as a poisoned public ISP block-page IP
/// serving a mismatched certificate) AND validated DoH resolves to a DIFFERENT
/// IP, promotes the host to DoH and returns `true` so the caller can perform
/// ONE safe retry without relaxing TLS certificate checks.
pub async fn maybe_recover_https_cert_via_doh(url: &url::Url, error: &reqwest::Error) -> bool {
    if !bypass_mode().is_auto() || crate::net::proxy().is_some() {
        return false;
    }
    if !policy::is_eligible_https_url(url) {
        return false;
    }
    let Some(host) = url.host_str().and_then(policy::normalize_dns_host) else {
        return false;
    };
    let port = url.port_or_known_default().unwrap_or(443);
    let stage = policy::stage_for_host(&host);

    let is_cert = error_looks_like_cert(error);
    if !error.is_connect() && !is_cert {
        return false;
    }

    let last = with_engine(|state| state.last_https.get(&host).cloned());
    let Some(last) = last else {
        if is_cert {
            record_stage(stage, StageStatus::Failed(FailureStage::Certificate));
        }
        return false;
    };
    if !last.used_system_dns || last.at.elapsed() > Duration::from_secs(15) {
        if is_cert {
            record_stage(stage, StageStatus::Failed(FailureStage::Certificate));
        }
        return false;
    }

    let budget = policy::current_budget();
    let deadline = Instant::now() + budget.doh_timeout;
    let Ok((doh_addrs, _)) = dns::resolve_doh(&host, port, budget, deadline).await else {
        if is_cert {
            record_stage(stage, StageStatus::Failed(FailureStage::Certificate));
        }
        return false;
    };

    let has_different_ip = doh_addrs
        .iter()
        .any(|addr| !last.tried_ips.contains(&addr.ip()));
    if !has_different_ip {
        // Authoritative IP itself presented an invalid certificate: NEVER retry or bypass!
        if is_cert {
            record_stage(stage, StageStatus::Failed(FailureStage::Certificate));
        }
        return false;
    }

    // System DNS pointed to a different IP (e.g. ISP block-page server) than DoH.
    // Switch this host to DoH so the single retry validates the real server's cert strictly.
    store_strategy(&host, TransportKind::Https, Strategy::DohDirect);
    record_last_https(&host, false, doh_addrs.iter().map(SocketAddr::ip).collect());
    true
}

fn error_looks_like_cert(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if e.downcast_ref::<rustls::Error>()
            .is_some_and(|re| matches!(re, rustls::Error::InvalidCertificate(_)))
        {
            return true;
        }
        let msg = e.to_string().to_ascii_lowercase();
        if msg.contains("certificate")
            || msg.contains("unknown issuer")
            || msg.contains("not valid for name")
        {
            return true;
        }
        cur = e.source();
    }
    false
}

/// Opens an in-process authenticated TLS stream for WebSockets (Gateway,
/// Remote Auth QR login, Voice & Go Live RTC) using the unified strategy
/// engine (Direct -> DirectTlsFragment -> DohDirect -> DohTlsFragment).
///
/// Full `rustls` certificate validation and hostname SNI are always enforced.
pub async fn connect_websocket_tls(
    host: &str,
    port: u16,
    tls: &Arc<rustls::ClientConfig>,
) -> Result<(TlsStream<tls_frag::FragmentingTcpStream>, Strategy)> {
    let normalized = policy::normalize_dns_host(host).context("invalid WebSocket host")?;
    let budget = policy::current_budget();
    let deadline = Instant::now() + budget.total_budget;
    let stage = policy::stage_for_host(&normalized);
    let started_epoch = current_epoch();

    // Fast path: cached strategy for `(host, WebSocket)`.
    if let Some(strategy) = cached_strategy(&normalized, TransportKind::WebSocket) {
        if current_epoch() != started_epoch {
            record_stage(stage, StageStatus::Failed(FailureStage::Cancelled));
            bail!("WebSocket connection attempt cancelled");
        }
        match try_ws_strategy(&normalized, port, tls, strategy, budget, deadline).await {
            Ok(stream) => {
                record_success_metrics(stage, strategy);
                return Ok((stream, strategy));
            }
            Err((FailureStage::Certificate, err)) if !strategy.uses_doh() => {
                // Fall through to re-probe with DoH in case system DNS was poisoned.
                tracing::debug!(host = %normalized, %err, "cached system-DNS WebSocket cert error; checking DoH");
                note_cached_strategy_failure(&normalized, TransportKind::WebSocket);
            }
            Err((FailureStage::Certificate, err)) => {
                record_stage(stage, StageStatus::Failed(FailureStage::Certificate));
                return Err(err);
            }
            Err((_, err)) => {
                tracing::debug!(host = %normalized, ?strategy, %err, "cached WebSocket strategy failed; re-probing");
                note_cached_strategy_failure(&normalized, TransportKind::WebSocket);
                if strategy.uses_doh() {
                    dns::clear_cache();
                }
            }
        }
    }

    let lock = probe_lock_for(&normalized, TransportKind::WebSocket);
    let remaining = deadline.saturating_duration_since(Instant::now());
    let _guard = timeout(remaining, lock.lock())
        .await
        .context("timed out waiting on coalesced WebSocket probe")?;

    if current_epoch() != started_epoch {
        record_stage(stage, StageStatus::Failed(FailureStage::Cancelled));
        bail!("WebSocket connection attempt cancelled");
    }

    if let Some(strategy) = cached_strategy(&normalized, TransportKind::WebSocket)
        && let Ok(stream) =
            try_ws_strategy(&normalized, port, tls, strategy, budget, deadline).await
    {
        record_success_metrics(stage, strategy);
        return Ok((stream, strategy));
    }

    match probe_ws_ordered(&normalized, port, tls, budget, deadline, started_epoch).await {
        Ok((stream, strategy)) => {
            store_strategy(&normalized, TransportKind::WebSocket, strategy);
            record_success_metrics(stage, strategy);
            Ok((stream, strategy))
        }
        Err((failure, err)) => {
            record_stage(stage, StageStatus::Failed(failure));
            Err(err)
        }
    }
}

async fn connect_ws_single_addr(
    host: &str,
    addr: SocketAddr,
    tls: &Arc<rustls::ClientConfig>,
    strategy: Strategy,
    budget: FallbackBudget,
    deadline: Instant,
) -> std::result::Result<TlsStream<tls_frag::FragmentingTcpStream>, (FailureStage, anyhow::Error)> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err((FailureStage::Tcp, anyhow!("fallback budget exhausted")));
    }

    let connect_limit = budget.tcp_connect_timeout.min(remaining);
    let tcp = match timeout(connect_limit, TcpStream::connect(addr)).await {
        Ok(Ok(tcp)) => tcp,
        Ok(Err(err)) => return Err((FailureStage::Tcp, err.into())),
        Err(_) => return Err((FailureStage::Tcp, anyhow!("TCP connect timed out"))),
    };
    let _ = tcp.set_nodelay(true);

    let server_name = rustls::pki_types::ServerName::try_from(host.to_owned()).map_err(|_| {
        (
            FailureStage::TlsHandshake,
            anyhow!("invalid TLS server name"),
        )
    })?;
    let wrapped = if let Some(split) = strategy.split() {
        tls_frag::FragmentingTcpStream::new(tcp, budget.fragment_delay, split)
    } else {
        tls_frag::FragmentingTcpStream::new_passthrough(tcp)
    };

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err((
            FailureStage::TlsHandshake,
            anyhow!("fallback budget exhausted before TLS handshake"),
        ));
    }
    let tls_limit = budget.tls_probe_timeout.min(remaining);
    let connector = tokio_rustls::TlsConnector::from(tls.clone());
    match timeout(tls_limit, connector.connect(server_name, wrapped)).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(err)) => {
            let stage = if error_looks_like_cert(&err) {
                FailureStage::Certificate
            } else {
                FailureStage::TlsHandshake
            };
            Err((stage, err.into()))
        }
        Err(_) => Err((
            FailureStage::TlsHandshake,
            anyhow!("TLS handshake timed out"),
        )),
    }
}

async fn try_ws_strategy(
    host: &str,
    port: u16,
    tls: &Arc<rustls::ClientConfig>,
    strategy: Strategy,
    budget: FallbackBudget,
    deadline: Instant,
) -> std::result::Result<TlsStream<tls_frag::FragmentingTcpStream>, (FailureStage, anyhow::Error)> {
    let addrs = if strategy.uses_doh() {
        match dns::resolve_doh(host, port, budget, deadline).await {
            Ok((addrs, _)) if !addrs.is_empty() => addrs,
            Ok(_) => {
                return Err((
                    FailureStage::Dns,
                    anyhow!("DoH returned no usable addresses"),
                ));
            }
            Err(err) => return Err((FailureStage::Dns, err)),
        }
    } else {
        let sys = dns::resolve_system(host, port, budget).await;
        if sys.usable.is_empty() {
            return Err((
                FailureStage::Dns,
                anyhow!(
                    "{}",
                    sys.error
                        .unwrap_or_else(|| "system DNS returned no usable addresses".to_owned())
                ),
            ));
        }
        sys.usable
    };

    let mut last = (FailureStage::Tcp, anyhow!("no addresses available"));
    for addr in addrs.into_iter().take(2) {
        match connect_ws_single_addr(host, addr, tls, strategy, budget, deadline).await {
            Ok(stream) => return Ok(stream),
            Err(err) => last = err,
        }
    }
    Err(last)
}

async fn probe_ws_profiles(
    host: &str,
    addr: SocketAddr,
    tls: &Arc<rustls::ClientConfig>,
    profiles: [Strategy; 3],
    budget: FallbackBudget,
    deadline: Instant,
    started_epoch: u64,
) -> std::result::Result<
    (TlsStream<tls_frag::FragmentingTcpStream>, Strategy),
    (FailureStage, anyhow::Error),
> {
    let mut last = (FailureStage::TlsHandshake, anyhow!("TLS attempt timed out"));
    for strategy in profiles {
        if current_epoch() != started_epoch {
            return Err((FailureStage::Cancelled, anyhow!("cancelled")));
        }
        let limit = strategy.probe_deadline(deadline);
        match connect_ws_single_addr(host, addr, tls, strategy, budget, limit).await {
            Ok(stream) => return Ok((stream, strategy)),
            Err((FailureStage::TlsHandshake, err)) => last = (FailureStage::TlsHandshake, err),
            Err(other) => return Err(other),
        }
    }
    Err(last)
}

async fn probe_ws_ordered(
    host: &str,
    port: u16,
    tls: &Arc<rustls::ClientConfig>,
    budget: FallbackBudget,
    deadline: Instant,
    started_epoch: u64,
) -> std::result::Result<
    (TlsStream<tls_frag::FragmentingTcpStream>, Strategy),
    (FailureStage, anyhow::Error),
> {
    let sys = dns::resolve_system(host, port, budget).await;
    if current_epoch() != started_epoch {
        return Err((FailureStage::Cancelled, anyhow!("cancelled")));
    }

    let mut tried_sys_ips = Vec::new();
    let mut saw_sys_cert_err = false;
    let mut first_failure = FailureStage::Dns;
    let mut last_err = anyhow!("could not reach Discord");

    if !sys.usable.is_empty() {
        for addr in sys.usable.iter().copied().take(2) {
            tried_sys_ips.push(addr.ip());
            match probe_ws_profiles(
                host,
                addr,
                tls,
                Strategy::SYSTEM,
                budget,
                deadline,
                started_epoch,
            )
            .await
            {
                Ok(connected) => return Ok(connected),
                Err((FailureStage::Cancelled, err)) => return Err((FailureStage::Cancelled, err)),
                Err((stage, err)) => {
                    saw_sys_cert_err |= stage == FailureStage::Certificate;
                    first_failure = stage;
                    last_err = err;
                }
            }
        }
    } else {
        first_failure = FailureStage::Dns;
        last_err = anyhow!(
            "{}",
            sys.error
                .unwrap_or_else(|| "system DNS returned no usable address".to_owned())
        );
    }

    // Only consult encrypted DNS after the system addresses fail.
    if current_epoch() != started_epoch {
        return Err((FailureStage::Cancelled, anyhow!("cancelled")));
    }
    let doh_addrs = match dns::resolve_doh(host, port, budget, deadline).await {
        Ok((addrs, _)) if !addrs.is_empty() => addrs,
        Ok(_) => {
            if saw_sys_cert_err {
                return Err((FailureStage::Certificate, last_err));
            }
            record_stage(Stage::Dns, StageStatus::Failed(FailureStage::Dns));
            return Err((
                FailureStage::Dns,
                anyhow!("encrypted DNS returned no usable addresses"),
            ));
        }
        Err(err) => {
            if saw_sys_cert_err {
                return Err((FailureStage::Certificate, last_err));
            }
            record_stage(Stage::Dns, StageStatus::Failed(FailureStage::Dns));
            return Err((
                if sys.usable.is_empty() {
                    FailureStage::Dns
                } else {
                    first_failure
                },
                err,
            ));
        }
    };

    let fresh_doh: Vec<SocketAddr> = doh_addrs
        .iter()
        .copied()
        .filter(|a| !tried_sys_ips.contains(&a.ip()))
        .collect();

    // If system DNS hit a certificate error and DoH returned ONLY the same IP(s),
    // the authoritative server itself presented a bad certificate: reject immediately.
    if saw_sys_cert_err && fresh_doh.is_empty() {
        return Err((FailureStage::Certificate, last_err));
    }

    let candidates = if fresh_doh.is_empty() {
        doh_addrs
    } else {
        fresh_doh
    };

    for addr in candidates.iter().copied().take(2) {
        match probe_ws_profiles(
            host,
            addr,
            tls,
            Strategy::DOH,
            budget,
            deadline,
            started_epoch,
        )
        .await
        {
            Ok(connected) => return Ok(connected),
            Err((FailureStage::Cancelled, err)) => return Err((FailureStage::Cancelled, err)),
            Err((FailureStage::Certificate, err)) => return Err((FailureStage::Certificate, err)),
            Err((stage, err)) => {
                first_failure = stage;
                last_err = err;
            }
        }
    }

    Err((first_failure, last_err))
}
