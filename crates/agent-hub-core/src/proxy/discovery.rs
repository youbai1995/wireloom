//! Three-layer universal provider auto-discovery for WireLoom.
//!
//! 1. **Layer 1 — Local TCP `LISTEN` protocol probe**: enumerates loopback
//!    listening ports on the machine (plus well-known local AI proxy fallback
//!    ports) and concurrently probes `GET /v1/models` (then `/models`) with a
//!    short timeout and `no_proxy()`. Detects any OpenAI/Anthropic-compatible
//!    local proxy or inference server (CodeMaker Hub, Ollama, LM Studio,
//!    LiteLLM, vLLM, New-API/One-API, CLIProxyAPI, Claude Code Router, etc.).
//!    Auth-free live proxies returning a valid model catalog are eligible for
//!    automatic hybrid-mode import; `401`/`403` LLM gateways are surfaced for
//!    one-click import (and cross-correlated with Layer 2 keys when available).
//! 2. **Layer 2 — Existing tool configs & environment variables** (matching
//!    and extending Magpie's local discovery): scans `~/.claude/settings.json`,
//!    `~/.codex/config.toml` + `auth.json`, `~/.gemini/antigravity/settings.json`
//!    / `~/.antigravity/settings.json`, DeepSeek Harness `llm-pi-ai`,
//!    `~/.cc-switch/cc-switch.db` & `config.json`,
//!    `~/.claude-code-router/config.json`, `~/.config/opencode/opencode.json`,
//!    and standard `OPENAI_*` / `ANTHROPIC_*` / `AGY_LLM_GATEWAY_URL` env vars.
//! 3. **Layer 3 — Drop-in declarations (`~/.agent-hub/providers.d/*.json`)**:
//!    lets external tools or scripts declare providers cleanly without editing
//!    `providers.json` directly.
//!
//! All layers strictly skip WireLoom's own local proxy (by listening port,
//! `~/.agent-hub/proxy.port`, internal route paths, `agent-hub-managed`
//! placeholder tokens, and the `X-WireLoom-Proxy` response header) to prevent
//! loopback routing loops.

use super::providers::{
    dismissed_discovery_set_in, existing_provider_fingerprints_in, import_discovered_providers_in,
    is_loopback_url, normalize_base_url_key, parse_models_catalog_value, FetchedModel,
    ModelMetadata, ProviderInput, ProviderProfile, PROXY_PORT_FILE_NAME,
};
use super::server::WIRELOOM_PROXY_HEADER;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

/// Well-known default ports for popular local AI proxies and inference servers,
/// probed as a fallback in addition to live OS socket enumeration.
const WELL_KNOWN_LOCAL_PORTS: &[(u16, &str)] = &[
    (11434, "Ollama"),
    (1234, "LM Studio"),
    (4000, "LiteLLM"),
    (8000, "vLLM / LocalAI"),
    (8080, "llama.cpp / 本地模型"),
    (8317, "CLIProxyAPI"),
    (3000, "New-API / One-API"),
    (3456, "Claude Code Router"),
    (15721, "CodeMaker Hub"),
];

/// Timeout for each local loopback probe request. Loopback TCP responds in
/// <5ms when alive or refuses immediately when closed; 650ms gives busy local
/// proxies plenty of headroom while keeping a full scan sub-second.
const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_millis(650);

/// Max concurrent loopback probes so we never spike local sockets.
const MAX_CONCURRENT_PROBES: usize = 16;

