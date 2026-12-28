mod antigravity_desktop;
mod claude_desktop;
pub mod claude_desktop_config;
pub mod claude_desktop_models;
mod codex_desktop;
pub mod common_apps;
mod cursor_desktop;
pub mod deepseek_config;
mod deepseek_desktop;

pub use antigravity_desktop::{
    launch as launch_antigravity_desktop,
    unsupported_reason as antigravity_desktop_unsupported_reason,
};
pub use claude_desktop::{
    launch as launch_claude_desktop, unsupported_reason as claude_desktop_unsupported_reason,
};
pub use codex_desktop::{launch as launch_codex_desktop, restart as restart_codex_desktop};
pub use common_apps::{
    launch_common_desktop_app, list_common_desktop_apps, CommonDesktopAppStatus,
};
pub use cursor_desktop::{
    launch as launch_cursor_desktop, unsupported_reason as cursor_desktop_unsupported_reason,
};
pub use deepseek_desktop::{
    launch as launch_deepseek_desktop, unsupported_reason as deepseek_unsupported_reason,
};

use crate::cli_manager::ProgressSink;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, serde::Serialize)]
pub struct DesktopAppInfo {
    pub version: String,
    pub install_location: std::path::PathBuf,
    pub executable_path: std::path::PathBuf,
}

const DETECT_CACHE_TTL: Duration = Duration::from_secs(30);
// Keep negative ("not installed") caching very brief so apps installed via an
// external DMG drag-and-drop or interactive installer are picked up right away
// instead of staying stuck as "not installed" for 30 seconds.
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(2);

type DetectCache = Mutex<Option<(Instant, Option<DesktopAppInfo>)>>;

fn claude_cache() -> &'static DetectCache {
    static CACHE: OnceLock<DetectCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn codex_cache() -> &'static DetectCache {
    static CACHE: OnceLock<DetectCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn deepseek_cache() -> &'static DetectCache {
    static CACHE: OnceLock<DetectCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn antigravity_cache() -> &'static DetectCache {
    static CACHE: OnceLock<DetectCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn cursor_cache() -> &'static DetectCache {
    static CACHE: OnceLock<DetectCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn cached_detect(
    cache: &'static DetectCache,
    probe: fn() -> Option<DesktopAppInfo>,
    force: bool,
) -> Option<DesktopAppInfo> {
    if !force {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, ref info)) = *guard {
            let ttl = if info.is_some() {
                DETECT_CACHE_TTL
            } else {
                NEGATIVE_CACHE_TTL
            };
            if at.elapsed() < ttl {
                return info.clone();
            }
        }
    }
    let result = probe();
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((Instant::now(), result.clone()));
    result
}

fn invalidate_cache(cache: &'static DetectCache) {
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

pub fn detect_claude_desktop() -> Option<DesktopAppInfo> {
    cached_detect(claude_cache(), claude_desktop::detect, false)
}

pub fn detect_claude_desktop_fresh() -> Option<DesktopAppInfo> {
    cached_detect(claude_cache(), claude_desktop::detect, true)
}

pub async fn install_claude_desktop(
    sink: ProgressSink,
    mirror: Option<String>,
) -> anyhow::Result<String> {
    let res = claude_desktop::install(sink, mirror).await;
    invalidate_cache(claude_cache());
    res
}

pub async fn import_claude_desktop(sink: ProgressSink) -> anyhow::Result<String> {
    let res = claude_desktop::import(sink).await;
    invalidate_cache(claude_cache());
    res
}

pub fn detect_codex_desktop() -> Option<DesktopAppInfo> {
    cached_detect(codex_cache(), codex_desktop::detect, false)
}

pub fn detect_codex_desktop_fresh() -> Option<DesktopAppInfo> {
    cached_detect(codex_cache(), codex_desktop::detect, true)
}

pub async fn install_codex_desktop(sink: ProgressSink) -> anyhow::Result<DesktopAppInfo> {
    let res = codex_desktop::install(sink).await;
    invalidate_cache(codex_cache());
    res
}

pub async fn uninstall_codex_desktop() -> anyhow::Result<()> {
    let res = codex_desktop::uninstall().await;
    invalidate_cache(codex_cache());
    res
}

pub fn detect_deepseek_desktop() -> Option<DesktopAppInfo> {
    cached_detect(deepseek_cache(), deepseek_desktop::detect, false)
}

pub fn detect_deepseek_desktop_fresh() -> Option<DesktopAppInfo> {
    cached_detect(deepseek_cache(), deepseek_desktop::detect, true)
}

pub async fn install_deepseek_desktop(sink: ProgressSink) -> anyhow::Result<String> {
    let res = deepseek_desktop::install(sink).await;
    invalidate_cache(deepseek_cache());
    res
}

pub fn detect_antigravity_desktop() -> Option<DesktopAppInfo> {
    cached_detect(antigravity_cache(), antigravity_desktop::detect, false)
}

pub fn detect_antigravity_desktop_fresh() -> Option<DesktopAppInfo> {
    cached_detect(antigravity_cache(), antigravity_desktop::detect, true)
}

pub async fn install_antigravity_desktop(
    sink: ProgressSink,
    mirror: Option<String>,
) -> anyhow::Result<String> {
    let res = antigravity_desktop::install(sink, mirror).await;
    invalidate_cache(antigravity_cache());
    res
}

pub async fn import_antigravity_desktop(sink: ProgressSink) -> anyhow::Result<String> {
    let res = antigravity_desktop::import(sink).await;
    invalidate_cache(antigravity_cache());
    res
}

pub fn detect_cursor_desktop() -> Option<DesktopAppInfo> {
    cached_detect(cursor_cache(), cursor_desktop::detect, false)
}

pub fn detect_cursor_desktop_fresh() -> Option<DesktopAppInfo> {
    cached_detect(cursor_cache(), cursor_desktop::detect, true)
}

pub async fn install_cursor_desktop(
    sink: ProgressSink,
    mirror: Option<String>,
) -> anyhow::Result<String> {
    let res = cursor_desktop::install(sink, mirror).await;
    invalidate_cache(cursor_cache());
    res
}

pub async fn import_cursor_desktop(sink: ProgressSink) -> anyhow::Result<String> {
    let res = cursor_desktop::import(sink).await;
    invalidate_cache(cursor_cache());
    res
}
