//! Google Colab CPU overflow backend: OAuth2 refresh, Tunnel API client, and durable
//! owned-runtime state.
//!
//! Design invariants:
//! - **Unknown is not empty:** any auth error, non-2xx response, invalid JSON, or mismatch
//!   between `/tun/m/assignments` and `/tun/m/ccu-info` returns `Err` so reconciliation fails
//!   closed without launching or draining.
//! - **Zero retries on `assign`:** HTTP 503 or 412 returns [`ColabError::Throttled`] at once so
//!   the controller trips its circuit-breaker cooldown instead of hammering Google's allocator.
//! - **Foreign sessions untouched:** only endpoints recorded in our durable `0600` state file
//!   (keyed by controller `instance`) can receive workers or be unassigned. Personal Colab
//!   browser sessions are counted for observability and never modified.
//! - **Credentials stay on host:** the `authorized_user` OAuth2 refresh token is read from a
//!   root-only `0400`/`0600` file and never written to worker units or Colab VMs. Only the
//!   short-lived runtime proxy token and single-use GitHub JIT token reach worker units.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::Mutex;

use crate::config::{ColabConfig, Pool};
use crate::model::{ColabShape, Secret, Unit, UnitState};
use crate::security::read_root_secret;

const XSSI_PREFIX_LF: &str = ")]}'\n";
const XSSI_PREFIX_CRLF: &str = ")]}'\r\n";
const COLAB_CLIENT_AGENT: &str = "colab-cli";

#[derive(Debug, Error)]
pub enum ColabError {
    #[error("colab authentication failed: {0}")]
    Auth(String),
    #[error("colab allocation throttled (HTTP {0}): {1}")]
    Throttled(u16, String),
    #[error("colab unavailable: {0}")]
    Unavailable(String),
}

/// Snapshot of Colab account & owned-runtime state passed into pure reconciliation.
#[derive(Debug, Clone, PartialEq)]
pub struct ColabSnapshot {
    pub balance: f64,
    pub consumption_rate_hourly: f64,
    pub total_remote_assignments: u32,
    pub foreign_assignments: u32,
    pub owned_runtimes: Vec<OwnedRuntimeInfo>,
    /// Persisted provider cooldown deadline (Unix seconds), surviving controller restarts.
    pub throttled_until: Option<u64>,
}

/// One Colab runtime owned by this controller instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedRuntimeInfo {
    pub endpoint: String,
    pub pool: String,
    pub shape: ColabShape,
    pub created_at: u64,
    pub last_active_at: u64,
    pub live_workers: u32,
    pub max_workers: u32,
}

/// Short-lived connection lease handed to a single disposable `rp-c-*` worker unit.
#[derive(Debug, Clone)]
pub struct ColabWorkerLease {
    pub endpoint: String,
    pub proxy_url: String,
    pub proxy_token: Secret,
    pub unix_user: String,
    pub runner_version: String,
}

/// OAuth2 `authorized_user` credentials (never serialized or logged).
#[derive(Clone)]
pub struct AuthorizedUserCreds {
    client_id: String,
    client_secret: Secret,
    refresh_token: Secret,
}

impl std::fmt::Debug for AuthorizedUserCreds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorizedUserCreds")
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .finish()
    }
}

#[derive(Deserialize)]
struct RawAuthorizedUser {
    #[serde(rename = "type", default)]
    cred_type: Option<String>,
    client_id: String,
    client_secret: String,
    refresh_token: String,
}

impl AuthorizedUserCreds {
    pub fn from_json(text: &str) -> Result<Self> {
        let raw: RawAuthorizedUser = serde_json::from_str(text).context("parsing Colab credentials JSON")?;
        if let Some(t) = &raw.cred_type {
            if t != "authorized_user" {
                bail!("Colab credentials type must be \"authorized_user\", got {t:?}");
            }
        }
        if raw.client_id.trim().is_empty() || raw.client_secret.trim().is_empty() || raw.refresh_token.trim().is_empty()
        {
            bail!("Colab credentials JSON must contain non-empty client_id, client_secret, and refresh_token");
        }
        Ok(AuthorizedUserCreds {
            client_id: raw.client_id,
            client_secret: Secret::new(raw.client_secret),
            refresh_token: Secret::new(raw.refresh_token),
        })
    }

    pub fn load_root_file(path: &Path) -> Result<Self> {
        let raw = read_root_secret(path)?;
        Self::from_json(&raw)
    }
}