/// Placeholder API key written for auth-free local proxies (Ollama, LM Studio,
/// CodeMaker Hub, etc.) so the edit form's required field stays populated.
pub const LOCAL_MANAGED_API_KEY: &str = "local-managed";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryKind {
    LocalProxy,
    ToolConfig,
    EnvVar,
    DropInFile,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredProvider {
    pub fingerprint: String,
    pub kind: DiscoveryKind,
    pub source_label: String,
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub protocol: String,
    pub category: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub model_meta: BTreeMap<String, ModelMetadata>,
    #[serde(default)]
    pub haiku_model: Option<String>,
    #[serde(default)]
    pub sonnet_model: Option<String>,
    #[serde(default)]
    pub opus_model: Option<String>,
    #[serde(default)]
    pub website_url: String,
    #[serde(default)]
    pub notes: String,
    pub requires_api_key: bool,
    pub auto_import_eligible: bool,
    pub already_configured: bool,
    pub dismissed: bool,
}

impl DiscoveredProvider {
    pub fn into_provider_input(self) -> ProviderInput {
        let model = if !self.model.trim().is_empty() {
            self.model
        } else {
            self.models.first().cloned().unwrap_or_default()
        };
        let api_key = if !self.api_key.trim().is_empty() {
            self.api_key
        } else if !self.requires_api_key && is_loopback_url(&self.base_url) {
            LOCAL_MANAGED_API_KEY.to_string()
        } else {
            String::new()
        };
        ProviderInput {
            name: self.name,
            base_url: self.base_url,
            api_key,
            model,
            category: self.category,
            website_url: self.website_url,
            notes: self.notes,
            protocol: self.protocol,
            proxy_url: String::new(),
            haiku_model: self.haiku_model,
            sonnet_model: self.sonnet_model,
            opus_model: self.opus_model,
            models: self.models,
            model_meta: self.model_meta,
            auto_sync_models: Some(true),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiscoveryReport {
    /// Providers automatically imported during this scan (hybrid mode:
    /// auth-free local proxies returning a live `/models` catalog + valid
    /// `providers.d/*.json` drop-ins).
    pub auto_imported: Vec<ProviderProfile>,
    /// Remaining discovered providers awaiting user review / one-click import.
    pub candidates: Vec<DiscoveredProvider>,
    /// Number of discovered sources currently hidden because the user
    /// previously dismissed or deleted them.
    pub dismissed_count: usize,
}

#[derive(Debug, Clone)]
pub struct DiscoveryOptions {
    /// WireLoom's currently running local proxy port, if known.
    pub self_proxy_port: Option<u16>,
    /// When true (hybrid mode), automatically imports `auto_import_eligible`
    /// items that are neither already configured nor dismissed.
    pub auto_import: bool,
    /// When true, includes previously dismissed items in `report.candidates`
    /// (still never auto-importing them).
    pub include_dismissed: bool,
    /// Enable Layer 1 (local TCP LISTEN port protocol probe).
    pub scan_local_ports: bool,
    /// Enable Layer 2 (existing CLI/GUI tool configs & env vars).
    pub scan_tool_configs: bool,
    /// Enable Layer 3 (`~/.agent-hub/providers.d/*.json`).
    pub scan_dropin_dir: bool,
}

impl Default for DiscoveryOptions {
    fn default() -> Self {
        Self {
            self_proxy_port: None,
            auto_import: true,
            include_dismissed: false,
            scan_local_ports: true,
            scan_tool_configs: true,
            scan_dropin_dir: true,
        }
    }
}

/// Runs the three-layer discovery pipeline against the current user's home
/// directory and local machine.
pub async fn discover_providers(
    self_proxy_port: Option<u16>,
    auto_import: bool,
) -> anyhow::Result<DiscoveryReport> {
    discover_providers_with_options(DiscoveryOptions {
        self_proxy_port,
        auto_import,
        ..Default::default()
    })
    .await
}

pub async fn discover_providers_with_options(
    options: DiscoveryOptions,
) -> anyhow::Result<DiscoveryReport> {
    let base_dirs = directories::BaseDirs::new()
        .ok_or_else(|| anyhow::anyhow!("could not resolve home directory"))?;
    let user_home = base_dirs.home_dir().to_path_buf();
    let app_data_dir = base_dirs.config_dir().to_path_buf();
    let agent_hub_dir = crate::home_dir()?;
    let env_map: HashMap<String, String> = std::env::vars().collect();

    let listening = if options.scan_local_ports {
        tokio::task::spawn_blocking(enumerate_listening_ports)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    discover_in_env(
        &agent_hub_dir,
        &user_home,
        Some(&app_data_dir),
        &env_map,
        listening,
        options.scan_local_ports,
        &options,
    )
    .await
}

#[derive(Debug, Clone)]
struct ListeningPort {
    port: u16,
    process_name: Option<String>,
}

/// Core testable discovery orchestration parameterized by filesystem roots,
/// environment map, and candidate local ports.
async fn discover_in_env(
    agent_hub_dir: &Path,
    user_home: &Path,
    app_data_dir: Option<&Path>,
    env_map: &HashMap<String, String>,
    enumerated_ports: Vec<ListeningPort>,
    include_well_known_ports: bool,
    options: &DiscoveryOptions,
) -> anyhow::Result<DiscoveryReport> {
    let self_ports = collect_wireloom_ports(agent_hub_dir, options.self_proxy_port);

    // Layer 2 & Layer 3 are synchronous filesystem/env scans.
    let mut raw_candidates: Vec<DiscoveredProvider> = Vec::new();

    if options.scan_dropin_dir {
        raw_candidates.extend(scan_dropin_dir(agent_hub_dir, &self_ports));
    }

    if options.scan_tool_configs {
        raw_candidates.extend(scan_tool_configs(
            user_home,
            app_data_dir,
            env_map,
            &self_ports,
        ));
    }

    // Layer 1: live loopback TCP port probing.
    if options.scan_local_ports {
        let mut port_map: BTreeMap<u16, Option<String>> = BTreeMap::new();
        for lp in enumerated_ports {
            if is_skipped_port(lp.port, &self_ports) {
                continue;
            }
            if lp
                .process_name
                .as_deref()
                .is_some_and(is_blacklisted_process)
            {
                continue;
            }
            port_map
                .entry(lp.port)
                .and_modify(|existing| {
                    if existing.is_none() && lp.process_name.is_some() {
                        *existing = lp.process_name.clone();
                    }
                })
                .or_insert(lp.process_name);
        }
        if include_well_known_ports {
            for (port, label) in WELL_KNOWN_LOCAL_PORTS {
                if !is_skipped_port(*port, &self_ports) {
                    port_map
                        .entry(*port)
                        .or_insert_with(|| Some((*label).to_string()));
                }
            }
        }

        let probed = probe_local_ports(port_map).await;
        raw_candidates.extend(probed);
    }

    // Merge candidates sharing the same normalized base_url fingerprint.
    let mut merged = merge_candidates(raw_candidates);

    // Cross-correlate: if a Layer 1 local proxy returned 401/403 and Layer 2
    // supplied an API key for the same endpoint (now merged onto the candidate),
    // re-probe `/models` with that key to fetch live models.
    enrich_loopback_candidates_with_key(&mut merged).await;

    // Also best-effort enrich Layer 3 drop-in providers pointing at loopback if
    // they didn't specify models yet.
    enrich_dropin_loopback_models(&mut merged).await;

    let existing_fps = existing_provider_fingerprints_in(agent_hub_dir)?;
    let dismissed_fps = dismissed_discovery_set_in(agent_hub_dir)?;

    let mut auto_inputs: Vec<ProviderInput> = Vec::new();
    let mut visible_candidates: Vec<DiscoveredProvider> = Vec::new();
    let mut dismissed_count = 0usize;

    for mut cand in merged {
        cand.already_configured = existing_fps.contains(&cand.fingerprint);
        cand.dismissed = dismissed_fps.contains(&cand.fingerprint);

        if cand.already_configured {
            continue;
        }
        if cand.dismissed {
            dismissed_count += 1;
            if options.include_dismissed {
                visible_candidates.push(cand);
            }
            continue;
        }
        if options.auto_import && cand.auto_import_eligible {
            auto_inputs.push(cand.into_provider_input());
        } else {
            visible_candidates.push(cand);
        }
    }

    let auto_imported = if !auto_inputs.is_empty() {
        import_discovered_providers_in(agent_hub_dir, auto_inputs)?
    } else {
        Vec::new()
    };

    // Sort candidates: local proxies first, then tool configs, then env vars, then drop-ins.
    visible_candidates.sort_by(|a, b| {
        kind_rank(a.kind)
            .cmp(&kind_rank(b.kind))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    Ok(DiscoveryReport {
        auto_imported,
        candidates: visible_candidates,
        dismissed_count,
    })
}

fn kind_rank(kind: DiscoveryKind) -> u8 {
    match kind {
        DiscoveryKind::LocalProxy => 0,
        DiscoveryKind::DropInFile => 1,
        DiscoveryKind::ToolConfig => 2,
        DiscoveryKind::EnvVar => 3,
    }
}

fn collect_wireloom_ports(agent_hub_dir: &Path, self_proxy_port: Option<u16>) -> HashSet<u16> {
    let mut ports = HashSet::new();
    if let Some(p) = self_proxy_port.filter(|p| *p > 0) {
        ports.insert(p);
    }
    if let Ok(raw) = std::fs::read_to_string(agent_hub_dir.join(PROXY_PORT_FILE_NAME)) {
        if let Ok(p) = raw.trim().parse::<u16>() {
            if p > 0 {
                ports.insert(p);
            }
        }
    }
    ports
}

fn is_skipped_port(port: u16, self_ports: &HashSet<u16>) -> bool {
    port < 1024 || self_ports.contains(&port)
}

/// Returns true when a URL points at WireLoom's own local proxy (either by
/// known port or by WireLoom-specific gateway paths).
pub(crate) fn is_wireloom_url(url: &str, self_ports: &HashSet<u16>) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    if !is_loopback_url(trimmed) {
        return false;
    }
    if let Some(port) = parsed.port() {
        if self_ports.contains(&port) {
            return true;
        }
    }
    let path = parsed.path().to_ascii_lowercase();
    path.contains("/claude-desktop/v1")
        || path.contains("/dsh/v1")
        || path.contains("/agy/v1")
        || path.contains("/v1/codex")
}

fn is_placeholder_wireloom_token(token: &str) -> bool {
    let low = token.trim().to_ascii_lowercase();
    low == "agent-hub-managed" || low == "wireloom-managed"
}

fn is_valid_http_url(raw: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    matches!(u.scheme(), "http" | "https") && u.host_str().is_some()
}

// ---------------------------------------------------------------------------
// Layer 1: Local TCP LISTEN enumeration + loopback /models protocol probe
// ---------------------------------------------------------------------------

fn is_blacklisted_process(name: &str) -> bool {
    let base = name
        .trim()
        .to_ascii_lowercase()
        .trim_end_matches(".exe")
        .to_string();
    matches!(
        base.as_str(),
        "system"
            | "idle"
            | "svchost"
            | "services"
            | "lsass"
            | "wininit"
            | "csrss"
            | "smss"
            | "spoolsv"
            | "msdtc"
            | "dashost"
            | "searchindexer"
            | "msiexec"
            | "dllhost"
            | "taskhostw"
            | "runtimebroker"
            | "wireloom"
            | "agent-hub-gui"
            | "sshd"
            | "ssh"
            | "postgres"
            | "mysqld"
            | "mariadbd"
            | "mongod"
            | "redis-server"
            | "memcached"
            | "sqlservr"
            | "adb"
            | "chrome"
            | "msedge"
            | "firefox"
            | "brave"
            | "wechat"
            | "weixin"
            | "popo"
            | "slack"
            | "discord"
            | "teams"
            | "ms-teams"
            | "spotify"
            | "steam"
            | "steamwebhelper"
            | "clash-verge"
            | "mihomo"
            | "v2ray"
            | "xray"
            | "sing-box"
            | "controlcenter"
            | "rapportd"
            | "airplayxpchelper"
            | "cupsd"
            | "mDNSResponder"
            | "mdnsresponder"
    )
}

#[cfg(target_os = "windows")]
fn enumerate_listening_ports() -> Vec<ListeningPort> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let netstat_out = std::process::Command::new("netstat")
        .args(["-ano", "-p", "tcp"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    let Ok(netstat_out) = netstat_out else {
        return Vec::new();
    };
    let netstat_text = String::from_utf8_lossy(&netstat_out.stdout);
    let port_pids = parse_windows_netstat(&netstat_text);
    if port_pids.is_empty() {
        return Vec::new();
    }

    let pid_names = std::process::Command::new("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()
        .map(|o| parse_windows_tasklist(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default();

    port_pids
        .into_iter()
        .map(|(port, pid)| ListeningPort {
            port,
            process_name: pid_names.get(&pid).cloned(),
        })
        .collect()
}

#[cfg(not(target_os = "windows"))]
fn enumerate_listening_ports() -> Vec<ListeningPort> {
    if let Ok(out) = std::process::Command::new("lsof")
        .args(["-nP", "-iTCP", "-sTCP:LISTEN"])
        .output()
    {
        let parsed = parse_unix_lsof(&String::from_utf8_lossy(&out.stdout));
        if !parsed.is_empty() {
            return parsed;
        }
    }
    if let Ok(out) = std::process::Command::new("ss").args(["-ltnp"]).output() {
        return parse_linux_ss(&String::from_utf8_lossy(&out.stdout));
    }
    Vec::new()
}

fn parse_windows_netstat(output: &str) -> Vec<(u16, u32)> {
    let mut out = Vec::new();
    let mut seen_ports = HashSet::new();
    for line in output.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 5 {
            continue;
        }
        if !cols[0].eq_ignore_ascii_case("TCP") {
            continue;
        }
        if !cols[3].eq_ignore_ascii_case("LISTENING") {
            continue;
        }
        let local = cols[1];
        let Some((host, port_str)) = local.rsplit_once(':') else {
            continue;
        };
        if !matches!(host, "127.0.0.1" | "0.0.0.0" | "[::1]" | "[::]") {
            continue;
        }
        let Ok(port) = port_str.parse::<u16>() else {
            continue;
        };
        let Ok(pid) = cols[4].parse::<u32>() else {
            continue;
        };
        if port > 0 && seen_ports.insert(port) {
            out.push((port, pid));
        }
    }
    out
}

fn parse_windows_tasklist(output: &str) -> HashMap<u32, String> {
    let mut map = HashMap::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('"') {
            continue;
        }
        // CSV format: "Image Name","PID","Session Name","Session#","Mem Usage"
        let mut parts = trimmed.split("\",\"");
        let Some(name_raw) = parts.next() else {
            continue;
        };
        let Some(pid_raw) = parts.next() else {
            continue;
        };
        let name = name_raw.trim_start_matches('"').trim();
        let pid_str = pid_raw.trim_end_matches('"').trim();
        if let Ok(pid) = pid_str.parse::<u32>() {
            if !name.is_empty() {
                map.insert(pid, name.to_string());
            }
        }
    }
    map
}

#[allow(dead_code)]
fn parse_unix_lsof(output: &str) -> Vec<ListeningPort> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in output.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 9 {
            continue;
        }
        let process = cols[0].to_string();
        // Address column is either the last or second-to-last (`(LISTEN)`).
        let addr_col = cols
            .iter()
            .rev()
            .find(|c| c.contains(':') && !c.starts_with('('))
            .copied();
        let Some(addr) = addr_col else {
            continue;
        };
        let Some((host, port_str)) = addr.rsplit_once(':') else {
            continue;
        };
        if !matches!(host, "127.0.0.1" | "localhost" | "*" | "[::1]" | "[::]") {
            continue;
        }
        let Ok(port) = port_str.parse::<u16>() else {
            continue;
        };
        if port > 0 && seen.insert(port) {
            out.push(ListeningPort {
                port,
                process_name: Some(process),
            });
        }
    }
    out
}

#[allow(dead_code)]
fn parse_linux_ss(output: &str) -> Vec<ListeningPort> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in output.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 5 {
            continue;
        }
        let local = cols[3];
        let Some((host, port_str)) = local.rsplit_once(':') else {
            continue;
        };
        if !matches!(host, "127.0.0.1" | "0.0.0.0" | "*" | "[::1]" | "[::]" | "::1" | "::") {
            continue;
        }
        let Ok(port) = port_str.parse::<u16>() else {
            continue;
        };
        let process_name = line.split("users:((\"").nth(1).and_then(|s| {
            s.split('"')
                .next()
                .filter(|n| !n.is_empty())
                .map(str::to_string)
        });
        if port > 0 && seen.insert(port) {
            out.push(ListeningPort { port, process_name });
        }
    }
    out
}

async fn probe_local_ports(port_map: BTreeMap<u16, Option<String>>) -> Vec<DiscoveredProvider> {
    if port_map.is_empty() {
        return Vec::new();
    }
    let client = match reqwest::Client::builder()
        .no_proxy()
        .timeout(LOCAL_PROBE_TIMEOUT)
        .connect_timeout(Duration::from_millis(300))
        .build()
    {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };

    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_PROBES));
    let mut set = tokio::task::JoinSet::new();

    for (port, process_name) in port_map {
        let client = client.clone();
        let sem = sem.clone();
        set.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return None;
            };
            probe_single_local_port(&client, port, process_name.as_deref()).await
        });
    }

    let mut results = Vec::new();
    while let Some(res) = set.join_next().await {
        if let Ok(Some(item)) = res {
            results.push(item);
        }
    }
    results
}