#[derive(Clone)]
struct CachedAccessToken {
    token: Secret,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
pub struct RemoteAssignment {
    pub endpoint: String,
    pub shape: ColabShape,
    pub accelerator: String,
    pub proxy_url: String,
    pub proxy_token: Secret,
    pub token_expires_in_seconds: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CcuInfo {
    pub current_balance: f64,
    pub consumption_rate_hourly: f64,
    pub assignments_count: u32,
}

#[derive(Debug, Clone)]
pub struct AssignedRuntime {
    pub endpoint: String,
    pub proxy_url: String,
    pub proxy_token: Secret,
    pub token_expires_in_seconds: u64,
}

impl AssignedRuntime {
    fn new(endpoint: String, proxy: RuntimeProxyInfoWire) -> Result<AssignedRuntime, ColabError> {
        if !valid_endpoint(&endpoint) {
            return Err(ColabError::Unavailable(format!("invalid Colab endpoint {endpoint:?}")));
        }
        Ok(AssignedRuntime {
            endpoint,
            proxy_url: proxy.url,
            proxy_token: Secret::new(proxy.token),
            token_expires_in_seconds: proxy.token_expires_in_seconds,
        })
    }
}

/// What to ask Colab for. `gpu` is Colab's accelerator name, `None` for a CPU runtime.
#[derive(Debug, Clone, Copy)]
pub struct RuntimeSpec<'a> {
    pub gpu: Option<&'a str>,
    pub shape: ColabShape,
}

#[derive(Deserialize)]
struct OAuthTokenResponse {
    access_token: String,
    #[serde(default = "default_expires_in")]
    expires_in: u64,
}

fn default_expires_in() -> u64 {
    3600
}

#[derive(Deserialize)]
struct RuntimeProxyInfoWire {
    token: String,
    #[serde(rename = "tokenExpiresInSeconds", default = "default_expires_in")]
    token_expires_in_seconds: u64,
    url: String,
}

#[derive(Deserialize)]
struct ListedAssignmentWire {
    #[serde(default)]
    accelerator: String,
    endpoint: String,
    #[serde(rename = "machineShape", default)]
    machine_shape: u32,
    #[serde(rename = "runtimeProxyInfo")]
    runtime_proxy_info: RuntimeProxyInfoWire,
}

#[derive(Deserialize)]
struct ListedAssignmentsWire {
    assignments: Vec<ListedAssignmentWire>,
}

#[derive(Deserialize)]
struct CcuInfoWire {
    #[serde(rename = "currentBalance")]
    current_balance: f64,
    #[serde(rename = "consumptionRateHourly")]
    consumption_rate_hourly: f64,
    #[serde(rename = "assignmentsCount")]
    assignments_count: u32,
}

#[derive(Deserialize)]
struct GetAssignWire {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    endpoint: Option<String>,
    #[serde(rename = "runtimeProxyInfo", default)]
    runtime_proxy_info: Option<RuntimeProxyInfoWire>,
}

#[derive(Deserialize)]
struct PostAssignWire {
    endpoint: String,
    #[serde(rename = "runtimeProxyInfo")]
    runtime_proxy_info: RuntimeProxyInfoWire,
}

#[derive(Deserialize)]
struct GetUnassignWire {
    token: String,
}

pub fn strip_xssi(body: &str) -> &str {
    body.strip_prefix(XSSI_PREFIX_LF).or_else(|| body.strip_prefix(XSSI_PREFIX_CRLF)).unwrap_or(body)
}

fn url_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn url_encode_form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", url_encode_component(k), url_encode_component(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Generates a random RFC 4122 v4 UUID encoded in Colab's 44-char web-safe `nbh` format
/// (`xxxxxxxx_xxxx_4xxx_yxxx_xxxxxxxxxxxx........`).
pub fn make_nbh() -> String {
    use rand::RngCore;
    let mut b = [0u8; 16];
    rand::rng().fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // RFC 4122 variant
    format!(
        "{:02x}{:02x}{:02x}{:02x}_{:02x}{:02x}_{:02x}{:02x}_{:02x}{:02x}_{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}........",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn valid_endpoint(ep: &str) -> bool {
    !ep.is_empty()
        && ep.len() <= 128
        && !ep.contains("..")
        && ep.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

fn truncate_snippet(s: &str, max: usize) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= max { trimmed.to_string() } else { format!("{}...", &trimmed[..max]) }
}

/// Direct HTTP client for Google Colab's Tunnel API (`/tun/m/*`) + OAuth2 refresh.
pub struct ColabClient {
    http: reqwest::Client,
    domain: String,
    token_url: String,
    creds: AuthorizedUserCreds,
    token_cache: Mutex<Option<CachedAccessToken>>,
}

impl ColabClient {
    pub fn new(domain: &str, token_url: &str, creds: AuthorizedUserCreds) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("runnerpoold/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(45))
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(ColabClient {
            http,
            domain: domain.trim_end_matches('/').to_string(),
            token_url: token_url.to_string(),
            creds,
            token_cache: Mutex::new(None),
        })
    }

    pub async fn access_token(&self) -> Result<Secret, ColabError> {
        let mut cache = self.token_cache.lock().await;
        if let Some(cached) = cache.as_ref() {
            if cached.expires_at > Instant::now() + Duration::from_secs(120) {
                return Ok(cached.token.clone());
            }
        }
        let body = url_encode_form(&[
            ("grant_type", "refresh_token"),
            ("client_id", &self.creds.client_id),
            ("client_secret", self.creds.client_secret.expose()),
            ("refresh_token", self.creds.refresh_token.expose()),
        ]);
        let resp = self
            .http
            .post(&self.token_url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Accept", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| ColabError::Auth(format!("OAuth2 refresh request failed: {e}")))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| ColabError::Auth(format!("reading OAuth2 response: {e}")))?;
        if !status.is_success() {
            return Err(ColabError::Auth(format!("OAuth2 refresh HTTP {status}: {}", truncate_snippet(&text, 160))));
        }
        let parsed: OAuthTokenResponse =
            serde_json::from_str(&text).map_err(|e| ColabError::Auth(format!("parsing OAuth2 response: {e}")))?;
        if parsed.access_token.is_empty() {
            return Err(ColabError::Auth("OAuth2 refresh returned empty access_token".into()));
        }
        let token = Secret::new(parsed.access_token);
        let ttl = parsed.expires_in.max(60);
        *cache =
            Some(CachedAccessToken { token: token.clone(), expires_at: Instant::now() + Duration::from_secs(ttl) });
        Ok(token)
    }

    async fn send_tunnel(
        &self,
        method: reqwest::Method,
        url: &str,
        xsrf: Option<&str>,
    ) -> Result<(StatusCode, String), ColabError> {
        let token = self.access_token().await?;
        let mut req = self
            .http
            .request(method.clone(), url)
            .bearer_auth(token.expose())
            .header("Accept", "application/json")
            .header("X-Colab-Client-Agent", COLAB_CLIENT_AGENT);
        if let Some(xsrf_tok) = xsrf {
            req = req.header("X-Goog-Colab-Token", xsrf_tok);
        }
        if method == reqwest::Method::POST {
            // Google frontend edges can reject empty-body POSTs with 411 Length Required.
            req = req.header("Content-Type", "application/json").body("{}");
        }
        let resp = req.send().await.map_err(|e| ColabError::Unavailable(format!("{method} {url}: {e}")))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| ColabError::Unavailable(format!("reading {url}: {e}")))?;
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            // Invalidate cached access token in case it was revoked early.
            *self.token_cache.lock().await = None;
            return Err(ColabError::Auth(format!("{method} {url}: HTTP {status}")));
        }
        Ok((status, text))
    }

    pub async fn list_assignments(&self) -> Result<Vec<RemoteAssignment>, ColabError> {
        let url = format!("{}/tun/m/assignments?authuser=0", self.domain);
        let (status, text) = self.send_tunnel(reqwest::Method::GET, &url, None).await?;
        if !status.is_success() {
            return Err(ColabError::Unavailable(format!(
                "GET /tun/m/assignments HTTP {status}: {}",
                truncate_snippet(&text, 160)
            )));
        }
        let wire: ListedAssignmentsWire = serde_json::from_str(strip_xssi(&text))
            .map_err(|e| ColabError::Unavailable(format!("parsing /tun/m/assignments: {e}")))?;
        Ok(wire
            .assignments
            .into_iter()
            .map(|a| RemoteAssignment {
                endpoint: a.endpoint,
                shape: ColabShape::from_machine_shape(a.machine_shape),
                accelerator: a.accelerator,
                proxy_url: a.runtime_proxy_info.url,
                proxy_token: Secret::new(a.runtime_proxy_info.token),
                token_expires_in_seconds: a.runtime_proxy_info.token_expires_in_seconds,
            })
            .collect())
    }

    pub async fn ccu_info(&self) -> Result<CcuInfo, ColabError> {
        let url = format!("{}/tun/m/ccu-info?authuser=0", self.domain);
        let (status, text) = self.send_tunnel(reqwest::Method::GET, &url, None).await?;
        if !status.is_success() {
            return Err(ColabError::Unavailable(format!(
                "GET /tun/m/ccu-info HTTP {status}: {}",
                truncate_snippet(&text, 160)
            )));
        }
        let wire: CcuInfoWire = serde_json::from_str(strip_xssi(&text))
            .map_err(|e| ColabError::Unavailable(format!("parsing /tun/m/ccu-info: {e}")))?;
        if !wire.current_balance.is_finite() || !wire.consumption_rate_hourly.is_finite() {
            return Err(ColabError::Unavailable("non-finite CCU balance or rate".into()));
        }
        Ok(CcuInfo {
            current_balance: wire.current_balance,
            consumption_rate_hourly: wire.consumption_rate_hourly,
            assignments_count: wire.assignments_count,
        })
    }

    /// Requests one new CPU runtime with **zero retries**. HTTP 503 or 412 returns
    /// [`ColabError::Throttled`] so the caller trips its cooldown circuit breaker.
    pub async fn assign(&self, shape: ColabShape) -> Result<AssignedRuntime, ColabError> {
        self.assign_runtime(&make_nbh(), RuntimeSpec { gpu: None, shape }).await
    }

    fn assign_url(&self, nbh: &str, spec: RuntimeSpec<'_>) -> String {
        let (variant, accelerator) = spec.gpu.map_or(("DEFAULT", "NONE"), |gpu| ("GPU", gpu));
        let shape = if spec.shape == ColabShape::HighMem { "&shape=hm" } else { "" };
        format!("{}/tun/m/assign?nbh={nbh}&variant={variant}&accelerator={accelerator}{shape}&authuser=0", self.domain)
    }

    /// The runtime already assigned to notebook id `nbh`, or else the XSRF token to request one.
    async fn lookup(&self, url: &str) -> Result<Result<AssignedRuntime, String>, ColabError> {
        let (status, text) = self.send_tunnel(reqwest::Method::GET, url, None).await?;
        if matches!(status, StatusCode::SERVICE_UNAVAILABLE | StatusCode::PRECONDITION_FAILED) {
            return Err(ColabError::Throttled(status.as_u16(), truncate_snippet(&text, 160)));
        }
        if !status.is_success() {
            return Err(ColabError::Unavailable(format!(
                "GET /tun/m/assign HTTP {status}: {}",
                truncate_snippet(&text, 160)
            )));
        }
        let wire: GetAssignWire = serde_json::from_str(strip_xssi(&text))
            .map_err(|e| ColabError::Unavailable(format!("parsing GET /tun/m/assign: {e}")))?;
        if let (Some(endpoint), Some(proxy)) = (wire.endpoint, wire.runtime_proxy_info) {
            return AssignedRuntime::new(endpoint, proxy).map(Ok);
        }
        wire.token.filter(|t| !t.is_empty()).map(Err).ok_or_else(|| {
            ColabError::Unavailable("GET /tun/m/assign returned neither assignment nor XSRF token".into())
        })
    }

    /// The runtime assigned to notebook id `nbh`, if there is one. Never allocates.
    pub async fn find_runtime(&self, nbh: &str, spec: RuntimeSpec<'_>) -> Result<Option<AssignedRuntime>, ColabError> {
        Ok(self.lookup(&self.assign_url(nbh, spec)).await?.ok())
    }

    /// Requests a runtime for notebook id `nbh`, with zero retries like [`Self::assign`].
    pub async fn assign_runtime(&self, nbh: &str, spec: RuntimeSpec<'_>) -> Result<AssignedRuntime, ColabError> {
        let url = self.assign_url(nbh, spec);
        let xsrf = match self.lookup(&url).await? {
            Ok(existing) => return Ok(existing),
            Err(xsrf) => xsrf,
        };
        let (post_status, post_text) = self.send_tunnel(reqwest::Method::POST, &url, Some(&xsrf)).await?;
        if matches!(post_status, StatusCode::SERVICE_UNAVAILABLE | StatusCode::PRECONDITION_FAILED) {
            return Err(ColabError::Throttled(post_status.as_u16(), truncate_snippet(&post_text, 160)));
        }
        if !post_status.is_success() {
            return Err(ColabError::Unavailable(format!(
                "POST /tun/m/assign HTTP {post_status}: {}",
                truncate_snippet(&post_text, 160)
            )));
        }
        let wire: PostAssignWire = serde_json::from_str(strip_xssi(&post_text))
            .map_err(|e| ColabError::Unavailable(format!("parsing POST /tun/m/assign: {e}")))?;
        AssignedRuntime::new(wire.endpoint, wire.runtime_proxy_info)
    }

    /// Terminates one Colab runtime by endpoint. Treating HTTP 404 as already unassigned
    /// makes drain idempotent after external expiry.
    pub async fn unassign(&self, endpoint: &str) -> Result<(), ColabError> {
        if !valid_endpoint(endpoint) {
            return Err(ColabError::Unavailable(format!("refusing to unassign invalid endpoint {endpoint:?}")));
        }
        let url = format!("{}/tun/m/unassign/{endpoint}?authuser=0", self.domain);
        let (get_status, get_text) = self.send_tunnel(reqwest::Method::GET, &url, None).await?;
        if get_status == StatusCode::NOT_FOUND {
            return Ok(());
        }
        if !get_status.is_success() {
            return Err(ColabError::Unavailable(format!(
                "GET /tun/m/unassign/{endpoint} HTTP {get_status}: {}",
                truncate_snippet(&get_text, 160)
            )));
        }
        let xsrf: GetUnassignWire = serde_json::from_str(strip_xssi(&get_text))
            .map_err(|e| ColabError::Unavailable(format!("parsing GET /tun/m/unassign: {e}")))?;
        let (post_status, post_text) = self.send_tunnel(reqwest::Method::POST, &url, Some(&xsrf.token)).await?;
        if post_status == StatusCode::NOT_FOUND || post_status.is_success() {
            return Ok(());
        }
        Err(ColabError::Unavailable(format!(
            "POST /tun/m/unassign/{endpoint} HTTP {post_status}: {}",
            truncate_snippet(&post_text, 160)
        )))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedState {
    instance: String,
    next_uid_seq: u64,
    runtimes: Vec<PersistedRuntime>,
    #[serde(default)]
    throttled_until: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedRuntime {
    endpoint: String,
    pool: String,
    #[serde(default)]
    repo: String,
    shape: ColabShape,
    created_at: u64,
    last_active_at: u64,
    max_workers: u32,
    workers: Vec<String>,
    #[serde(default, alias = "jobs_served")]
    workers_provisioned: u32,
    #[serde(default)]
    active_s: u64,
    #[serde(default)]
    busy_since: Option<u64>,
    #[serde(default)]
    worker_started_at: HashMap<String, u64>,
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn log_runtime_released(rt: &PersistedRuntime, now: u64, reason: &str) {
    let total_s = if rt.created_at > 0 { now.saturating_sub(rt.created_at) } else { 0 };
    let mut active_s = rt.active_s;
    if let Some(bs) = rt.busy_since {
        active_s = active_s.saturating_add(now.saturating_sub(bs));
    }
    if total_s > 0 {
        active_s = active_s.min(total_s);
    }
    let idle_s = total_s.saturating_sub(active_s);
    let rate = rt.shape.hourly_rate_ccu();
    let calc_ccu = (total_s as f64 / 3600.0) * rate;
    let active_ccu = (active_s as f64 / 3600.0) * rate;
    let idle_ccu = (idle_s as f64 / 3600.0) * rate;
    tracing::info!(
        target: "runnerpoold::usage",
        event = "runtime_released",
        endpoint = %rt.endpoint,
        pool = %rt.pool,
        repo = %rt.repo,
        shape = rt.shape.as_str(),
        rate_ccu_hr = format!("{rate:.4}"),
        total_s,
        active_s,
        idle_s,
        workers = rt.workers_provisioned,
        calc_ccu = format!("{calc_ccu:.6}"),
        active_ccu = format!("{active_ccu:.6}"),
        idle_ccu = format!("{idle_ccu:.6}"),
        reason,
        "colab_usage"
    );
}

#[derive(Clone)]
struct CachedProxy {
    url: String,
    token: Secret,
}

#[derive(Default)]
struct ManagerInner {
    proxies: HashMap<String, CachedProxy>,
    /// Endpoints allocated by this process whose post-assign state persistence AND
    /// immediate rollback `unassign` both failed. Kept in memory so subsequent passes retry
    /// cleanup (and persist once disk recovers) without ever touching foreign sessions.
    untracked_orphans: Vec<PersistedRuntime>,
}

/// Manages owned Colab runtimes across controller ticks and restarts:
/// - Durable `0600` state file (`state_file`) records owned endpoints & worker bindings
///   (proxy tokens stay in memory only and are refreshed from `/tun/m/assignments`).
/// - Reuses warm runtimes across sequential/concurrent disposable JIT workers.
/// - Drains empty runtimes cleanly without ever touching foreign/browser sessions.
pub struct ColabManager {
    client: ColabClient,
    cfg: ColabConfig,
    instance: String,
    inner: Mutex<ManagerInner>,
}

impl ColabManager {
    pub fn new(instance: String, cfg: ColabConfig, creds: AuthorizedUserCreds) -> Result<Self> {
        let client = ColabClient::new(&cfg.domain, &cfg.token_url, creds)?;
        Ok(ColabManager { client, cfg, instance, inner: Mutex::new(ManagerInner::default()) })
    }

    pub fn config(&self) -> &ColabConfig {
        &self.cfg
    }

    /// Read-only live query of Google's reported CCU balance, burn rate, and assignment count.
    pub async fn ccu_info(&self) -> Result<CcuInfo, ColabError> {
        self.client.ccu_info().await
    }

    fn load_state(&self) -> Result<PersistedState, ColabError> {
        let path = &self.cfg.state_file;
        let mut file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(PersistedState {
                    instance: self.instance.clone(),
                    next_uid_seq: 1,
                    runtimes: Vec::new(),
                    throttled_until: None,
                });
            }
            Err(e) => return Err(ColabError::Unavailable(format!("opening {}: {e}", path.display()))),
        };
        let meta = file.metadata().map_err(|e| ColabError::Unavailable(format!("stat {}: {e}", path.display())))?;
        if !meta.file_type().is_file() {
            return Err(ColabError::Unavailable(format!("{} is not a regular file", path.display())));
        }
        let mut raw = String::new();
        file.read_to_string(&mut raw)
            .map_err(|e| ColabError::Unavailable(format!("reading {}: {e}", path.display())))?;
        let state: PersistedState = serde_json::from_str(&raw)
            .map_err(|e| ColabError::Unavailable(format!("parsing {}: {e}", path.display())))?;
        if state.instance != self.instance {
            return Err(ColabError::Unavailable(format!(
                "state file {} belongs to instance {:?}, not {:?}",
                path.display(),
                state.instance,
                self.instance
            )));
        }
        Ok(state)
    }

    fn save_state(&self, state: &PersistedState) -> Result<(), ColabError> {
        let path = &self.cfg.state_file;
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| ColabError::Unavailable(format!("creating {}: {e}", parent.display())))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
                }
            }
        }
        let bytes =
            serde_json::to_vec_pretty(state).map_err(|e| ColabError::Unavailable(format!("serializing state: {e}")))?;
        let nonce: u32 = rand::random();
        let tmp = path.with_extension(format!("json.tmp.{}.{nonce:08x}", std::process::id()));
        let write_and_rename = || -> Result<(), ColabError> {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&tmp)
                .map_err(|e| ColabError::Unavailable(format!("creating {}: {e}", tmp.display())))?;
            f.write_all(&bytes).map_err(|e| ColabError::Unavailable(format!("writing {}: {e}", tmp.display())))?;
            f.sync_all().map_err(|e| ColabError::Unavailable(format!("syncing {}: {e}", tmp.display())))?;
            drop(f);
            std::fs::rename(&tmp, path).map_err(|e| {
                ColabError::Unavailable(format!("renaming {} -> {}: {e}", tmp.display(), path.display()))
            })?;
            if let Some(parent) = path.parent() {
                let dir = std::fs::File::open(parent).map_err(|e| {
                    ColabError::Unavailable(format!("opening parent {} for fsync: {e}", parent.display()))
                })?;
                dir.sync_all()
                    .map_err(|e| ColabError::Unavailable(format!("fsyncing parent {}: {e}", parent.display())))?;
            }
            Ok(())
        };
        let res = write_and_rename();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res
    }

    /// Queries Colab assignments + CCU balance (strict `unknown != empty`) and reconciles
    /// durable owned-runtime state against live systemd units.
    ///
    /// When `read_only` is `true` (e.g. `runnerpoold once` without `--apply` or
    /// `runnerpoold run --dry-run`), the state file is strictly read and never modified.
    pub async fn snapshot(&self, live_units: &[Unit], now: u64, read_only: bool) -> Result<ColabSnapshot, ColabError> {
        let (assignments, ccu) = tokio::try_join!(self.client.list_assignments(), self.client.ccu_info())?;
        if assignments.len() as u32 != ccu.assignments_count {
            return Err(ColabError::Unavailable(format!(
                "inventory mismatch: /tun/m/assignments listed {} but /tun/m/ccu-info reported {}",
                assignments.len(),
                ccu.assignments_count
            )));
        }

        let live_names: HashSet<&str> =
            live_units.iter().filter(|u| u.state != UnitState::Failed).map(|u| u.name.full.as_str()).collect();
        let remote_by_ep: HashMap<&str, &RemoteAssignment> =
            assignments.iter().map(|a| (a.endpoint.as_str(), a)).collect();

        let mut inner = self.inner.lock().await;
        let mut state = self.load_state()?;

        // Keep only owned runtimes that still exist remotely; merge any in-memory
        // double-failure orphans so they are persisted once disk recovers and drained ASAP.
        inner.untracked_orphans.retain(|rt| remote_by_ep.contains_key(rt.endpoint.as_str()));
        let mut vanished: Vec<PersistedRuntime> = Vec::new();
        state.runtimes.retain(|rt| {
            let keep = remote_by_ep.contains_key(rt.endpoint.as_str());
            if !keep && !read_only {
                vanished.push(rt.clone());
            }
            keep
        });
        for rt in &vanished {
            log_runtime_released(rt, now, "expired_remotely");
        }
        for orphan in &inner.untracked_orphans {
            if !state.runtimes.iter().any(|rt| rt.endpoint == orphan.endpoint) {
                state.runtimes.push(orphan.clone());
            }
        }
        inner.proxies.clear();
        for rt in &mut state.runtimes {
            if let Some(remote) = remote_by_ep.get(rt.endpoint.as_str()) {
                inner.proxies.insert(
                    rt.endpoint.clone(),
                    CachedProxy { url: remote.proxy_url.clone(), token: remote.proxy_token.clone() },
                );
            }
            let mut finished_workers: Vec<String> = Vec::new();
            rt.workers.retain(|w| {
                let alive = live_names.contains(w.as_str());
                if !alive && !read_only {
                    finished_workers.push(w.clone());
                }
                alive
            });
            for w in finished_workers {
                let duration_s = rt.worker_started_at.remove(&w).map(|s| now.saturating_sub(s)).unwrap_or(0);
                tracing::info!(
                    target: "runnerpoold::usage",
                    event = "worker_finished",
                    worker = %w,
                    endpoint = %rt.endpoint,
                    pool = %rt.pool,
                    repo = %rt.repo,
                    shape = rt.shape.as_str(),
                    duration_s,
                    "colab_usage"
                );
            }
            if !rt.workers.is_empty() {
                if rt.busy_since.is_none() {
                    rt.busy_since = Some(now);
                }
                rt.last_active_at = now;
            } else if let Some(bs) = rt.busy_since.take() {
                if !read_only {
                    rt.active_s = rt.active_s.saturating_add(now.saturating_sub(bs));
                }
            }
        }
        if state.throttled_until.is_some_and(|until| until <= now) {
            state.throttled_until = None;
        }
        if !read_only {
            if let Err(e) = self.save_state(&state) {
                // If we are carrying in-memory double-failure orphans and disk is still
                // unwritable, still surface the snapshot so reconciliation can drain them!
                if inner.untracked_orphans.is_empty() {
                    return Err(e);
                }
                tracing::warn!(error = %e, orphans = inner.untracked_orphans.len(), "state save still failing while draining untracked Colab orphans");
            } else {
                inner.untracked_orphans.clear();
            }
        }

        let owned_runtimes: Vec<OwnedRuntimeInfo> = state
            .runtimes
            .iter()
            .map(|rt| OwnedRuntimeInfo {
                endpoint: rt.endpoint.clone(),
                pool: rt.pool.clone(),
                shape: rt.shape,
                created_at: rt.created_at,
                last_active_at: rt.last_active_at,
                live_workers: rt.workers.len() as u32,
                max_workers: rt.max_workers,
            })
            .collect();
        let owned_count = owned_runtimes.len() as u32;
        let total = assignments.len() as u32;
        Ok(ColabSnapshot {
            balance: ccu.current_balance,
            consumption_rate_hourly: ccu.consumption_rate_hourly,
            total_remote_assignments: total,
            foreign_assignments: total.saturating_sub(owned_count),
            owned_runtimes,
            throttled_until: state.throttled_until,
        })
    }

    /// Persists the provider allocation circuit-breaker deadline so it survives restarts.
    pub async fn record_throttle(&self, until: u64) -> Result<(), ColabError> {
        let _inner = self.inner.lock().await;
        let mut state = self.load_state()?;
        let merged = state.throttled_until.map_or(until, |prev| prev.max(until));
        state.throttled_until = Some(merged);
        self.save_state(&state)
    }

    /// Places one disposable worker onto an existing warm runtime of the same pool & shape
    /// (bin-packing onto the fullest warm runtime first so idle runtimes drain sooner), or
    /// assigns one new Colab runtime with zero retries when no warm slot exists.
    ///
    /// If persisting ownership fails after a brand-new `assign`, the newly created runtime is
    /// immediately unassigned (rolled back) so it cannot become an untracked billing orphan.
    pub async fn allocate_worker_slot(
        &self,
        pool: &Pool,
        worker_name: &str,
        now: u64,
    ) -> Result<ColabWorkerLease, ColabError> {
        let shape = pool.colab_shape();
        let max_workers = pool.colab_workers_per_runtime();

        let mut inner = self.inner.lock().await;
        let mut state = self.load_state()?;

        // Pick a non-expired warm runtime for this pool with a free slot and live proxy info.
        let chosen_idx = state
            .runtimes
            .iter()
            .enumerate()
            .filter(|(_, rt)| {
                rt.pool == pool.name
                    && rt.shape == shape
                    && now.saturating_sub(rt.created_at) < self.cfg.max_runtime_s
                    && (rt.workers.len() as u32) < rt.max_workers
                    && inner.proxies.contains_key(&rt.endpoint)
            })
            .max_by_key(|(_, rt)| (rt.workers.len(), std::cmp::Reverse(rt.created_at)))
            .map(|(i, _)| i);

        let mut newly_assigned_endpoint: Option<String> = None;
        let reused = chosen_idx.is_some();
        let (endpoint, proxy) = if let Some(idx) = chosen_idx {
            let ep = state.runtimes[idx].endpoint.clone();
            let proxy = inner.proxies.get(&ep).cloned().expect("checked above");
            if state.runtimes[idx].repo.is_empty() {
                state.runtimes[idx].repo = pool.repo.clone();
            }
            state.runtimes[idx].workers.push(worker_name.to_string());
            state.runtimes[idx].worker_started_at.insert(worker_name.to_string(), now);
            state.runtimes[idx].workers_provisioned = state.runtimes[idx].workers_provisioned.saturating_add(1);
            if state.runtimes[idx].busy_since.is_none() {
                state.runtimes[idx].busy_since = Some(now);
            }
            state.runtimes[idx].last_active_at = now;
            (ep, proxy)
        } else {
            if (state.runtimes.len() as u32) >= self.cfg.max_runtimes {
                return Err(ColabError::Unavailable(format!(
                    "colab max_runtimes ceiling ({}) reached",
                    self.cfg.max_runtimes
                )));
            }
            let assigned = self.client.assign(shape).await?;
            newly_assigned_endpoint = Some(assigned.endpoint.clone());
            let proxy = CachedProxy { url: assigned.proxy_url, token: assigned.proxy_token };
            inner.proxies.insert(assigned.endpoint.clone(), proxy.clone());
            let mut worker_started_at = HashMap::new();
            worker_started_at.insert(worker_name.to_string(), now);
            state.runtimes.push(PersistedRuntime {
                endpoint: assigned.endpoint.clone(),
                pool: pool.name.clone(),
                repo: pool.repo.clone(),
                shape,
                created_at: now,
                last_active_at: now,
                max_workers,
                workers: vec![worker_name.to_string()],
                workers_provisioned: 1,
                active_s: 0,
                busy_since: Some(now),
                worker_started_at,
            });
            (assigned.endpoint, proxy)
        };

        let seq = state.next_uid_seq.max(1);
        state.next_uid_seq = seq.saturating_add(1);
        let unix_user = format!("rp-w{seq}");
        if let Err(save_err) = self.save_state(&state) {
            if let Some(ep) = newly_assigned_endpoint {
                inner.proxies.remove(&ep);
                return match self.client.unassign(&ep).await {
                    Ok(()) => Err(ColabError::Unavailable(format!(
                        "persisting colab state failed ({save_err}); rolled back newly assigned runtime {ep}"
                    ))),
                    Err(unassign_err) => {
                        // Double failure: track this endpoint in memory with timestamps 0 so
                        // subsequent reconciliation passes immediately emit DrainColabRuntime
                        // until unassign succeeds (and persist it once disk recovers).
                        if !inner.untracked_orphans.iter().any(|rt| rt.endpoint == ep) {
                            inner.untracked_orphans.push(PersistedRuntime {
                                endpoint: ep.clone(),
                                pool: pool.name.clone(),
                                repo: pool.repo.clone(),
                                shape,
                                created_at: 0,
                                last_active_at: 0,
                                max_workers,
                                workers: Vec::new(),
                                workers_provisioned: 0,
                                active_s: 0,
                                busy_since: None,
                                worker_started_at: HashMap::new(),
                            });
                        }
                        tracing::error!(
                            endpoint = %ep,
                            save_error = %save_err,
                            rollback_error = %unassign_err,
                            "double failure: retained endpoint in memory for automatic drain retry"
                        );
                        Err(ColabError::Unavailable(format!(
                            "persisting colab state failed ({save_err}); rollback unassign of {ep} also failed ({unassign_err}); queued for automatic drain retry"
                        )))
                    }
                };
            }
            return Err(save_err);
        }

        if !reused {
            tracing::info!(
                target: "runnerpoold::usage",
                event = "runtime_assigned",
                endpoint = %endpoint,
                pool = %pool.name,
                repo = %pool.repo,
                shape = shape.as_str(),
                rate_ccu_hr = format!("{:.4}", shape.hourly_rate_ccu()),
                "colab_usage"
            );
        }
        tracing::info!(
            target: "runnerpoold::usage",
            event = "worker_assigned",
            worker = %worker_name,
            endpoint = %endpoint,
            pool = %pool.name,
            repo = %pool.repo,
            shape = shape.as_str(),
            reused,
            "colab_usage"
        );

        Ok(ColabWorkerLease {
            endpoint,
            proxy_url: proxy.url,
            proxy_token: proxy.token,
            unix_user,
            runner_version: self.cfg.runner_version.clone(),
        })
    }

    /// Removes a worker binding after a failed unit start so its runtime slot is freed.
    pub async fn release_worker_slot(&self, worker_name: &str) -> Result<(), ColabError> {
        let _inner = self.inner.lock().await;
        let mut state = self.load_state()?;
        for rt in &mut state.runtimes {
            let before = rt.workers.len();
            rt.workers.retain(|w| w != worker_name);
            if rt.workers.len() != before {
                rt.worker_started_at.remove(worker_name);
                rt.workers_provisioned = rt.workers_provisioned.saturating_sub(1);
                if rt.workers.is_empty() {
                    rt.busy_since = None;
                }
            }
        }
        self.save_state(&state)?;
        Ok(())
    }

    /// Unassigns an owned Colab runtime if and only if it belongs to this instance and has
    /// zero live worker units. Returns `Ok(false)` if refused because a worker is still live
    /// or the endpoint is not owned by this controller.
    pub async fn drain_runtime(&self, endpoint: &str, live_units: &[Unit]) -> Result<bool, ColabError> {
        let live_names: HashSet<&str> =
            live_units.iter().filter(|u| u.state != UnitState::Failed).map(|u| u.name.full.as_str()).collect();

        let mut inner = self.inner.lock().await;
        let orphan_pos = inner.untracked_orphans.iter().position(|rt| rt.endpoint == endpoint);
        if let Some(opos) = orphan_pos {
            self.client.unassign(endpoint).await?;
            inner.untracked_orphans.remove(opos);
            inner.proxies.remove(endpoint);
            if let Ok(mut state) = self.load_state() {
                let before = state.runtimes.len();
                state.runtimes.retain(|rt| rt.endpoint != endpoint);
                if state.runtimes.len() != before {
                    let _ = self.save_state(&state);
                }
            }
            return Ok(true);
        }
        let mut state = self.load_state()?;
        let Some(pos) = state.runtimes.iter().position(|rt| rt.endpoint == endpoint) else {
            return Ok(false);
        };
        let now = unix_now_secs();
        let mut finished_workers: Vec<String> = Vec::new();
        state.runtimes[pos].workers.retain(|w| {
            let alive = live_names.contains(w.as_str());
            if !alive {
                finished_workers.push(w.clone());
            }
            alive
        });
        for w in finished_workers {
            let duration_s =
                state.runtimes[pos].worker_started_at.remove(&w).map(|s| now.saturating_sub(s)).unwrap_or(0);
            tracing::info!(
                target: "runnerpoold::usage",
                event = "worker_finished",
                worker = %w,
                endpoint = %state.runtimes[pos].endpoint,
                pool = %state.runtimes[pos].pool,
                repo = %state.runtimes[pos].repo,
                shape = state.runtimes[pos].shape.as_str(),
                duration_s,
                "colab_usage"
            );
        }
        if !state.runtimes[pos].workers.is_empty() {
            self.save_state(&state)?;
            return Ok(false);
        }

        self.client.unassign(endpoint).await?;
        let removed = state.runtimes.remove(pos);
        inner.proxies.remove(endpoint);
        self.save_state(&state)?;
        log_runtime_released(&removed, now, "drained");
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex as StdMutex};

    use axum::Router;
    use axum::extract::{Path as AxumPath, Query, State};
    use axum::http::HeaderMap;
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use serde_json::json;

    #[derive(Default)]
    struct MockColabState {
        balance: f64,
        rate: f64,
        assignments: Vec<(String, u32)>, // (endpoint, machineShape)
        override_ccu_count: Option<u32>,
        fail_oauth: bool,
        fail_assignments: Option<StatusCode>,
        assign_status: Option<StatusCode>,
        next_ep: u64,
        assign_posts: usize,
        unassigns: Vec<String>,
        oauth_calls: usize,
        create_dir_on_assign: Option<std::path::PathBuf>,
        fail_unassign: bool,
    }

    #[derive(Clone)]
    struct MockColab(Arc<StdMutex<MockColabState>>);

    fn xssi(v: serde_json::Value) -> String {
        format!("{XSSI_PREFIX_LF}{v}")
    }

    async fn mock_oauth(State(m): State<MockColab>, body: String) -> Response {
        let mut s = m.0.lock().unwrap();
        s.oauth_calls += 1;
        if s.fail_oauth || !body.contains("grant_type=refresh_token") || !body.contains("refresh_token=rt-secret") {
            return (StatusCode::UNAUTHORIZED, r#"{"error":"invalid_grant"}"#).into_response();
        }
        (StatusCode::OK, r#"{"access_token":"ya29.mock-token","expires_in":3600}"#).into_response()
    }

    async fn mock_assignments(State(m): State<MockColab>, headers: HeaderMap) -> Response {
        if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer ya29.mock-token") {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let s = m.0.lock().unwrap();
        if let Some(code) = s.fail_assignments {
            return code.into_response();
        }
        let list: Vec<_> = s
            .assignments
            .iter()
            .map(|(ep, shape)| {
                json!({
                    "accelerator": "NONE",
                    "endpoint": ep,
                    "variant": 0,
                    "machineShape": shape,
                    "runtimeProxyInfo": {
                        "token": format!("proxy-tok-{ep}"),
                        "tokenExpiresInSeconds": 3600,
                        "url": format!("https://{ep}.prod.colab.example")
                    }
                })
            })
            .collect();
        (StatusCode::OK, xssi(json!({ "assignments": list }))).into_response()
    }

    async fn mock_ccu(State(m): State<MockColab>, headers: HeaderMap) -> Response {
        if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer ya29.mock-token") {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let s = m.0.lock().unwrap();
        let cnt = s.override_ccu_count.unwrap_or(s.assignments.len() as u32);
        (
            StatusCode::OK,
            xssi(json!({
                "currentBalance": s.balance,
                "consumptionRateHourly": s.rate,
                "assignmentsCount": cnt
            })),
        )
            .into_response()
    }

    async fn mock_assign_get(State(m): State<MockColab>, Query(q): Query<HashMap<String, String>>) -> Response {
        assert_eq!(q.get("accelerator").map(String::as_str), Some("NONE"));
        assert_eq!(q.get("authuser").map(String::as_str), Some("0"));
        let s = m.0.lock().unwrap();
        if let Some(code) = s.assign_status {
            return (code, "capacity unavailable").into_response();
        }
        (
            StatusCode::OK,
            xssi(json!({ "acc": "NONE", "nbh": q.get("nbh").cloned().unwrap_or_default(), "token": "xsrf-assign", "variant": "DEFAULT" })),
        )
            .into_response()
    }

    async fn mock_assign_post(
        State(m): State<MockColab>,
        headers: HeaderMap,
        Query(q): Query<HashMap<String, String>>,
    ) -> Response {
        assert_eq!(headers.get("x-goog-colab-token").and_then(|v| v.to_str().ok()), Some("xsrf-assign"));
        let mut s = m.0.lock().unwrap();
        s.assign_posts += 1;
        if let Some(code) = s.assign_status {
            return (code, "throttled").into_response();
        }
        s.next_ep += 1;
        let ep = format!("m-s-test{}", s.next_ep);
        let shape = if q.get("shape").map(String::as_str) == Some("hm") { 1 } else { 0 };
        s.assignments.push((ep.clone(), shape));
        if let Some(dir) = &s.create_dir_on_assign {
            let _ = std::fs::create_dir_all(dir);
        }
        (
            StatusCode::OK,
            xssi(json!({
                "accelerator": "NONE",
                "endpoint": ep,
                "variant": 0,
                "runtimeProxyInfo": {
                    "token": format!("proxy-tok-{ep}"),
                    "tokenExpiresInSeconds": 3600,
                    "url": format!("https://{ep}.prod.colab.example")
                }
            })),
        )
            .into_response()
    }

    async fn mock_unassign_get(AxumPath(_ep): AxumPath<String>) -> Response {
        (StatusCode::OK, xssi(json!({ "token": "xsrf-unassign" }))).into_response()
    }

    async fn mock_unassign_post(
        State(m): State<MockColab>,
        AxumPath(ep): AxumPath<String>,
        headers: HeaderMap,
    ) -> Response {
        assert_eq!(headers.get("x-goog-colab-token").and_then(|v| v.to_str().ok()), Some("xsrf-unassign"));
        let mut s = m.0.lock().unwrap();
        if s.fail_unassign {
            return (StatusCode::INTERNAL_SERVER_ERROR, "simulated unassign outage").into_response();
        }
        s.unassigns.push(ep.clone());
        s.assignments.retain(|(e, _)| e != &ep);
        (StatusCode::OK, xssi(json!({}))).into_response()
    }

    async fn start_mock() -> (MockColab, String) {
        let mock =
            MockColab(Arc::new(StdMutex::new(MockColabState { balance: 390.25, rate: 0.08, ..Default::default() })));
        let app = Router::new()
            .route("/oauth2/token", post(mock_oauth))
            .route("/tun/m/assignments", get(mock_assignments))
            .route("/tun/m/ccu-info", get(mock_ccu))
            .route("/tun/m/assign", get(mock_assign_get).post(mock_assign_post))
            .route("/tun/m/unassign/{ep}", get(mock_unassign_get).post(mock_unassign_post))
            .with_state(mock.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (mock, url)
    }

    fn test_creds() -> AuthorizedUserCreds {
        AuthorizedUserCreds::from_json(
            r#"{"type":"authorized_user","client_id":"cid-1","client_secret":"csec","refresh_token":"rt-secret"}"#,
        )
        .unwrap()
    }

    fn test_pool(name: &str, shape: ColabShape, wpr: u32) -> Pool {
        Pool {
            name: name.into(),
            repo: "o/r".into(),
            kind: crate::model::Kind::Colab,
            label: "runnerpool-colab-exp".into(),
            capabilities: vec![],
            max: 8,
            min_idle: 0,
            cpus: 0,
            memory_mib: 0,
            shape: Some(shape),
            workers_per_runtime: Some(wpr),
        }
    }

    #[test]
    fn xssi_and_nbh_and_creds_redaction() {
        assert_eq!(strip_xssi(")]}'\n{\"a\":1}"), "{\"a\":1}");
        assert_eq!(strip_xssi("{\"a\":1}"), "{\"a\":1}");
        let nbh = make_nbh();
        assert_eq!(nbh.len(), 44);
        assert!(nbh.ends_with("........"));
        let creds = test_creds();
        let dbg = format!("{creds:?}");
        assert!(!dbg.contains("csec") && !dbg.contains("rt-secret"));
        assert!(
            AuthorizedUserCreds::from_json(
                r#"{"type":"service_account","client_id":"a","client_secret":"b","refresh_token":"c"}"#
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn client_caches_oauth_and_handles_throttle_with_zero_retries() {
        let (mock, url) = start_mock().await;
        let client = ColabClient::new(&url, &format!("{url}/oauth2/token"), test_creds()).unwrap();

        assert!(client.list_assignments().await.unwrap().is_empty());
        let ccu = client.ccu_info().await.unwrap();
        assert!((ccu.current_balance - 390.25).abs() < 1e-6);
        assert_eq!(mock.0.lock().unwrap().oauth_calls, 1, "access token is cached");

        // HTTP 503 returns Throttled with zero retries.
        mock.0.lock().unwrap().assign_status = Some(StatusCode::SERVICE_UNAVAILABLE);
        let err = client.assign(ColabShape::Standard).await.unwrap_err();
        assert!(matches!(err, ColabError::Throttled(503, _)), "{err:?}");
        assert_eq!(mock.0.lock().unwrap().assign_posts, 0);

        // Auth failure fails closed.
        mock.0.lock().unwrap().fail_assignments = Some(StatusCode::UNAUTHORIZED);
        let err = client.list_assignments().await.unwrap_err();
        assert!(matches!(err, ColabError::Auth(_)), "{err:?}");
    }

    #[tokio::test]
    async fn manager_reuses_runtime_packs_workers_and_never_touches_foreign_sessions() {
        let (mock, url) = start_mock().await;
        // Pre-existing personal browser session on the account.
        mock.0.lock().unwrap().assignments.push(("m-s-browser1".into(), 0));

        let dir = tempfile::tempdir().unwrap();
        let cfg = ColabConfig {
            credentials_file: dir.path().join("unused"),
            min_compute_units: 50.0,
            max_runtimes: 2,
            idle_drain_s: 60,
            max_runtime_s: 3600,
            throttle_cooldown_s: 1800,
            state_file: dir.path().join("colab-runtimes.json"),
            domain: url.clone(),
            token_url: format!("{url}/oauth2/token"),
            worker_helper: "/bin/true".into(),
            runner_version: "2.339.1".into(),
        };
        let mgr = ColabManager::new("p70a".into(), cfg, test_creds()).unwrap();
        let pool = test_pool("cb", ColabShape::Standard, 2);

        // Initial snapshot sees the foreign session, 0 owned.
        let snap = mgr.snapshot(&[], 1000, false).await.unwrap();
        assert_eq!(snap.total_remote_assignments, 1);
        assert_eq!(snap.foreign_assignments, 1);
        assert!(snap.owned_runtimes.is_empty());

        // Foreign endpoint can never be drained.
        assert!(!mgr.drain_runtime("m-s-browser1", &[]).await.unwrap());
        assert!(mock.0.lock().unwrap().unassigns.is_empty());

        // First worker allocates 1 Standard runtime; second reuses the same runtime!
        let l1 = mgr.allocate_worker_slot(&pool, "rp-c-p70a-cb-11111111", 1000).await.unwrap();
        let l2 = mgr.allocate_worker_slot(&pool, "rp-c-p70a-cb-22222222", 1005).await.unwrap();
        assert_eq!(l1.endpoint, l2.endpoint);
        assert_eq!(l1.unix_user, "rp-w1");
        assert_eq!(l2.unix_user, "rp-w2");
        assert_eq!(mock.0.lock().unwrap().assign_posts, 1, "reused one runtime for 2 workers");

        let u1 = Unit {
            name: crate::model::WorkerName::parse("rp-c-p70a-cb-11111111").unwrap(),
            state: UnitState::Running,
            since: Some(1000),
        };
        // Refuses to drain while a worker is still live.
        assert!(!mgr.drain_runtime(&l1.endpoint, std::slice::from_ref(&u1)).await.unwrap());
        assert!(mock.0.lock().unwrap().unassigns.is_empty());

        // Inventory mismatch fails closed (`unknown != empty`).
        mock.0.lock().unwrap().override_ccu_count = Some(99);
        assert!(mgr.snapshot(std::slice::from_ref(&u1), 1020, false).await.is_err());
        mock.0.lock().unwrap().override_ccu_count = None;

        // Once workers exit, drain unassigns ONLY our owned endpoint and leaves browser1 intact.
        assert!(mgr.drain_runtime(&l1.endpoint, &[]).await.unwrap());
        assert_eq!(mock.0.lock().unwrap().unassigns, vec![l1.endpoint]);
        let snap_after = mgr.snapshot(&[], 1100, false).await.unwrap();
        assert_eq!(snap_after.total_remote_assignments, 1);
        assert_eq!(snap_after.foreign_assignments, 1);
        assert!(snap_after.owned_runtimes.is_empty());
    }

    #[tokio::test]
    async fn dry_run_snapshot_is_strictly_read_only_and_cooldown_persists_across_restarts() {
        let (_mock, url) = start_mock().await;
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("nested/colab-runtimes.json");
        let cfg = ColabConfig {
            credentials_file: dir.path().join("unused"),
            min_compute_units: 50.0,
            max_runtimes: 2,
            idle_drain_s: 60,
            max_runtime_s: 3600,
            throttle_cooldown_s: 1800,
            state_file: state_path.clone(),
            domain: url.clone(),
            token_url: format!("{url}/oauth2/token"),
            worker_helper: "/bin/true".into(),
            runner_version: "2.339.1".into(),
        };
        let mgr = ColabManager::new("p70a".into(), cfg.clone(), test_creds()).unwrap();

        // Read-only snapshot must NOT create the state file or parent directory.
        let snap = mgr.snapshot(&[], 1000, true).await.unwrap();
        assert!(snap.throttled_until.is_none());
        assert!(!state_path.exists(), "dry-run must not create state file");
        assert!(!state_path.parent().unwrap().exists(), "dry-run must not create parent dir");

        // Record throttle cooldown, then verify read-only snapshot does not mutate mtime/content
        // and a fresh manager (simulated restart) still observes the persisted cooldown.
        mgr.record_throttle(2800).await.unwrap();
        let raw_before = std::fs::read(&state_path).unwrap();
        let snap_ro = mgr.snapshot(&[], 3000, true).await.unwrap();
        assert!(snap_ro.throttled_until.is_none(), "expired in memory view");
        assert_eq!(std::fs::read(&state_path).unwrap(), raw_before, "read-only snapshot left file untouched");

        let restarted = ColabManager::new("p70a".into(), cfg, test_creds()).unwrap();
        let snap_restarted = restarted.snapshot(&[], 1500, true).await.unwrap();
        assert_eq!(snap_restarted.throttled_until, Some(2800), "cooldown survived restart");
    }

    #[tokio::test]
    async fn failed_state_save_after_assign_rolls_back_newly_assigned_runtime_only() {
        let (mock, url) = start_mock().await;
        mock.0.lock().unwrap().assignments.push(("m-s-browser-personal".into(), 0));

        // State file does not exist during load_state(), then the mock creates a directory at
        // state_file during POST /tun/m/assign so atomic rename() deterministically fails with
        // EISDIR (even under uid 0), forcing post-assign rollback!
        let dir = tempfile::tempdir().unwrap();
        let bad_state_path = dir.path().join("colab-runtimes.json");
        mock.0.lock().unwrap().create_dir_on_assign = Some(bad_state_path.clone());

        let cfg = ColabConfig {
            credentials_file: dir.path().join("unused"),
            min_compute_units: 50.0,
            max_runtimes: 2,
            idle_drain_s: 60,
            max_runtime_s: 3600,
            throttle_cooldown_s: 1800,
            state_file: bad_state_path,
            domain: url.clone(),
            token_url: format!("{url}/oauth2/token"),
            worker_helper: "/bin/true".into(),
            runner_version: "2.339.1".into(),
        };
        let mgr = ColabManager::new("p70a".into(), cfg, test_creds()).unwrap();
        let pool = test_pool("cb", ColabShape::Standard, 2);

        let err = mgr.allocate_worker_slot(&pool, "rp-c-p70a-cb-11111111", 1000).await.unwrap_err();
        assert!(err.to_string().contains("rolled back newly assigned runtime m-s-test1"), "{err}");
        let st = mock.0.lock().unwrap();
        assert_eq!(st.assign_posts, 1, "assign succeeded before save failed");
        assert_eq!(st.unassigns, vec!["m-s-test1"], "newly assigned runtime immediately rolled back");
        assert_eq!(st.assignments, vec![("m-s-browser-personal".into(), 0)], "personal session untouched");
    }

    #[tokio::test]
    async fn double_failure_retains_orphan_in_memory_and_drains_on_recovery() {
        let (mock, url) = start_mock().await;
        mock.0.lock().unwrap().assignments.push(("m-s-browser-personal".into(), 0));
        let dir = tempfile::tempdir().unwrap();
        let bad_state_path = dir.path().join("colab-runtimes.json");
        mock.0.lock().unwrap().create_dir_on_assign = Some(bad_state_path.clone());
        mock.0.lock().unwrap().fail_unassign = true;

        let cfg = ColabConfig {
            credentials_file: dir.path().join("unused"),
            min_compute_units: 50.0,
            max_runtimes: 2,
            idle_drain_s: 60,
            max_runtime_s: 3600,
            throttle_cooldown_s: 1800,
            state_file: bad_state_path.clone(),
            domain: url.clone(),
            token_url: format!("{url}/oauth2/token"),
            worker_helper: "/bin/true".into(),
            runner_version: "2.339.1".into(),
        };
        let mgr = ColabManager::new("p70a".into(), cfg, test_creds()).unwrap();
        let pool = test_pool("cb", ColabShape::Standard, 2);

        // Both state save and immediate rollback unassign fail.
        let err = mgr.allocate_worker_slot(&pool, "rp-c-p70a-cb-11111111", 1000).await.unwrap_err();
        assert!(err.to_string().contains("queued for automatic drain retry"), "{err}");

        // Even while disk is still broken (directory blocking state_file), snapshot surfaces
        // the untracked orphan with created_at=0 so reconciliation immediately emits DrainColabRuntime.
        std::fs::remove_dir(&bad_state_path).unwrap(); // disk recovers
        let snap = mgr.snapshot(&[], 1015, false).await.unwrap();
        assert_eq!(snap.owned_runtimes.len(), 1);
        assert_eq!(snap.owned_runtimes[0].endpoint, "m-s-test1");
        assert_eq!(snap.owned_runtimes[0].created_at, 0);
        assert_eq!(snap.foreign_assignments, 1);

        // Once Colab unassign recovers, drain removes ONLY m-s-test1 and preserves personal session.
        mock.0.lock().unwrap().fail_unassign = false;
        assert!(mgr.drain_runtime("m-s-test1", &[]).await.unwrap());
        let st = mock.0.lock().unwrap();
        assert_eq!(st.unassigns, vec!["m-s-test1"]);
        assert_eq!(st.assignments, vec![("m-s-browser-personal".into(), 0)]);
    }
}