async fn probe_single_local_port(
    client: &reqwest::Client,
    port: u16,
    process_name: Option<&str>,
) -> Option<DiscoveredProvider> {
    let candidates = [
        (format!("http://127.0.0.1:{port}/v1/models"), format!("http://127.0.0.1:{port}/v1")),
        (format!("http://127.0.0.1:{port}/models"), format!("http://127.0.0.1:{port}")),
    ];

    let mut auth_required_url: Option<String> = None;

    for (probe_url, base_url) in candidates {
        let resp = match client.get(&probe_url).send().await {
            Ok(r) => r,
            Err(_) => {
                // Connection refused on /v1/models means port isn't open at all;
                // no need to hit /models as well.
                return None;
            }
        };

        // Never import another WireLoom instance!
        if resp.headers().contains_key(WIRELOOM_PROXY_HEADER) {
            return None;
        }

        let status = resp.status();
        if status.is_success() {
            let Ok(body) = resp.json::<serde_json::Value>().await else {
                continue;
            };
            if let Ok(catalog) = parse_models_catalog_value(&body) {
                if !catalog.is_empty() {
                    return Some(build_local_proxy_candidate(
                        port,
                        &base_url,
                        process_name,
                        catalog,
                        false,
                    ));
                }
            }
            continue;
        }

        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            let text = resp.text().await.unwrap_or_default();
            if looks_like_llm_auth_error(&text) && auth_required_url.is_none() {
                auth_required_url = Some(base_url);
            }
        }
    }

    auth_required_url.map(|base_url| {
        build_local_proxy_candidate(port, &base_url, process_name, Vec::new(), true)
    })
}

fn looks_like_llm_auth_error(body: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() || trimmed.starts_with('<') {
        return false;
    }
    let low = trimmed.to_ascii_lowercase();
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if val.get("error").is_some() || val.get("detail").is_some() || val.get("message").is_some()
        {
            return low.contains("key")
                || low.contains("auth")
                || low.contains("token")
                || low.contains("bearer")
                || low.contains("unauthorized")
                || low.contains("permission")
                || low.contains("credential");
        }
    }
    false
}

fn friendly_local_name(port: u16, process_name: Option<&str>) -> String {
    if let Some(raw) = process_name.map(str::trim).filter(|s| !s.is_empty()) {
        let low = raw.to_ascii_lowercase();
        let clean = low.trim_end_matches(".exe");
        if clean.contains("codemaker") {
            return "CodeMaker 本地代理".to_string();
        }
        if clean.contains("ollama") {
            return "Ollama 本地模型".to_string();
        }
        if clean.contains("lm-studio") || clean.contains("lmstudio") || clean == "lms" {
            return "LM Studio 本地模型".to_string();
        }
        if clean.contains("litellm") {
            return "LiteLLM 本地代理".to_string();
        }
        if clean.contains("vllm") {
            return "vLLM 本地服务".to_string();
        }
        if clean.contains("llama-server") || clean.contains("llama_server") {
            return "llama.cpp 本地服务".to_string();
        }
        if clean.contains("cliproxy") {
            return "CLIProxyAPI 本地代理".to_string();
        }
        if clean.contains("claude-code-router") || clean == "ccr" {
            return "Claude Code Router".to_string();
        }
        if clean.contains("new-api") || clean.contains("one-api") {
            return "New-API / One-API 本地代理".to_string();
        }
        // Generic runtime processes (`node`, `python`, `java`, `go`) aren't descriptive on their own.
        if !matches!(
            clean,
            "node" | "python" | "python3" | "bun" | "deno" | "java" | "ruby" | "dotnet"
        ) {
            let pretty = raw.trim_end_matches(".exe").trim_end_matches(".EXE");
            return format!("{pretty} 本地代理");
        }
    }
    if let Some((_, known)) = WELL_KNOWN_LOCAL_PORTS.iter().find(|(p, _)| *p == port) {
        return format!("{known} 本地代理");
    }
    format!("本地兼容代理 :{port}")
}

fn build_local_proxy_candidate(
    port: u16,
    base_url: &str,
    process_name: Option<&str>,
    catalog: Vec<FetchedModel>,
    requires_api_key: bool,
) -> DiscoveredProvider {
    let mut models = Vec::new();
    let mut model_meta = BTreeMap::new();
    for item in catalog {
        if !item.meta.is_empty() {
            model_meta.insert(item.id.clone(), item.meta);
        }
        models.push(item.id);
    }
    let default_model = models.first().cloned().unwrap_or_default();
    let name = friendly_local_name(port, process_name);
    let source_label = match process_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(proc_name) => format!("本机端口 :{port} ({proc_name})"),
        None => format!("本机端口 :{port}"),
    };

    DiscoveredProvider {
        fingerprint: normalize_base_url_key(base_url),
        kind: DiscoveryKind::LocalProxy,
        source_label,
        name,
        base_url: base_url.to_string(),
        api_key: if requires_api_key {
            String::new()
        } else {
            LOCAL_MANAGED_API_KEY.to_string()
        },
        model: default_model,
        protocol: "openai_chat".to_string(),
        category: "custom".to_string(),
        models,
        model_meta,
        haiku_model: None,
        sonnet_model: None,
        opus_model: None,
        website_url: String::new(),
        notes: String::new(),
        requires_api_key,
        auto_import_eligible: !requires_api_key,
        already_configured: false,
        dismissed: false,
    }
}

// ---------------------------------------------------------------------------
// Layer 2: Existing CLI/GUI tool configs & environment variables
// ---------------------------------------------------------------------------

fn scan_tool_configs(
    user_home: &Path,
    app_data_dir: Option<&Path>,
    env_map: &HashMap<String, String>,
    self_ports: &HashSet<u16>,
) -> Vec<DiscoveredProvider> {
    let mut out = Vec::new();
    if let Some(c) = scan_claude_settings(user_home, self_ports) {
        out.push(c);
    }
    out.extend(scan_codex_config(user_home, env_map, self_ports));
    out.extend(scan_antigravity_settings(user_home, self_ports));
    out.extend(scan_deepseek_harness(user_home, app_data_dir, self_ports));
    out.extend(scan_cc_switch(user_home, self_ports));
    out.extend(scan_claude_code_router(user_home, self_ports));
    out.extend(scan_opencode(user_home, self_ports));
    out.extend(scan_env_vars(env_map, self_ports));
    out
}

fn scan_claude_settings(
    user_home: &Path,
    self_ports: &HashSet<u16>,
) -> Option<DiscoveredProvider> {
    let path = user_home.join(".claude").join("settings.json");
    let raw = std::fs::read_to_string(&path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let env = val.get("env")?.as_object()?;
    let base_url = env
        .get("ANTHROPIC_BASE_URL")
        .and_then(serde_json::Value::as_str)?
        .trim()
        .to_string();
    if !is_valid_http_url(&base_url) || is_wireloom_url(&base_url, self_ports) {
        return None;
    }
    let api_key = env
        .get("ANTHROPIC_AUTH_TOKEN")
        .or_else(|| env.get("ANTHROPIC_API_KEY"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if is_placeholder_wireloom_token(&api_key) {
        return None;
    }
    let model = val
        .get("model")
        .and_then(serde_json::Value::as_str)
        .or_else(|| env.get("ANTHROPIC_MODEL").and_then(serde_json::Value::as_str))
        .unwrap_or("")
        .trim()
        .to_string();
    let haiku = env
        .get("ANTHROPIC_DEFAULT_HAIKU_MODEL")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let sonnet = env
        .get("ANTHROPIC_DEFAULT_SONNET_MODEL")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let opus = env
        .get("ANTHROPIC_DEFAULT_OPUS_MODEL")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let name = format!("Claude Code ({})", host_label(&base_url));
    let requires_api_key = api_key.is_empty() && !is_loopback_url(&base_url);
    Some(DiscoveredProvider {
        fingerprint: normalize_base_url_key(&base_url),
        kind: DiscoveryKind::ToolConfig,
        source_label: "Claude Code (~/.claude/settings.json)".to_string(),
        name,
        base_url,
        api_key,
        model: if !model.is_empty() {
            model
        } else {
            sonnet.clone().or_else(|| opus.clone()).unwrap_or_default()
        },
        protocol: "anthropic".to_string(),
        category: "third_party".to_string(),
        models: Vec::new(),
        model_meta: BTreeMap::new(),
        haiku_model: haiku,
        sonnet_model: sonnet,
        opus_model: opus,
        website_url: String::new(),
        notes: String::new(),
        requires_api_key,
        auto_import_eligible: false,
        already_configured: false,
        dismissed: false,
    })
}

fn scan_codex_config(
    user_home: &Path,
    env_map: &HashMap<String, String>,
    self_ports: &HashSet<u16>,
) -> Vec<DiscoveredProvider> {
    let codex_dir = user_home.join(".codex");
    let raw = match std::fs::read_to_string(codex_dir.join("config.toml")) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let doc = match raw.parse::<toml_edit::DocumentMut>() {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };

    let auth_json: Option<serde_json::Value> = std::fs::read_to_string(codex_dir.join("auth.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    let auth_openai_key = auth_json
        .as_ref()
        .and_then(|v| v.get("OPENAI_API_KEY"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_placeholder_wireloom_token(s))
        .map(str::to_string);

    let active_provider_key = doc
        .get("model_provider")
        .and_then(|i| i.as_str())
        .unwrap_or("");
    let top_model = doc
        .get("model")
        .and_then(|i| i.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let Some(providers_tbl) = doc.get("model_providers").and_then(|i| i.as_table()) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for (key, item) in providers_tbl.iter() {
        if key.eq_ignore_ascii_case("agent-hub") || key.eq_ignore_ascii_case("wireloom") {
            continue;
        }
        let Some(tbl) = item.as_table() else {
            continue;
        };
        let Some(base_url) = tbl
            .get("base_url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| is_valid_http_url(s))
        else {
            continue;
        };
        if is_wireloom_url(base_url, self_ports) {
            continue;
        }

        let bearer = tbl
            .get("experimental_bearer_token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if bearer
            .as_deref()
            .is_some_and(is_placeholder_wireloom_token)
        {
            continue;
        }
        let env_key_name = tbl
            .get("env_key")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let env_key_val = env_key_name.and_then(|k| {
            env_map
                .get(k)
                .cloned()
                .or_else(|| {
                    auth_json
                        .as_ref()
                        .and_then(|v| v.get(k))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                })
                .filter(|s| !s.trim().is_empty() && !is_placeholder_wireloom_token(s))
        });
        let api_key = bearer
            .or(env_key_val)
            .or_else(|| {
                if key == active_provider_key {
                    auth_openai_key.clone()
                } else {
                    None
                }
            })
            .unwrap_or_default();

        let wire_api = tbl
            .get("wire_api")
            .and_then(|v| v.as_str())
            .unwrap_or("responses");
        let protocol = if wire_api.eq_ignore_ascii_case("responses") {
            "openai_responses"
        } else {
            "openai_chat"
        };
        let display = tbl
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|n| format!("Codex · {n}"))
            .unwrap_or_else(|| format!("Codex · {key}"));

        let requires_api_key = api_key.is_empty() && !is_loopback_url(base_url);
        out.push(DiscoveredProvider {
            fingerprint: normalize_base_url_key(base_url),
            kind: DiscoveryKind::ToolConfig,
            source_label: format!("Codex (~/.codex/config.toml · {key})"),
            name: display,
            base_url: base_url.to_string(),
            api_key,
            model: if key == active_provider_key {
                top_model.clone()
            } else {
                String::new()
            },
            protocol: protocol.to_string(),
            category: "third_party".to_string(),
            models: Vec::new(),
            model_meta: BTreeMap::new(),
            haiku_model: None,
            sonnet_model: None,
            opus_model: None,
            website_url: String::new(),
            notes: String::new(),
            requires_api_key,
            auto_import_eligible: false,
            already_configured: false,
            dismissed: false,
        });
    }
    out
}

fn scan_antigravity_settings(
    user_home: &Path,
    self_ports: &HashSet<u16>,
) -> Vec<DiscoveredProvider> {
    let paths = [
        (
            user_home
                .join(".gemini")
                .join("antigravity")
                .join("settings.json"),
            "Antigravity (~/.gemini/antigravity/settings.json)",
        ),
        (
            user_home.join(".antigravity").join("settings.json"),
            "Antigravity (~/.antigravity/settings.json)",
        ),
    ];
    let mut out = Vec::new();
    for (path, label) in paths {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(gw) = val.get("llmGateway") else {
            continue;
        };
        let Some(base_url) = gw
            .get("url")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| is_valid_http_url(s))
        else {
            continue;
        };
        if is_wireloom_url(base_url, self_ports) {
            continue;
        }
        let api_key = gw
            .get("apiKey")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if is_placeholder_wireloom_token(&api_key) {
            continue;
        }
        let model = val
            .get("models")
            .and_then(|m| m.get("default"))
            .and_then(serde_json::Value::as_str)
            .or_else(|| gw.get("model").and_then(serde_json::Value::as_str))
            .unwrap_or("")
            .trim()
            .to_string();
        let requires_api_key = api_key.is_empty() && !is_loopback_url(base_url);
        out.push(DiscoveredProvider {
            fingerprint: normalize_base_url_key(base_url),
            kind: DiscoveryKind::ToolConfig,
            source_label: label.to_string(),
            name: format!("Antigravity ({})", host_label(base_url)),
            base_url: base_url.to_string(),
            api_key,
            model,
            protocol: "openai_chat".to_string(),
            category: "third_party".to_string(),
            models: Vec::new(),
            model_meta: BTreeMap::new(),
            haiku_model: None,
            sonnet_model: None,
            opus_model: None,
            website_url: String::new(),
            notes: String::new(),
            requires_api_key,
            auto_import_eligible: false,
            already_configured: false,
            dismissed: false,
        });
    }
    out
}

fn scan_deepseek_harness(
    user_home: &Path,
    app_data_dir: Option<&Path>,
    self_ports: &HashSet<u16>,
) -> Vec<DiscoveredProvider> {
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(app_data) = app_data_dir {
        paths.push(app_data.join("DeepSeek Harness").join("llm-pi-ai"));
    }
    paths.push(
        user_home
            .join(".config")
            .join("DeepSeek Harness")
            .join("llm-pi-ai"),
    );

    let mut out = Vec::new();
    let mut visited = HashSet::new();
    for path in paths {
        if !visited.insert(path.clone()) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(providers) = val.get("providers").and_then(serde_json::Value::as_object) else {
            continue;
        };
        for (key, entry) in providers {
            if key.eq_ignore_ascii_case("agent-hub") || key.eq_ignore_ascii_case("wireloom") {
                continue;
            }
            let Some(base_url) = entry
                .get("baseUrl")
                .or_else(|| entry.get("base_url"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| is_valid_http_url(s))
            else {
                continue;
            };
            if is_wireloom_url(base_url, self_ports) {
                continue;
            }
            let api_key = entry
                .get("apiKey")
                .or_else(|| entry.get("api_key"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if is_placeholder_wireloom_token(&api_key) {
                continue;
            }
            let api = entry
                .get("api")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let protocol = match api {
                "anthropic-messages" => "anthropic",
                "openai-responses" => "openai_responses",
                _ => "openai_chat",
            };
            let models: Vec<String> = entry
                .get("models")
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| {
                            m.as_str()
                                .or_else(|| m.get("id").and_then(serde_json::Value::as_str))
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let requires_api_key = api_key.is_empty() && !is_loopback_url(base_url);
            out.push(DiscoveredProvider {
                fingerprint: normalize_base_url_key(base_url),
                kind: DiscoveryKind::ToolConfig,
                source_label: format!("DeepSeek Harness (llm-pi-ai · {key})"),
                name: format!("DeepSeek Harness · {key}"),
                base_url: base_url.to_string(),
                api_key,
                model: models.first().cloned().unwrap_or_default(),
                protocol: protocol.to_string(),
                category: "third_party".to_string(),
                models,
                model_meta: BTreeMap::new(),
                haiku_model: None,
                sonnet_model: None,
                opus_model: None,
                website_url: String::new(),
                notes: String::new(),
                requires_api_key,
                auto_import_eligible: false,
                already_configured: false,
                dismissed: false,
            });
        }
    }
    out
}

fn scan_cc_switch(user_home: &Path, self_ports: &HashSet<u16>) -> Vec<DiscoveredProvider> {
    let dir = user_home.join(".cc-switch");
    let mut out = Vec::new();

    // 1. SQLite store (`~/.cc-switch/cc-switch.db`)
    let db_path = dir.join("cc-switch.db");
    if db_path.exists() {
        out.extend(scan_cc_switch_sqlite(&db_path, self_ports));
    }

    // 2. Legacy JSON store (`~/.cc-switch/config.json`)
    let json_path = dir.join("config.json");
    if let Ok(raw) = std::fs::read_to_string(&json_path) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
            for section in ["claude", "codex", "gemini"] {
                if let Some(providers) = val
                    .get(section)
                    .and_then(|s| s.get("providers"))
                    .and_then(serde_json::Value::as_object)
                {
                    for (_id, entry) in providers {
                        if let Some(c) = parse_cc_switch_entry(
                            entry,
                            section,
                            "CC Switch (~/.cc-switch/config.json)",
                            self_ports,
                        ) {
                            out.push(c);
                        }
                    }
                }
            }
        }
    }
    out
}

fn scan_cc_switch_sqlite(db_path: &Path, self_ports: &HashSet<u16>) -> Vec<DiscoveredProvider> {
    let Ok(conn) =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return Vec::new();
    };
    let mut cols = HashSet::new();
    if let Ok(mut stmt) = conn.prepare("PRAGMA table_info(providers)") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
            for col in rows.flatten() {
                cols.insert(col);
            }
        }
    }
    if !cols.contains("settings_config") {
        return Vec::new();
    }
    let name_expr = if cols.contains("name") { "name" } else { "''" };
    let app_expr = if cols.contains("app_type") {
        "app_type"
    } else {
        "'claude'"
    };
    let website_expr = if cols.contains("website_url") {
        "COALESCE(website_url, '')"
    } else {
        "''"
    };
    let notes_expr = if cols.contains("notes") {
        "COALESCE(notes, '')"
    } else {
        "''"
    };
    let category_expr = if cols.contains("category") {
        "COALESCE(category, '')"
    } else {
        "''"
    };
    let sql = format!(
        "SELECT {name_expr}, {app_expr}, settings_config, {website_expr}, {notes_expr}, {category_expr} FROM providers"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0).unwrap_or_default(),
            r.get::<_, String>(1).unwrap_or_default(),
            r.get::<_, String>(2).unwrap_or_default(),
            r.get::<_, String>(3).unwrap_or_default(),
            r.get::<_, String>(4).unwrap_or_default(),
            r.get::<_, String>(5).unwrap_or_default(),
        ))
    }) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for row in rows.flatten() {
        let (name, app_type, settings_raw, website_url, notes, category) = row;
        let Ok(settings_val) = serde_json::from_str::<serde_json::Value>(&settings_raw) else {
            continue;
        };
        let wrapped = serde_json::json!({
            "name": name,
            "settingsConfig": settings_val,
            "websiteUrl": website_url,
            "notes": notes,
            "category": category,
        });
        if let Some(c) = parse_cc_switch_entry(
            &wrapped,
            &app_type,
            "CC Switch (~/.cc-switch/cc-switch.db)",
            self_ports,
        ) {
            out.push(c);
        }
    }
    out
}

fn parse_cc_switch_entry(
    entry: &serde_json::Value,
    app_type: &str,
    source_label: &str,
    self_ports: &HashSet<u16>,
) -> Option<DiscoveredProvider> {
    let settings = entry
        .get("settingsConfig")
        .or_else(|| entry.get("settings_config"))?;
    let name_raw = entry
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim();
    let website_url = entry
        .get("websiteUrl")
        .or_else(|| entry.get("website_url"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let notes = entry
        .get("notes")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let category = entry
        .get("category")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("third_party")
        .trim()
        .to_string();

    // Claude shape: `{ env: { ANTHROPIC_BASE_URL, ANTHROPIC_AUTH_TOKEN, ... }, model }`
    if let Some(env) = settings.get("env").and_then(serde_json::Value::as_object) {
        let base_url = env
            .get("ANTHROPIC_BASE_URL")
            .or_else(|| env.get("OPENAI_BASE_URL"))
            .and_then(serde_json::Value::as_str)?
            .trim()
            .to_string();
        if !is_valid_http_url(&base_url) || is_wireloom_url(&base_url, self_ports) {
            return None;
        }
        let api_key = env
            .get("ANTHROPIC_AUTH_TOKEN")
            .or_else(|| env.get("ANTHROPIC_API_KEY"))
            .or_else(|| env.get("OPENAI_API_KEY"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if is_placeholder_wireloom_token(&api_key) {
            return None;
        }
        let model = settings
            .get("model")
            .and_then(serde_json::Value::as_str)
            .or_else(|| env.get("ANTHROPIC_MODEL").and_then(serde_json::Value::as_str))
            .unwrap_or("")
            .trim()
            .to_string();
        let haiku = env
            .get("ANTHROPIC_DEFAULT_HAIKU_MODEL")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let sonnet = env
            .get("ANTHROPIC_DEFAULT_SONNET_MODEL")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let opus = env
            .get("ANTHROPIC_DEFAULT_OPUS_MODEL")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let protocol = if env.contains_key("ANTHROPIC_BASE_URL")
            || app_type.eq_ignore_ascii_case("claude")
        {
            "anthropic"
        } else {
            "openai_chat"
        };
        let display = if !name_raw.is_empty() {
            name_raw.to_string()
        } else {
            format!("CC Switch ({})", host_label(&base_url))
        };
        let requires_api_key = api_key.is_empty() && !is_loopback_url(&base_url);
        return Some(DiscoveredProvider {
            fingerprint: normalize_base_url_key(&base_url),
            kind: DiscoveryKind::ToolConfig,
            source_label: source_label.to_string(),
            name: display,
            base_url,
            api_key,
            model: if !model.is_empty() {
                model
            } else {
                sonnet.clone().or_else(|| opus.clone()).unwrap_or_default()
            },
            protocol: protocol.to_string(),
            category: if category.is_empty() {
                "third_party".to_string()
            } else {
                category
            },
            models: Vec::new(),
            model_meta: BTreeMap::new(),
            haiku_model: haiku,
            sonnet_model: sonnet,
            opus_model: opus,
            website_url,
            notes,
            requires_api_key,
            auto_import_eligible: false,
            already_configured: false,
            dismissed: false,
        });
    }

    // Codex shape in cc-switch: `{ auth: { OPENAI_API_KEY }, config: "<toml string>" }`
    if let Some(toml_str) = settings.get("config").and_then(serde_json::Value::as_str) {
        let doc = toml_str.parse::<toml_edit::DocumentMut>().ok()?;
        let active_key = doc.get("model_provider").and_then(|v| v.as_str());
        let top_model = doc
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let tbl = doc.get("model_providers").and_then(|v| v.as_table())?;
        let prov_tbl = active_key
            .and_then(|k| tbl.get(k).and_then(|v| v.as_table()))
            .or_else(|| tbl.iter().find_map(|(_, v)| v.as_table()))?;
        let base_url = prov_tbl
            .get("base_url")
            .and_then(|v| v.as_str())?
            .trim()
            .to_string();
        if !is_valid_http_url(&base_url) || is_wireloom_url(&base_url, self_ports) {
            return None;
        }
        let api_key = settings
            .get("auth")
            .and_then(|a| a.get("OPENAI_API_KEY"))
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                prov_tbl
                    .get("experimental_bearer_token")
                    .and_then(|v| v.as_str())
            })
            .unwrap_or("")
            .trim()
            .to_string();
        if is_placeholder_wireloom_token(&api_key) {
            return None;
        }
        let wire_api = prov_tbl
            .get("wire_api")
            .and_then(|v| v.as_str())
            .unwrap_or("responses");
        let protocol = if wire_api.eq_ignore_ascii_case("responses") {
            "openai_responses"
        } else {
            "openai_chat"
        };
        let display = if !name_raw.is_empty() {
            name_raw.to_string()
        } else {
            format!("CC Switch Codex ({})", host_label(&base_url))
        };
        let requires_api_key = api_key.is_empty() && !is_loopback_url(&base_url);
        return Some(DiscoveredProvider {
            fingerprint: normalize_base_url_key(&base_url),
            kind: DiscoveryKind::ToolConfig,
            source_label: source_label.to_string(),
            name: display,
            base_url,
            api_key,
            model: top_model,
            protocol: protocol.to_string(),
            category: if category.is_empty() {
                "third_party".to_string()
            } else {
                category
            },
            models: Vec::new(),
            model_meta: BTreeMap::new(),
            haiku_model: None,
            sonnet_model: None,
            opus_model: None,
            website_url,
            notes,
            requires_api_key,
            auto_import_eligible: false,
            already_configured: false,
            dismissed: false,
        });
    }

    None
}

fn scan_claude_code_router(user_home: &Path, self_ports: &HashSet<u16>) -> Vec<DiscoveredProvider> {
    let path = user_home.join(".claude-code-router").join("config.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    let Some(arr) = val
        .get("Providers")
        .or_else(|| val.get("providers"))
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in arr {
        let Some(base_url) = entry
            .get("api_base_url")
            .or_else(|| entry.get("base_url"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| is_valid_http_url(s))
        else {
            continue;
        };
        // Strip `/chat/completions` if CCR stored the full endpoint URL.
        let clean_url = base_url
            .trim_end_matches('/')
            .strip_suffix("/chat/completions")
            .unwrap_or(base_url.trim_end_matches('/'))
            .to_string();
        if is_wireloom_url(&clean_url, self_ports) {
            continue;
        }
        let api_key = entry
            .get("api_key")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if is_placeholder_wireloom_token(&api_key) {
            continue;
        }
        let name = entry
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|n| format!("CCR · {n}"))
            .unwrap_or_else(|| format!("Claude Code Router ({})", host_label(&clean_url)));
        let models: Vec<String> = entry
            .get("models")
            .and_then(serde_json::Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let requires_api_key = api_key.is_empty() && !is_loopback_url(&clean_url);
        out.push(DiscoveredProvider {
            fingerprint: normalize_base_url_key(&clean_url),
            kind: DiscoveryKind::ToolConfig,
            source_label: "Claude Code Router (~/.claude-code-router/config.json)".to_string(),
            name,
            base_url: clean_url,
            api_key,
            model: models.first().cloned().unwrap_or_default(),
            protocol: "openai_chat".to_string(),
            category: "third_party".to_string(),
            models,
            model_meta: BTreeMap::new(),
            haiku_model: None,
            sonnet_model: None,
            opus_model: None,
            website_url: String::new(),
            notes: String::new(),
            requires_api_key,
            auto_import_eligible: false,
            already_configured: false,
            dismissed: false,
        });
    }
    out
}

fn scan_opencode(user_home: &Path, self_ports: &HashSet<u16>) -> Vec<DiscoveredProvider> {
    let config_path = user_home
        .join(".config")
        .join("opencode")
        .join("opencode.json");
    let Ok(raw) = std::fs::read_to_string(&config_path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    let auth_val: Option<serde_json::Value> = std::fs::read_to_string(
        user_home
            .join(".local")
            .join("share")
            .join("opencode")
            .join("auth.json"),
    )
    .ok()
    .and_then(|s| serde_json::from_str(&s).ok());

    let Some(providers) = val.get("provider").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (id, entry) in providers {
        let options = entry.get("options");
        let Some(base_url) = options
            .and_then(|o| o.get("baseURL").or_else(|| o.get("baseUrl")))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| is_valid_http_url(s))
        else {
            continue;
        };
        if is_wireloom_url(base_url, self_ports) {
            continue;
        }
        let api_key = options
            .and_then(|o| o.get("apiKey"))
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                auth_val
                    .as_ref()
                    .and_then(|a| a.get(id))
                    .and_then(|e| e.get("key"))
                    .and_then(serde_json::Value::as_str)
            })
            .unwrap_or("")
            .trim()
            .to_string();
        if is_placeholder_wireloom_token(&api_key) {
            continue;
        }
        let models: Vec<String> = entry
            .get("models")
            .and_then(serde_json::Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        let name = entry
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|n| format!("OpenCode · {n}"))
            .unwrap_or_else(|| format!("OpenCode · {id}"));
        let requires_api_key = api_key.is_empty() && !is_loopback_url(base_url);
        out.push(DiscoveredProvider {
            fingerprint: normalize_base_url_key(base_url),
            kind: DiscoveryKind::ToolConfig,
            source_label: format!("OpenCode (~/.config/opencode/opencode.json · {id})"),
            name,
            base_url: base_url.to_string(),
            api_key,
            model: models.first().cloned().unwrap_or_default(),
            protocol: "openai_chat".to_string(),
            category: "third_party".to_string(),
            models,
            model_meta: BTreeMap::new(),
            haiku_model: None,
            sonnet_model: None,
            opus_model: None,
            website_url: String::new(),
            notes: String::new(),
            requires_api_key,
            auto_import_eligible: false,
            already_configured: false,
            dismissed: false,
        });
    }
    out
}

fn scan_env_vars(
    env_map: &HashMap<String, String>,
    self_ports: &HashSet<u16>,
) -> Vec<DiscoveredProvider> {
    let mut out = Vec::new();
    let specs: &[(&str, &[&str], Option<&str>, &str, &str)] = &[
        (
            "OPENAI_BASE_URL",
            &["OPENAI_API_KEY"],
            Some("OPENAI_MODEL"),
            "openai_chat",
            "环境变量 OPENAI_BASE_URL",
        ),
        (
            "ANTHROPIC_BASE_URL",
            &["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"],
            Some("ANTHROPIC_MODEL"),
            "anthropic",
            "环境变量 ANTHROPIC_BASE_URL",
        ),
        (
            "AGY_LLM_GATEWAY_URL",
            &["AGY_LLM_GATEWAY_API_KEY"],
            None,
            "openai_chat",
            "环境变量 AGY_LLM_GATEWAY_URL",
        ),
    ];

    for (url_key, key_vars, model_var, protocol, source_label) in specs {
        let Some(base_url) = env_map
            .get(*url_key)
            .map(|s| s.trim())
            .filter(|s| is_valid_http_url(s))
        else {
            continue;
        };
        if is_wireloom_url(base_url, self_ports) {
            continue;
        }
        let api_key = key_vars
            .iter()
            .find_map(|k| env_map.get(*k))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if is_placeholder_wireloom_token(&api_key) {
            continue;
        }
        let model = model_var
            .and_then(|k| env_map.get(k))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let requires_api_key = api_key.is_empty() && !is_loopback_url(base_url);
        out.push(DiscoveredProvider {
            fingerprint: normalize_base_url_key(base_url),
            kind: DiscoveryKind::EnvVar,
            source_label: (*source_label).to_string(),
            name: format!("环境配置 ({})", host_label(base_url)),
            base_url: base_url.to_string(),
            api_key,
            model,
            protocol: (*protocol).to_string(),
            category: "third_party".to_string(),
            models: Vec::new(),
            model_meta: BTreeMap::new(),
            haiku_model: None,
            sonnet_model: None,
            opus_model: None,
            website_url: String::new(),
            notes: String::new(),
            requires_api_key,
            auto_import_eligible: false,
            already_configured: false,
            dismissed: false,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Layer 3: `~/.agent-hub/providers.d/*.json` external drop-in declarations
// ---------------------------------------------------------------------------

fn scan_dropin_dir(agent_hub_dir: &Path, self_ports: &HashSet<u16>) -> Vec<DiscoveredProvider> {
    let dropin_dir = agent_hub_dir.join("providers.d");
    let Ok(entries) = std::fs::read_dir(&dropin_dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        })
        .collect();
    files.sort();

    let mut out = Vec::new();
    for path in files {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown.json")
            .to_string();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let items: Vec<&serde_json::Value> = if let Some(arr) = val.as_array() {
            arr.iter().collect()
        } else if let Some(arr) = val.get("providers").and_then(serde_json::Value::as_array) {
            arr.iter().collect()
        } else if val.is_object() {
            vec![&val]
        } else {
            Vec::new()
        };

        for item in items {
            if let Some(c) = parse_dropin_entry(item, &file_name, self_ports) {
                out.push(c);
            }
        }
    }
    out
}

fn parse_dropin_entry(
    entry: &serde_json::Value,
    file_name: &str,
    self_ports: &HashSet<u16>,
) -> Option<DiscoveredProvider> {
    let base_url = entry
        .get("base_url")
        .or_else(|| entry.get("baseUrl"))
        .and_then(serde_json::Value::as_str)?
        .trim()
        .to_string();
    if !is_valid_http_url(&base_url) || is_wireloom_url(&base_url, self_ports) {
        return None;
    }
    let api_key = entry
        .get("api_key")
        .or_else(|| entry.get("apiKey"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if is_placeholder_wireloom_token(&api_key) {
        return None;
    }
    let name = entry
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("扩展声明 ({})", host_label(&base_url)));
    let model = entry
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let protocol = entry
        .get("protocol")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("openai_chat")
        .trim()
        .to_string();
    let category = entry
        .get("category")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("custom")
        .trim()
        .to_string();
    let models: Vec<String> = entry
        .get("models")
        .and_then(serde_json::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let haiku = entry
        .get("haiku_model")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let sonnet = entry
        .get("sonnet_model")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let opus = entry
        .get("opus_model")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let website_url = entry
        .get("website_url")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let notes = entry
        .get("notes")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let requires_api_key = api_key.is_empty() && !is_loopback_url(&base_url);
    Some(DiscoveredProvider {
        fingerprint: normalize_base_url_key(&base_url),
        kind: DiscoveryKind::DropInFile,
        source_label: format!("providers.d/{file_name}"),
        name,
        base_url,
        api_key: if api_key.is_empty() && !requires_api_key {
            LOCAL_MANAGED_API_KEY.to_string()
        } else {
            api_key
        },
        model: if !model.is_empty() {
            model
        } else {
            models.first().cloned().unwrap_or_default()
        },
        protocol,
        category,
        models,
        model_meta: BTreeMap::new(),
        haiku_model: haiku,
        sonnet_model: sonnet,
        opus_model: opus,
        website_url,
        notes,
        requires_api_key,
        // Drop-in files explicitly declared in ~/.agent-hub/providers.d/ are
        // eligible for automatic import as long as credentials are present (or loopback).
        auto_import_eligible: !requires_api_key,
        already_configured: false,
        dismissed: false,
    })
}

// ---------------------------------------------------------------------------
// Cross-layer merging & live key enrichment
// ---------------------------------------------------------------------------

fn merge_candidates(items: Vec<DiscoveredProvider>) -> Vec<DiscoveredProvider> {
    let mut by_fp: BTreeMap<String, DiscoveredProvider> = BTreeMap::new();
    for item in items {
        if item.fingerprint.is_empty() {
            continue;
        }
        match by_fp.get_mut(&item.fingerprint) {
            None => {
                by_fp.insert(item.fingerprint.clone(), item);
            }
            Some(existing) => {
                merge_into(existing, item);
            }
        }
    }
    by_fp.into_values().collect()
}

fn merge_into(dst: &mut DiscoveredProvider, src: DiscoveredProvider) {
    // Prefer DropInFile > LocalProxy > ToolConfig > EnvVar for primary identity,
    // while enriching missing credentials, live models, and tier mappings from both.
    let src_more_authoritative = matches!(
        (dst.kind, src.kind),
        (DiscoveryKind::EnvVar, _)
            | (DiscoveryKind::ToolConfig, DiscoveryKind::LocalProxy)
            | (DiscoveryKind::ToolConfig, DiscoveryKind::DropInFile)
            | (DiscoveryKind::LocalProxy, DiscoveryKind::DropInFile)
    );
    if src_more_authoritative {
        dst.kind = src.kind;
        if !src.name.trim().is_empty() {
            dst.name = src.name;
        }
        if !src.base_url.trim().is_empty() {
            dst.base_url = src.base_url;
        }
        if !src.source_label.is_empty() && !dst.source_label.contains(&src.source_label) {
            dst.source_label = format!("{} + {}", src.source_label, dst.source_label);
        }
    } else if !src.source_label.is_empty() && !dst.source_label.contains(&src.source_label) {
        dst.source_label = format!("{} + {}", dst.source_label, src.source_label);
    }

    // Prefer a real API key over empty / placeholder.
    let dst_has_real_key = !dst.api_key.is_empty() && dst.api_key != LOCAL_MANAGED_API_KEY;
    let src_has_real_key = !src.api_key.is_empty() && src.api_key != LOCAL_MANAGED_API_KEY;
    if !dst_has_real_key && src_has_real_key {
        dst.api_key = src.api_key;
        dst.requires_api_key = false;
    } else if dst.api_key.is_empty() && !src.api_key.is_empty() {
        dst.api_key = src.api_key;
    }

    // Live model catalog wins when present.
    if dst.models.is_empty() && !src.models.is_empty() {
        dst.models = src.models;
        dst.model_meta = src.model_meta;
    } else {
        for (k, v) in src.model_meta {
            dst.model_meta.entry(k).or_insert(v);
        }
    }

    if dst.model.trim().is_empty() && !src.model.trim().is_empty() {
        dst.model = src.model;
    }
    if dst.haiku_model.is_none() {
        dst.haiku_model = src.haiku_model;
    }
    if dst.sonnet_model.is_none() {
        dst.sonnet_model = src.sonnet_model;
    }
    if dst.opus_model.is_none() {
        dst.opus_model = src.opus_model;
    }
    if dst.website_url.is_empty() && !src.website_url.is_empty() {
        dst.website_url = src.website_url;
    }
    if dst.notes.is_empty() && !src.notes.is_empty() {
        dst.notes = src.notes;
    }
    if dst.protocol == "openai_chat" && src.protocol != "openai_chat" && !src.protocol.is_empty() {
        dst.protocol = src.protocol;
    }

    dst.auto_import_eligible =
        (dst.auto_import_eligible || src.auto_import_eligible) && !dst.requires_api_key;
}

async fn enrich_loopback_candidates_with_key(candidates: &mut [DiscoveredProvider]) {
    let client = match reqwest::Client::builder()
        .no_proxy()
        .timeout(LOCAL_PROBE_TIMEOUT)
        .connect_timeout(Duration::from_millis(300))
        .build()
    {
        Ok(c) => c,
        Err(_) => return,
    };

    for cand in candidates.iter_mut() {
        if !cand.models.is_empty() || !is_loopback_url(&cand.base_url) || cand.api_key.is_empty() {
            continue;
        }
        if let Some(catalog) = fetch_loopback_models(&client, &cand.base_url, &cand.api_key).await {
            apply_fetched_catalog(cand, catalog);
        }
    }
}

async fn enrich_dropin_loopback_models(candidates: &mut [DiscoveredProvider]) {
    let client = match reqwest::Client::builder()
        .no_proxy()
        .timeout(LOCAL_PROBE_TIMEOUT)
        .connect_timeout(Duration::from_millis(300))
        .build()
    {
        Ok(c) => c,
        Err(_) => return,
    };

    for cand in candidates.iter_mut() {
        if cand.kind != DiscoveryKind::DropInFile
            || !cand.models.is_empty()
            || !is_loopback_url(&cand.base_url)
        {
            continue;
        }
        if let Some(catalog) = fetch_loopback_models(&client, &cand.base_url, &cand.api_key).await {
            apply_fetched_catalog(cand, catalog);
        }
    }
}

async fn fetch_loopback_models(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
) -> Option<Vec<FetchedModel>> {
    let trimmed = base_url.trim_end_matches('/');
    let urls = if trimmed.ends_with("/v1") {
        vec![format!("{trimmed}/models")]
    } else {
        vec![format!("{trimmed}/v1/models"), format!("{trimmed}/models")]
    };
    for url in urls {
        let mut req = client.get(&url);
        if !api_key.is_empty() {
            req = req.bearer_auth(api_key);
        }
        let Ok(resp) = req.send().await else {
            continue;
        };
        if resp.headers().contains_key(WIRELOOM_PROXY_HEADER) || !resp.status().is_success() {
            continue;
        }
        let Ok(body) = resp.json::<serde_json::Value>().await else {
            continue;
        };
        if let Ok(catalog) = parse_models_catalog_value(&body) {
            if !catalog.is_empty() {
                return Some(catalog);
            }
        }
    }
    None
}

fn apply_fetched_catalog(cand: &mut DiscoveredProvider, catalog: Vec<FetchedModel>) {
    for item in catalog {
        if !item.meta.is_empty() {
            cand.model_meta.insert(item.id.clone(), item.meta);
        }
        cand.models.push(item.id);
    }
    if cand.model.trim().is_empty() {
        cand.model = cand.models.first().cloned().unwrap_or_default();
    }
}

fn host_label(url: &str) -> String {
    reqwest::Url::parse(url.trim())
        .ok()
        .and_then(|u| {
            let host = u.host_str()?.to_string();
            Some(match u.port() {
                Some(p) => format!("{host}:{p}"),
                None => host,
            })
        })
        .unwrap_or_else(|| url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::{Json, Router};
    use serde_json::json;
    use tokio::net::TcpListener;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("agent-hub-test-discovery-{tag}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn normalizes_loopback_and_v1_fingerprints() {
        assert_eq!(
            normalize_base_url_key("http://localhost:11434/v1/"),
            "http://127.0.0.1:11434"
        );
        assert_eq!(
            normalize_base_url_key("http://127.0.0.1:11434"),
            "http://127.0.0.1:11434"
        );
        assert_eq!(
            normalize_base_url_key("http://[::1]:15721/v1"),
            "http://127.0.0.1:15721"
        );
        assert_eq!(
            normalize_base_url_key("https://open.bigmodel.cn/api/paas/v4/"),
            "https://open.bigmodel.cn/api/paas/v4"
        );
    }

    #[test]
    fn parses_windows_netstat_and_tasklist() {
        let netstat = "\
Active Connections

  Proto  Local Address          Foreign Address        State           PID
  TCP    0.0.0.0:135            0.0.0.0:0              LISTENING       900
  TCP    127.0.0.1:15721        0.0.0.0:0              LISTENING       23140
  TCP    127.0.0.1:11434        0.0.0.0:0              LISTENING       8888
  TCP    192.168.1.10:8080      0.0.0.0:0              LISTENING       7777
  TCP    127.0.0.1:15721        127.0.0.1:52100        ESTABLISHED     23140
";
        let pairs = parse_windows_netstat(netstat);
        assert_eq!(pairs, vec![(135, 900), (15721, 23140), (11434, 8888)]);

        let tasklist = "\
\"svchost.exe\",\"900\",\"Services\",\"0\",\"12,000 K\"
\"codemaker-hub-gui.exe\",\"23140\",\"Console\",\"1\",\"85,000 K\"
\"ollama.exe\",\"8888\",\"Console\",\"1\",\"42,000 K\"
";
        let names = parse_windows_tasklist(tasklist);
        assert_eq!(
            names.get(&23140).map(String::as_str),
            Some("codemaker-hub-gui.exe")
        );
        assert_eq!(names.get(&8888).map(String::as_str), Some("ollama.exe"));
        assert!(is_blacklisted_process("svchost.exe"));
        assert!(!is_blacklisted_process("codemaker-hub-gui.exe"));
    }

    #[test]
    fn parses_unix_lsof_and_linux_ss() {
        let lsof = "\
COMMAND   PID USER   FD   TYPE DEVICE SIZE/OFF NODE NAME
ollama   1234 user    3u  IPv4 0x1234      0t0  TCP 127.0.0.1:11434 (LISTEN)
node     5678 user   12u  IPv6 0x5678      0t0  TCP *:3456 (LISTEN)
";
        let parsed = parse_unix_lsof(lsof);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].port, 11434);
        assert_eq!(parsed[0].process_name.as_deref(), Some("ollama"));
        assert_eq!(parsed[1].port, 3456);

        let ss = "\
State  Recv-Q Send-Q Local Address:Port Peer Address:Port Process
LISTEN 0      128    127.0.0.1:8000     0.0.0.0:*         users:((\"vllm\",pid=99,fd=5))
";
        let parsed_ss = parse_linux_ss(ss);
        assert_eq!(parsed_ss.len(), 1);
        assert_eq!(parsed_ss[0].port, 8000);
        assert_eq!(parsed_ss[0].process_name.as_deref(), Some("vllm"));
    }

    #[tokio::test]
    async fn layer1_auto_imports_auth_free_proxy_skips_wireloom_and_flags_401() {
        let hub = TempDir::new("l1-hub");
        let home = TempDir::new("l1-home");

        // 1. Auth-free local OpenAI-compatible mock server (e.g. CodeMaker/Ollama)
        let ok_app = Router::new().route(
            "/v1/models",
            get(|| async {
                Json(json!({
                    "data": [
                        { "id": "qwen3-coder", "context_length": 1000000 },
                        { "id": "deepseek-v3" }
                    ]
                }))
            }),
        );
        let ok_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ok_port = ok_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(ok_listener, ok_app).await;
        });

        // 2. Auth-required local LLM proxy (returns 401 JSON)
        let auth_app = Router::new().route(
            "/v1/models",
            get(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": { "type": "invalid_api_key", "message": "Missing bearer token" } })),
                )
            }),
        );
        let auth_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let auth_port = auth_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(auth_listener, auth_app).await;
        });

        // 3. Another WireLoom instance (carries x-wireloom-proxy header -> must be skipped!)
        let self_app = Router::new().route(
            "/v1/models",
            get(|| async {
                (
                    [(WIRELOOM_PROXY_HEADER, "1")],
                    Json(json!({ "data": [{ "id": "should-not-import" }] })),
                )
            }),
        );
        let self_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let self_port = self_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(self_listener, self_app).await;
        });

        let enumerated = vec![
            ListeningPort {
                port: ok_port,
                process_name: Some("codemaker-hub-gui.exe".into()),
            },
            ListeningPort {
                port: auth_port,
                process_name: Some("litellm.exe".into()),
            },
            ListeningPort {
                port: self_port,
                process_name: Some("custom-binary.exe".into()),
            },
        ];

        let opts = DiscoveryOptions {
            self_proxy_port: None,
            auto_import: true,
            include_dismissed: false,
            scan_local_ports: true,
            scan_tool_configs: false,
            scan_dropin_dir: false,
        };
        let report = discover_in_env(
            &hub.0,
            &home.0,
            None,
            &HashMap::new(),
            enumerated.clone(),
            false,
            &opts,
        )
        .await
        .unwrap();

        // Auth-free proxy was automatically imported!
        assert_eq!(report.auto_imported.len(), 1);
        assert_eq!(report.auto_imported[0].name, "CodeMaker 本地代理");
        assert_eq!(
            report.auto_imported[0].base_url,
            format!("http://127.0.0.1:{ok_port}/v1")
        );
        assert_eq!(report.auto_imported[0].model, "qwen3-coder[1m]");
        assert_eq!(report.auto_imported[0].models.len(), 2);

        // 401 proxy is surfaced as a candidate requiring API key; WireLoom mock is completely absent.
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].name, "LiteLLM 本地代理");
        assert!(report.candidates[0].requires_api_key);

        // Re-running discovery is idempotent: already-configured proxy is not imported again.
        let report2 = discover_in_env(
            &hub.0,
            &home.0,
            None,
            &HashMap::new(),
            enumerated.clone(),
            false,
            &opts,
        )
        .await
        .unwrap();
        assert!(report2.auto_imported.is_empty());
        assert_eq!(report2.candidates.len(), 1);

        // Dismissing the 401 candidate hides it until include_dismissed is set.
        super::super::providers::dismiss_discovered_source_in(
            &hub.0,
            &report2.candidates[0].fingerprint,
        )
        .unwrap();
        let report3 = discover_in_env(
            &hub.0,
            &home.0,
            None,
            &HashMap::new(),
            enumerated,
            false,
            &opts,
        )
        .await
        .unwrap();
        assert!(report3.candidates.is_empty());
        assert_eq!(report3.dismissed_count, 1);
    }

    #[tokio::test]
    async fn layer2_and_layer3_scan_configs_dropins_and_skip_wireloom_self() {
        let hub = TempDir::new("l23-hub");
        let home = TempDir::new("l23-home");
        let appdata = TempDir::new("l23-appdata");
        std::fs::write(hub.0.join(PROXY_PORT_FILE_NAME), "10354").unwrap();

        // Claude Code pointing to external third-party Anthropic gateway
        std::fs::create_dir_all(home.0.join(".claude")).unwrap();
        std::fs::write(
            home.0.join(".claude").join("settings.json"),
            serde_json::to_string(&json!({
                "model": "claude-sonnet-4-5",
                "env": {
                    "ANTHROPIC_BASE_URL": "https://relay.example.com/anthropic",
                    "ANTHROPIC_AUTH_TOKEN": "sk-claude-secret",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "claude-haiku-4-5"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        // Codex with both WireLoom (`agent-hub`, skipped) and custom provider (`myproxy`, discovered)
        std::fs::create_dir_all(home.0.join(".codex")).unwrap();
        std::fs::write(
            home.0.join(".codex").join("config.toml"),
            r#"
model_provider = "myproxy"
model = "gpt-5.3-codex"

[model_providers.agent-hub]
base_url = "http://127.0.0.1:10354/v1"
wire_api = "responses"

[model_providers.myproxy]
name = "My Codex Relay"
base_url = "https://codex.example.com/v1"
wire_api = "responses"
experimental_bearer_token = "sk-codex-secret"
"#,
        )
        .unwrap();

        // CC Switch SQLite DB
        std::fs::create_dir_all(home.0.join(".cc-switch")).unwrap();
        {
            let conn =
                rusqlite::Connection::open(home.0.join(".cc-switch").join("cc-switch.db")).unwrap();
            conn.execute(
                "CREATE TABLE providers (name TEXT, app_type TEXT, settings_config TEXT, website_url TEXT, notes TEXT, category TEXT)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO providers VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    "Switch Relay",
                    "claude",
                    json!({
                        "env": {
                            "ANTHROPIC_BASE_URL": "https://switch.example.com",
                            "ANTHROPIC_AUTH_TOKEN": "sk-switch-key"
                        },
                        "model": "claude-opus-4-6"
                    })
                    .to_string(),
                    "https://switch.example.com/keys",
                    "from cc-switch",
                    "aggregator"
                ],
            )
            .unwrap();
        }

        // Layer 3 drop-in file
        std::fs::create_dir_all(hub.0.join("providers.d")).unwrap();
        std::fs::write(
            hub.0.join("providers.d").join("team-gateway.json"),
            serde_json::to_string(&json!({
                "name": "Team Internal Gateway",
                "base_url": "https://team-gw.internal/v1",
                "api_key": "sk-team-key",
                "model": "qwen3-max",
                "models": ["qwen3-max", "deepseek-r1"]
            }))
            .unwrap(),
        )
        .unwrap();

        // Env var pointing at WireLoom itself -> must be skipped!
        let mut env_map = HashMap::new();
        env_map.insert(
            "OPENAI_BASE_URL".to_string(),
            "http://127.0.0.1:10354/v1".to_string(),
        );
        env_map.insert("OPENAI_API_KEY".to_string(), "sk-ignored".to_string());

        let opts = DiscoveryOptions {
            self_proxy_port: Some(10354),
            auto_import: true,
            include_dismissed: false,
            scan_local_ports: false,
            scan_tool_configs: true,
            scan_dropin_dir: true,
        };

        let report = discover_in_env(
            &hub.0,
            &home.0,
            Some(&appdata.0),
            &env_map,
            Vec::new(),
            false,
            &opts,
        )
        .await
        .unwrap();

        // Layer 3 drop-in was auto-imported!
        assert_eq!(report.auto_imported.len(), 1);
        assert_eq!(report.auto_imported[0].name, "Team Internal Gateway");
        assert_eq!(report.auto_imported[0].models.len(), 2);

        // Layer 2 discovered Claude Code + Codex + CC Switch (3 candidates), skipped agent-hub & self env.
        assert_eq!(report.candidates.len(), 3);
        let urls: HashSet<&str> = report
            .candidates
            .iter()
            .map(|c| c.base_url.as_str())
            .collect();
        assert!(urls.contains("https://relay.example.com/anthropic"));
        assert!(urls.contains("https://codex.example.com/v1"));
        assert!(urls.contains("https://switch.example.com"));
        assert!(!urls.iter().any(|u| u.contains("10354")));
    }

    #[tokio::test]
    async fn cross_correlates_layer1_401_proxy_with_layer2_api_key() {
        let hub = TempDir::new("corr-hub");
        let home = TempDir::new("corr-home");

        let app = Router::new().route(
            "/v1/models",
            get(|headers: axum::http::HeaderMap| async move {
                let auth = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok());
                if auth == Some("Bearer sk-local-secret") {
                    (
                        StatusCode::OK,
                        Json(json!({ "data": [{ "id": "local-gpt-5" }] })),
                    )
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({ "error": { "message": "Invalid API key" } })),
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut env_map = HashMap::new();
        env_map.insert(
            "OPENAI_BASE_URL".to_string(),
            format!("http://127.0.0.1:{port}/v1"),
        );
        env_map.insert("OPENAI_API_KEY".to_string(), "sk-local-secret".to_string());

        let opts = DiscoveryOptions {
            self_proxy_port: None,
            auto_import: false,
            include_dismissed: false,
            scan_local_ports: true,
            scan_tool_configs: true,
            scan_dropin_dir: false,
        };
        let report = discover_in_env(
            &hub.0,
            &home.0,
            None,
            &env_map,
            vec![ListeningPort {
                port,
                process_name: Some("litellm.exe".into()),
            }],
            false,
            &opts,
        )
        .await
        .unwrap();

        assert_eq!(report.candidates.len(), 1);
        let c = &report.candidates[0];
        assert!(!c.requires_api_key);
        assert_eq!(c.api_key, "sk-local-secret");
        assert_eq!(c.models, vec!["local-gpt-5"]);
        assert_eq!(c.model, "local-gpt-5");
    }
}
