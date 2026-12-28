//! Per-user Claude Desktop 3P profile. This local file layout is not a stable Anthropic API.
use crate::proxy::{self, ProviderProfile};
use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

static CONFIG_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn config_lock() -> &'static Mutex<()> {
    CONFIG_LOCK.get_or_init(|| Mutex::new(()))
}

const PROFILE_ID: &str = "a6859b71-b308-4b1b-a5ed-74ee953c38c0";
const PROFILE_NAME: &str = "Agent Hub";
const CONFIG_FILE: &str = "claude_desktop_config.json";
const SNAPSHOT_FILE: &str = "claude-desktop-local-profile.json";
const MSIX_SNAPSHOT_FILE: &str = "claude-desktop-msix-profile.json";

pub fn gateway_token() -> anyhow::Result<String> {
    let path = crate::home_dir()?.join("desktop-gateway-token");
    if path.exists() {
        let token = std::fs::read_to_string(path)?.trim().to_owned();
        anyhow::ensure!(
            token.len() == 64 && token.bytes().all(|c| c.is_ascii_hexdigit()),
            "Desktop 网关令牌文件无效"
        );
        return Ok(token);
    }
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(&path) {
        Ok(mut file) => {
            use std::io::Write;
            file.write_all(token.as_bytes())?;
            Ok(token)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => gateway_token(),
        Err(error) => Err(error.into()),
    }
}

#[derive(Debug, Serialize)]
pub struct DesktopGatewayStatus {
    pub configured: bool,
    pub conflict: Option<String>,
    pub url: Option<String>,
    pub model: Option<String>,
    pub enabled: bool,
    pub provider_id: Option<String>,
    /// Raw model names in the live profile that Desktop silently drops.
    pub stale_models: Vec<String>,
}

/// Model names an earlier Agent Hub build wrote straight from the CLI config.
/// Claude Desktop drops every entry that does not look like an Anthropic model,
/// so a profile still carrying them shows an almost empty picker plus Desktop's
/// own "… is not an Anthropic model and was removed from the list" warning.
/// Surfaced on the card so the fix (re-sync) is discoverable.
fn stale_model_names(profile: &Value) -> Vec<String> {
    profile
        .get("inferenceModels")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    entry
                        .as_str()
                        .or_else(|| entry.get("name").and_then(Value::as_str))
                })
                .filter(|name| !name.trim().is_empty())
                .filter(|name| !super::claude_desktop_models::is_safe_model_id(name))
                .map(|name| name.trim().to_string())
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone)]
struct Paths {
    normal: PathBuf,
    threep: PathBuf,
    meta: PathBuf,
    profile: PathBuf,
    snapshot: PathBuf,
}

impl Paths {
    fn files(&self) -> [PathBuf; 4] {
        [
            self.normal.clone(),
            self.threep.clone(),
            self.profile.clone(),
            self.meta.clone(),
        ]
    }
}

fn build_paths(normal: PathBuf, threep: PathBuf, snapshot_name: &str) -> anyhow::Result<Paths> {
    let library = threep.join("configLibrary");
    Ok(Paths {
        normal: normal.join(CONFIG_FILE),
        threep: threep.join(CONFIG_FILE),
        profile: library.join(format!("{PROFILE_ID}.json")),
        meta: library.join("_meta.json"),
        snapshot: crate::backups_dir()?.join(snapshot_name),
    })
}

/// Discovers Claude Desktop's MSIX package `LocalCache` directory on Windows
/// (`Packages\Claude_<publisher>` or `Packages\AnthropicPBC.Claude_<publisher>`,
/// matching Magpie's `desktopdir.packageDir`). Packaged builds up to 2.x read
/// `LocalCache\Local\Claude(-3p)`, while newer builds read `%LOCALAPPDATA%\Claude(-3p)`.
#[cfg(any(windows, test))]
fn find_msix_local_cache(local_app_data: &Path) -> Option<PathBuf> {
    let packages_dir = local_app_data.join("Packages");
    let entries = std::fs::read_dir(packages_dir).ok()?;
    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let name = entry.file_name().to_str()?.to_string();
            let matches_family = name.starts_with("Claude_")
                || name.starts_with("AnthropicPBC.Claude_");
            matches_family.then(|| path.join("LocalCache"))
        })
        .collect();
    candidates.sort();
    for cache in &candidates {
        if cache
            .join("Roaming")
            .join("Claude")
            .join("Local State")
            .is_file()
            || cache
                .join("Local")
                .join("Claude-3p")
                .join("Local State")
                .is_file()
        {
            return Some(cache.clone());
        }
    }
    candidates.into_iter().next()
}

fn paths() -> anyhow::Result<Paths> {
    #[cfg(windows)]
    let (normal, threep) = {
        let root = std::env::var_os("LOCALAPPDATA").context("无法找到 LOCALAPPDATA")?;
        let root = PathBuf::from(root);
        (root.join("Claude"), root.join("Claude-3p"))
    };
    #[cfg(target_os = "macos")]
    let (normal, threep) = {
        let home = directories::BaseDirs::new().context("无法找到用户目录")?;
        let root = home.home_dir().join("Library/Application Support");
        (root.join("Claude"), root.join("Claude-3p"))
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let (normal, threep) = { bail!("当前平台暂未支持 Desktop 本地配置") };
    build_paths(normal, threep, SNAPSHOT_FILE)
}

/// Returns all configuration path sets to synchronize. On Windows MSIX
/// installations this includes both `%LOCALAPPDATA%\Claude(-3p)` and the
/// package's `LocalCache\Local\Claude(-3p)` so every Desktop build picks up the
/// WireLoom 3P gateway profile.
fn all_paths() -> anyhow::Result<Vec<Paths>> {
    let mut sets = vec![paths()?];
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        if let Some(cache) = find_msix_local_cache(&local) {
            let local_cache = cache.join("Local");
            sets.push(build_paths(
                local_cache.join("Claude"),
                local_cache.join("Claude-3p"),
                MSIX_SNAPSHOT_FILE,
            )?);
        }
    }
    Ok(sets)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FileState {
    existed: bool,
    bytes: Vec<u8>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Snapshot {
    before: Vec<FileState>,
    applied: Vec<FileState>,
    /// Plaintext gateway token corresponding to `applied`, so re-syncing can
    /// preserve a `__sealed__:v1:` key written by Claude Desktop 4.4212+ when
    /// the token hasn't changed, while still rewriting if the token rotated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credential: Option<String>,
}

fn read_state(path: &Path) -> anyhow::Result<FileState> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(FileState {
            existed: true,
            bytes,
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(FileState {
            existed: false,
            bytes: vec![],
        }),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
fn read_object(path: &Path) -> anyhow::Result<Value> {
    object_from_state(&read_state(path)?, path)
}

fn object_from_state(state: &FileState, path: &Path) -> anyhow::Result<Value> {
    let value = if state.existed {
        serde_json::from_slice::<Value>(&state.bytes)
            .with_context(|| format!("Desktop 配置 JSON 无法解析：{}", path.display()))?
    } else {
        json!({})
    };
    anyhow::ensure!(
        value.is_object(),
        "Desktop 配置不是 JSON 对象：{}",
        path.display()
    );
    Ok(value)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = path.parent().context("缺少目标目录")?;
    std::fs::create_dir_all(parent)?;
    let temp = parent.join(format!(".agent-hub-{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        use std::io::Write;
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    if let Err(error) = std::fs::rename(&temp, path) {
        #[cfg(windows)]
        if path.exists() {
            // Windows rename does not replace an existing destination. Keep the original
            // until a temporary backup has been made in the same directory.
            let moved = parent.join(format!(
                ".agent-hub-old-{}.tmp",
                uuid::Uuid::new_v4().simple()
            ));
            if std::fs::rename(path, &moved).is_ok() {
                match std::fs::rename(&temp, path) {
                    Ok(()) => {
                        let _ = std::fs::remove_file(moved);
                        return Ok(());
                    }
                    Err(replace_error) => {
                        let _ = std::fs::rename(&moved, path);
                        let _ = std::fs::remove_file(&temp);
                        return Err(replace_error.into());
                    }
                }
            }
        }
        let _ = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(())
}

fn write_state(path: &Path, state: &FileState) -> anyhow::Result<()> {
    if state.existed {
        atomic_write(path, &state.bytes)
    } else if path.exists() {
        std::fs::remove_file(path).map_err(Into::into)
    } else {
        Ok(())
    }
}

fn same_state(path: &Path, expected: &FileState) -> anyhow::Result<bool> {
    let current = read_state(path)?;
    Ok(current.existed == expected.existed && current.bytes == expected.bytes)
}

fn backup(paths: &Paths) -> anyhow::Result<Snapshot> {
    let state: Snapshot = serde_json::from_slice(&std::fs::read(&paths.snapshot)?)?;
    anyhow::ensure!(
        state.before.len() == 4 && state.applied.len() == 4,
        "Desktop 配置备份格式不正确"
    );
    Ok(state)
}

fn save_backup(paths: &Paths, snapshot: &Snapshot) -> anyhow::Result<()> {
    atomic_write(&paths.snapshot, &serde_json::to_vec(snapshot)?)
}

fn managed_conflict() -> anyhow::Result<bool> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let script = "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; $k=@('HKCU:\\SOFTWARE\\Policies\\Claude','HKLM:\\SOFTWARE\\Policies\\Claude'); foreach($path in $k) { if (Test-Path $path) { $item=Get-Item -LiteralPath $path; if ($item.GetValueNames().Count -gt 0) { 'managed'; exit 0 } } }; 'none'";
        let output = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .creation_flags(0x0800_0000)
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "检查 Desktop 管理策略失败（退出码：{}）",
            output.status
        );
        Ok(String::from_utf8(output.stdout)?.trim() == "managed")
    }
    #[cfg(not(windows))]
    {
        Ok(false)
    }
}

#[cfg(test)]
fn prepare(
    paths: &Paths,
    provider: &ProviderProfile,
    port: u16,
    credential: &str,
) -> anyhow::Result<Vec<FileState>> {
    prepare_objects(
        read_objects(paths, &read_states(paths)?)?,
        provider,
        port,
        credential,
    )
}

fn read_states(paths: &Paths) -> anyhow::Result<Vec<FileState>> {
    paths.files().iter().map(|path| read_state(path)).collect()
}

fn read_objects(paths: &Paths, states: &[FileState]) -> anyhow::Result<Vec<Value>> {
    paths
        .files()
        .iter()
        .zip(states)
        .map(|(path, state)| object_from_state(state, path))
        .collect()
}

fn prepare_objects(
    mut objects: Vec<Value>,
    provider: &ProviderProfile,
    port: u16,
    credential: &str,
) -> anyhow::Result<Vec<FileState>> {
    let mut meta = objects.pop().unwrap();
    let mut profile = objects.pop().unwrap();
    let mut threep = objects.pop().unwrap();
    let mut normal = objects.pop().unwrap();
    let entries = meta
        .as_object_mut()
        .unwrap()
        .entry("entries")
        .or_insert_with(|| json!([]));
    let entries = entries
        .as_array_mut()
        .context("Desktop profile entries 不是数组")?;
    anyhow::ensure!(
        !entries.iter().any(
            |entry| entry.get("id").and_then(Value::as_str) == Some(PROFILE_ID)
                && entry.get("name").and_then(Value::as_str) != Some(PROFILE_NAME)
        ),
        "Desktop profile ID 已被其他程序占用"
    );
    if let Some(entry) = entries
        .iter_mut()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(PROFILE_ID))
    {
        entry
            .as_object_mut()
            .context("Desktop profile 条目格式不正确")?
            .insert("name".into(), json!(PROFILE_NAME));
    } else {
        entries.push(json!({"id": PROFILE_ID, "name": PROFILE_NAME}));
    }
    meta["appliedId"] = json!(PROFILE_ID);
    normal["deploymentMode"] = json!("3p");
    threep["deploymentMode"] = json!("3p");
    profile["inferenceProvider"] = json!("gateway");
    profile["inferenceGatewayBaseUrl"] = json!(gateway_url(port));
    profile["inferenceGatewayApiKey"] = json!(credential);
    profile["inferenceGatewayAuthScheme"] = json!("bearer");
    profile["inferenceCredentialKind"] = json!("static");
    profile["disableDeploymentModeChooser"] = json!(true);
    profile["inferenceModels"] = super::claude_desktop_models::inference_models(provider)?;
    profile["modelDiscoveryEnabled"] = json!(true);
    profile["toolSearchEnabled"] = json!(true);
    // Like CC Switch and Magpie's seed policy, never loosen an existing user allowlist
    // or overwrite an existing claudeAiImport flag.
    let profile_obj = profile.as_object_mut().unwrap();
    profile_obj
        .entry("coworkEgressAllowedHosts")
        .or_insert_with(|| json!(["*"]));
    profile_obj
        .entry("claudeAiImport")
        .or_insert_with(|| json!({"done": true, "didImport": false}));
    Ok([normal, threep, profile, meta]
        .into_iter()
        .map(|value| FileState {
            existed: true,
            bytes: serde_json::to_vec_pretty(&value).unwrap(),
        })
        .collect())
}

const API_KEY_FIELD: &str = "inferenceGatewayApiKey";
const SEALED_VALUE_PREFIX: &str = "__sealed__:";

const PROFILE_FIELDS: &[&str] = &[
    "inferenceProvider",
    "inferenceGatewayBaseUrl",
    API_KEY_FIELD,
    "inferenceGatewayAuthScheme",
    "inferenceCredentialKind",
    "disableDeploymentModeChooser",
    "inferenceModels",
    "modelDiscoveryEnabled",
    "toolSearchEnabled",
];
const EGRESS_FIELD: &str = "coworkEgressAllowedHosts";
const IMPORT_FIELD: &str = "claudeAiImport";

/// Claude Desktop 4.4212.0+ seals `inferenceGatewayApiKey` at rest via
/// Electron `safeStorage` (`__sealed__:v1:<base64>`, matching Magpie #4337).
fn is_sealed_api_key_str(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix(SEALED_VALUE_PREFIX) else {
        return false;
    };
    let Some((version, payload)) = rest.split_once(':') else {
        return false;
    };
    !version.is_empty()
        && version.bytes().all(|b| b.is_ascii_alphanumeric())
        && !payload.trim().is_empty()
}

fn is_sealed_api_key(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(is_sealed_api_key_str)
}

fn replace_field(object: &mut Value, key: &str, value: Option<&Value>) {
    let object = object.as_object_mut().unwrap();
    if let Some(value) = value {
        object.insert(key.into(), value.clone());
    } else {
        object.remove(key);
    }
}

fn check_field(
    path: &Path,
    key: &str,
    before: &Value,
    applied: &Value,
    current: &Value,
) -> anyhow::Result<()> {
    let sealed_in_place = key == API_KEY_FIELD
        && applied
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        && is_sealed_api_key(current.get(key));
    anyhow::ensure!(
        current.get(key) == applied.get(key)
            || current.get(key) == before.get(key)
            || sealed_in_place,
        "Desktop 代理字段已被其他程序修改，拒绝覆盖：{} /{}；原备份已保留",
        path.display(),
        key
    );
    Ok(())
}

fn our_entry(meta: &Value) -> anyhow::Result<Option<&Value>> {
    let Some(entries) = meta.get("entries") else {
        return Ok(None);
    };
    let entries = entries
        .as_array()
        .context("Desktop profile entries 不是数组")?;
    let mut ours = entries
        .iter()
        .filter(|entry| entry.get("id").and_then(Value::as_str) == Some(PROFILE_ID));
    let entry = ours.next();
    anyhow::ensure!(ours.next().is_none(), "Desktop profile ID 存在重复条目");
    Ok(entry)
}

// Only gateway fields belong to us. Desktop preferences and sibling profiles do not.
// This follows CC Switch's scoped profile patches, with the existing backup used
// to restore original values rather than replacing entire live files.
fn restore_objects(
    paths: &Paths,
    snapshot: &Snapshot,
    current: &[Value],
) -> anyhow::Result<Vec<Value>> {
    let before = read_objects(paths, &snapshot.before)?;
    let applied = read_objects(paths, &snapshot.applied)?;
    let files = paths.files();
    let mut restored = current.to_vec();
    for index in 0..3 {
        let fields = if index == 2 {
            PROFILE_FIELDS
        } else {
            &["deploymentMode"]
        };
        for key in fields {
            if applied[index].get(key).is_none() {
                continue;
            }
            check_field(
                &files[index],
                key,
                &before[index],
                &applied[index],
                &current[index],
            )?;
            replace_field(&mut restored[index], key, before[index].get(key));
        }
    }
    if applied[2].get(EGRESS_FIELD).is_some()
        && current[2].get(EGRESS_FIELD) == applied[2].get(EGRESS_FIELD)
    {
        replace_field(&mut restored[2], EGRESS_FIELD, before[2].get(EGRESS_FIELD));
    }
    if applied[2].get(IMPORT_FIELD).is_some()
        && current[2].get(IMPORT_FIELD) == applied[2].get(IMPORT_FIELD)
    {
        replace_field(&mut restored[2], IMPORT_FIELD, before[2].get(IMPORT_FIELD));
    }
    let original_entry = our_entry(&before[3])?;
    let applied_entry = our_entry(&applied[3])?;
    let current_entry = our_entry(&current[3])?;
    if applied_entry.is_some() {
        let name = |entry: Option<&Value>| entry.and_then(|entry| entry.get("name")).cloned();
        anyhow::ensure!(
            name(current_entry) == name(applied_entry)
                || name(current_entry) == name(original_entry),
            "Desktop profile 条目已被其他程序修改：{} /entries/{}；原备份已保留",
            files[3].display(),
            PROFILE_ID
        );
        if let Some(entries) = restored[3].get_mut("entries").and_then(Value::as_array_mut) {
            if let Some(original) = original_entry {
                if let Some(entry) = entries
                    .iter_mut()
                    .find(|entry| entry.get("id").and_then(Value::as_str) == Some(PROFILE_ID))
                {
                    replace_field(entry, "name", original.get("name"));
                } else {
                    entries.push(original.clone());
                }
            } else {
                entries.retain(|entry| entry.get("id").and_then(Value::as_str) != Some(PROFILE_ID));
            }
            if entries.is_empty() && before[3].get("entries").is_none() {
                restored[3].as_object_mut().unwrap().remove("entries");
            }
        }
    }
    if current[3].get("appliedId").and_then(Value::as_str) == Some(PROFILE_ID) {
        let original_id = before[3].get("appliedId");
        let id_exists = |id: &Value| {
            restored[3]
                .get("entries")
                .and_then(Value::as_array)
                .is_some_and(|entries| entries.iter().any(|entry| entry.get("id") == Some(id)))
        };
        let fallback = restored[3]
            .get("entries")
            .and_then(Value::as_array)
            .and_then(|entries| entries.iter().find_map(|entry| entry.get("id")))
            .cloned();
        let target = original_id.filter(|id| id_exists(id)).cloned().or(fallback);
        replace_field(&mut restored[3], "appliedId", target.as_ref());
    }
    Ok(restored)
}

fn restored_states(
    paths: &Paths,
    snapshot: &Snapshot,
    current: &[Value],
) -> anyhow::Result<Vec<FileState>> {
    let restored = restore_objects(paths, snapshot, current)?;
    let before = read_objects(paths, &snapshot.before)?;
    restored
        .into_iter()
        .enumerate()
        .map(|(index, value)| {
            if value == before[index] {
                Ok(snapshot.before[index].clone())
            } else {
                Ok(FileState {
                    existed: true,
                    bytes: serde_json::to_vec_pretty(&value)?,
                })
            }
        })
        .collect()
}

fn write_changes(paths: &Paths, current: &[FileState], target: &[FileState]) -> anyhow::Result<()> {
    let files = paths.files();
    for (index, (path, state)) in files.iter().zip(target).enumerate() {
        let result = (|| {
            anyhow::ensure!(
                same_state(path, &current[index])?,
                "检测到 Desktop 文件并发变更：{}",
                path.display()
            );
            write_state(path, state)
        })();
        if let Err(error) = result {
            let mut rollback_error = None;
            for previous in (0..index).rev() {
                if same_state(&files[previous], &target[previous]).unwrap_or(false) {
                    if let Err(err) = write_state(&files[previous], &current[previous]) {
                        rollback_error = Some(err);
                    }
                } else {
                    rollback_error = Some(anyhow::anyhow!("检测到 Desktop 文件并发变更"));
                }
            }
            if let Some(rollback_error) = rollback_error {
                bail!("写入 Desktop 配置失败（{error}）；自动恢复也失败（{rollback_error}）。备份已保留");
            }
            return Err(error.context("写入 Desktop 配置失败；已恢复本次写入文件，备份仍保留"));
        }
    }
    Ok(())
}

fn sync_at(
    paths: &Paths,
    provider: &ProviderProfile,
    port: u16,
    credential: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !managed_conflict()?,
        "检测到 Desktop 管理策略，本地配置不会生效；请联系策略管理员"
    );
    super::claude_desktop_models::inference_models(provider)?;
    let current = read_states(paths)?;
    let objects = read_objects(paths, &current)?;
    our_entry(&objects[3])?;
    let old_backup = read_state(&paths.snapshot)?;
    let (before, effective_api_key) = if old_backup.existed {
        let previous = backup(paths)?;
        restore_objects(paths, &previous, &objects)?;
        let mut before = previous.before;
        // An old snapshot did not own this policy key. Capture its value when
        // upgrading, so a user's pre-existing allowlist is never removed.
        let applied_profile = object_from_state(&previous.applied[2], &paths.profile)?;
        if applied_profile.get(EGRESS_FIELD).is_none()
            || objects[2].get(EGRESS_FIELD) != applied_profile.get(EGRESS_FIELD)
        {
            let mut original = object_from_state(&before[2], &paths.profile)?;
            replace_field(&mut original, EGRESS_FIELD, objects[2].get(EGRESS_FIELD));
            before[2] = FileState {
                existed: before[2].existed || !original.as_object().unwrap().is_empty(),
                bytes: serde_json::to_vec_pretty(&original)?,
            };
        }
        // If Claude Desktop 4.4212+ already sealed our active token at rest,
        // keep the sealed value intact instead of rewriting it in plaintext on
        // every sync (matching Magpie #4337). If our gateway token changed,
        // write the new plaintext so Desktop re-seals the rotated token.
        let previous_credential = previous.credential.as_deref().or_else(|| {
            applied_profile
                .get(API_KEY_FIELD)
                .and_then(Value::as_str)
                .filter(|s| !is_sealed_api_key_str(s))
        });
        let api_key = match objects[2].get(API_KEY_FIELD).and_then(Value::as_str) {
            Some(live)
                if is_sealed_api_key_str(live) && previous_credential == Some(credential) =>
            {
                live.to_string()
            }
            _ => credential.to_string(),
        };
        (before, api_key)
    } else {
        (current.clone(), credential.to_string())
    };
    let applied = prepare_objects(objects, provider, port, &effective_api_key)?;
    let snapshot = Snapshot {
        before,
        applied,
        credential: Some(credential.to_string()),
    };
    save_backup(paths, &snapshot)?;
    if let Err(error) = write_changes(paths, &current, &snapshot.applied) {
        if old_backup.existed
            && paths
                .files()
                .iter()
                .zip(&current)
                .all(|(path, state)| same_state(path, state).unwrap_or(false))
        {
            write_state(&paths.snapshot, &old_backup).context("配置已回滚，但恢复上次备份失败")?;
        }
        return Err(error);
    }
    Ok(())
}

fn restore_at(paths: &Paths) -> anyhow::Result<()> {
    if !paths.snapshot.exists() {
        return Ok(());
    }
    let snapshot = backup(paths)?;
    let current = read_states(paths)?;
    let objects = read_objects(paths, &current)?;
    let restored = restored_states(paths, &snapshot, &objects)?;
    write_changes(paths, &current, &restored)?;
    std::fs::remove_file(&paths.snapshot)?;
    Ok(())
}

pub fn sync(provider: &ProviderProfile, port: u16) -> anyhow::Result<()> {
    let _guard = config_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("Desktop 配置锁不可用"))?;
    let credential = gateway_token()?;
    let sets = all_paths()?;
    sync_at(&sets[0], provider, port, &credential)?;
    // Best-effort sync to MSIX package `LocalCache\Local` alongside standard
    // `%LOCALAPPDATA%` so packaged Claude Desktop 2.x and 2.31226+ both work.
    for extra in sets.iter().skip(1) {
        let _ = sync_at(extra, provider, port, &credential);
    }
    Ok(())
}

pub fn restore() -> anyhow::Result<()> {
    let _guard = config_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("Desktop 配置锁不可用"))?;
    let sets = all_paths()?;
    restore_at(&sets[0])?;
    for extra in sets.iter().skip(1) {
        let _ = restore_at(extra);
    }
    Ok(())
}

fn gateway_url(port: u16) -> String {
    format!("{}/claude-desktop", proxy::proxy_base_url(port))
}

fn inspect_profile(paths: &Paths, port: Option<u16>) -> (bool, Option<String>, Vec<String>) {
    // A profile we cannot read is simply not reported as stale; the sync or
    // restore path is where read errors surface with their own message.
    let profile = read_state(&paths.profile)
        .and_then(|state| object_from_state(&state, &paths.profile))
        .ok();
    let stale_models = profile.as_ref().map(stale_model_names).unwrap_or_default();
    let live_url = if paths.snapshot.exists() {
        profile
            .as_ref()
            .and_then(|p| p.get("inferenceGatewayBaseUrl"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    } else {
        None
    };
    let expected_url = port.map(gateway_url);
    let url_matches = match (expected_url.as_deref(), live_url.as_deref()) {
        (Some(exp), Some(actual)) => actual.trim_end_matches('/') == exp.trim_end_matches('/'),
        (None, Some(_)) => true,
        _ => false,
    };
    let configured = paths.snapshot.exists() && url_matches;
    (configured, live_url, stale_models)
}

pub fn status(port: Option<u16>) -> anyhow::Result<DesktopGatewayStatus> {
    let active = proxy::active_selection()?;
    let provider = proxy::desktop_selected_provider()?;
    let paths = paths()?;
    let (configured, url, stale_models) = inspect_profile(&paths, port);
    Ok(DesktopGatewayStatus {
        configured,
        conflict: managed_conflict()
            .ok()
            .and_then(|conflict| conflict.then(|| "检测到管理策略，本地 profile 不会生效".into())),
        url,
        model: provider.as_ref().map(|p| p.model.clone()),
        enabled: active.claude_desktop.enabled,
        provider_id: active.claude_desktop.provider_id,
        stale_models,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PORT: u16 = 12345;
    const TEST_CRED: &str = "test-token";

    fn fixture() -> (Paths, ProviderProfile) {
        let root =
            std::env::temp_dir().join(format!("agent-hub-desktop-test-{}", uuid::Uuid::new_v4()));
        let normal = root.join("Claude");
        let threep = root.join("Claude-3p");
        let library = threep.join("configLibrary");
        (
            Paths {
                normal: normal.join(CONFIG_FILE),
                threep: threep.join(CONFIG_FILE),
                meta: library.join("_meta.json"),
                profile: library.join(format!("{PROFILE_ID}.json")),
                snapshot: root.join("backup.json"),
            },
            serde_json::from_value(json!({
                "id": "test",
                "name": "Test",
                "base_url": "https://example.com",
                "api_key": "test",
                "model": "deepseek-chat"
            }))
            .unwrap(),
        )
    }

    #[test]
    fn empty_provider_model_fails_before_writing() {
        let (paths, mut provider) = fixture();
        provider.model = String::new();
        assert!(sync_at(&paths, &provider, TEST_PORT, TEST_CRED).is_err());
        assert!(!paths.snapshot.exists());
        assert!(!paths.profile.exists());
    }

    #[test]
    fn old_model_profile_upgrades_and_restores_original() {
        let (paths, provider) = fixture();
        let original = br#"{"userSetting":true}"#;
        atomic_write(&paths.profile, original).unwrap();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        // Simulate the applied snapshot and profile from the old real-ID writer.
        let mut old = read_object(&paths.profile).unwrap();
        old["inferenceModels"] = json!(["deepseek-chat"]);
        let bytes = serde_json::to_vec_pretty(&old).unwrap();
        atomic_write(&paths.profile, &bytes).unwrap();
        let mut snapshot = backup(&paths).unwrap();
        snapshot.applied[2].bytes = bytes;
        save_backup(&paths, &snapshot).unwrap();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        let profile = read_object(&paths.profile).unwrap();
        assert_eq!(
            profile["inferenceModels"][0]["name"],
            super::super::claude_desktop_models::SONNET
        );
        assert_eq!(
            profile["inferenceModels"][0]["labelOverride"],
            "deepseek-chat (Sonnet)"
        );
        assert_eq!(
            profile["inferenceGatewayBaseUrl"],
            "http://127.0.0.1:12345/claude-desktop"
        );
        restore_at(&paths).unwrap();
        assert_eq!(std::fs::read(&paths.profile).unwrap(), original);
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    #[test]
    fn profile_roundtrip_preserves_other_profiles() {
        let (paths, provider) = fixture();
        atomic_write(
            &paths.meta,
            br#"{"entries":[{"id":"other","name":"Other"}],"appliedId":"other"}"#,
        )
        .unwrap();
        let original = std::fs::read(&paths.meta).unwrap();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        let meta = read_object(&paths.meta).unwrap();
        assert_eq!(meta["entries"].as_array().unwrap().len(), 2);
        assert_eq!(meta["appliedId"], PROFILE_ID);
        assert_eq!(
            read_object(&paths.profile).unwrap()["inferenceGatewayBaseUrl"],
            "http://127.0.0.1:12345/claude-desktop"
        );
        assert_eq!(
            read_object(&paths.profile).unwrap()["coworkEgressAllowedHosts"],
            json!(["*"])
        );
        restore_at(&paths).unwrap();
        assert_eq!(std::fs::read(&paths.meta).unwrap(), original);
        assert!(!paths.profile.exists());
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    #[test]
    fn egress_allowlist_roundtrip_restores_existing_profile() {
        let (paths, mut provider) = fixture();
        let original = br#"{"coworkEgressAllowedHosts":["example.com"],"unrelated":true}"#;
        atomic_write(&paths.profile, original).unwrap();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        provider.model = "glm-4.6".into();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        let profile = read_object(&paths.profile).unwrap();
        assert_eq!(profile["coworkEgressAllowedHosts"], json!(["example.com"]));
        assert_eq!(profile["unrelated"], json!(true));
        restore_at(&paths).unwrap();
        assert_eq!(std::fs::read(&paths.profile).unwrap(), original);
        assert!(!paths.snapshot.exists());
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    #[test]
    fn egress_allowlist_roundtrip_removes_added_setting() {
        let (paths, provider) = fixture();
        let original = br#"{"unrelated":true}"#;
        atomic_write(&paths.profile, original).unwrap();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        assert_eq!(
            read_object(&paths.profile).unwrap()["coworkEgressAllowedHosts"],
            json!(["*"])
        );
        restore_at(&paths).unwrap();
        assert_eq!(std::fs::read(&paths.profile).unwrap(), original);
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    #[test]
    fn repeated_sync_and_conflict_are_safe() {
        let (paths, mut provider) = fixture();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        provider.model = "glm-4.6".into();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        let mut meta = read_object(&paths.meta).unwrap();
        meta["unrelated"] = json!("external edit");
        atomic_write(&paths.meta, &serde_json::to_vec(&meta).unwrap()).unwrap();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        restore_at(&paths).unwrap();
        assert_eq!(
            read_object(&paths.meta).unwrap()["unrelated"],
            "external edit"
        );
        assert!(!paths.snapshot.exists());
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    #[test]
    fn failed_sync_can_retry_from_pristine_snapshot() {
        let (paths, provider) = fixture();
        let before = paths
            .files()
            .iter()
            .map(|file| read_state(file).unwrap())
            .collect::<Vec<_>>();
        let staged = prepare(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        save_backup(
            &paths,
            &Snapshot {
                before,
                applied: staged,
                credential: None,
            },
        )
        .unwrap();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        restore_at(&paths).unwrap();
        assert!(!paths.meta.exists());
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    #[test]
    fn desktop_preferences_and_profile_settings_survive_switch_and_restore() {
        let (paths, mut provider) = fixture();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        let mut config = read_object(&paths.threep).unwrap();
        config["coworkUserFilesPath"] = json!("user-files");
        config["preferences"] = json!({"theme": "dark"});
        atomic_write(&paths.threep, &serde_json::to_vec(&config).unwrap()).unwrap();
        let mut profile = read_object(&paths.profile).unwrap();
        profile["userAutoMode"] = json!(true);
        profile[EGRESS_FIELD] = json!(["corp.example"]);
        atomic_write(&paths.profile, &serde_json::to_vec(&profile).unwrap()).unwrap();
        provider.model = "glm-4.6".into();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        assert_eq!(
            read_object(&paths.profile).unwrap()[EGRESS_FIELD],
            json!(["corp.example"])
        );
        restore_at(&paths).unwrap();
        assert_eq!(
            read_object(&paths.threep).unwrap()["preferences"],
            config["preferences"]
        );
        assert_eq!(
            read_object(&paths.threep).unwrap()["coworkUserFilesPath"],
            "user-files"
        );
        let profile = read_object(&paths.profile).unwrap();
        assert_eq!(profile["userAutoMode"], true);
        assert_eq!(profile[EGRESS_FIELD], json!(["corp.example"]));
        assert!(profile.get("inferenceProvider").is_none());
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    #[test]
    fn real_gateway_conflict_fails_before_any_write() {
        let (paths, provider) = fixture();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        let mut profile = read_object(&paths.profile).unwrap();
        profile["inferenceGatewayBaseUrl"] = json!("https://external.example");
        atomic_write(&paths.profile, &serde_json::to_vec(&profile).unwrap()).unwrap();
        let current = read_states(&paths).unwrap();
        let snapshot = std::fs::read(&paths.snapshot).unwrap();
        for result in [
            sync_at(&paths, &provider, TEST_PORT, TEST_CRED),
            restore_at(&paths),
        ] {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("inferenceGatewayBaseUrl"));
            for (path, state) in paths.files().iter().zip(&current) {
                assert!(same_state(path, state).unwrap());
            }
            assert_eq!(std::fs::read(&paths.snapshot).unwrap(), snapshot);
        }
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    #[test]
    fn restore_keeps_new_sibling_profiles_and_active_selection() {
        let (paths, provider) = fixture();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        let mut meta = read_object(&paths.meta).unwrap();
        meta["entries"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"other","name":"Other","custom":true}));
        meta["appliedId"] = json!("other");
        atomic_write(&paths.meta, &serde_json::to_vec(&meta).unwrap()).unwrap();
        restore_at(&paths).unwrap();
        let meta = read_object(&paths.meta).unwrap();
        assert_eq!(meta["appliedId"], "other");
        assert_eq!(
            meta["entries"],
            json!([{"id":"other","name":"Other","custom":true}])
        );
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    #[test]
    fn old_snapshot_upgrade_captures_existing_allowlist() {
        let (paths, provider) = fixture();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        let mut snapshot = backup(&paths).unwrap();
        let mut profile = object_from_state(&snapshot.applied[2], &paths.profile).unwrap();
        profile.as_object_mut().unwrap().remove(EGRESS_FIELD);
        snapshot.applied[2].bytes = serde_json::to_vec(&profile).unwrap();
        save_backup(&paths, &snapshot).unwrap();
        profile[EGRESS_FIELD] = json!(["user.example"]);
        atomic_write(&paths.profile, &serde_json::to_vec(&profile).unwrap()).unwrap();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        restore_at(&paths).unwrap();
        assert_eq!(
            read_object(&paths.profile).unwrap(),
            json!({EGRESS_FIELD:["user.example"]})
        );
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    #[test]
    fn formatted_json_and_partially_restored_snapshot_can_retry() {
        let (paths, provider) = fixture();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        for path in paths.files() {
            let value = read_object(&path).unwrap();
            atomic_write(&path, &serde_json::to_vec(&value).unwrap()).unwrap();
        }
        let snapshot = backup(&paths).unwrap();
        write_state(&paths.normal, &snapshot.before[0]).unwrap();
        write_state(&paths.profile, &snapshot.before[2]).unwrap();
        restore_at(&paths).unwrap();
        assert!(paths.files().iter().all(|path| !path.exists()));
        assert!(!paths.snapshot.exists());
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    #[test]
    fn write_failure_rolls_back_to_live_preferences_not_first_backup() {
        let (paths, provider) = fixture();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        let mut config = read_object(&paths.threep).unwrap();
        config["preferences"] = json!({"theme":"dark"});
        atomic_write(&paths.threep, &serde_json::to_vec(&config).unwrap()).unwrap();
        let current = read_states(&paths).unwrap();
        let mut target = current.clone();
        target[0].bytes = br#"{"deploymentMode":"1p"}"#.to_vec();
        target[1].bytes = br#"{"deploymentMode":"1p"}"#.to_vec();
        let mut blocked = paths.clone();
        blocked.profile = paths
            .snapshot
            .parent()
            .unwrap()
            .join("blocked/profile.json");
        atomic_write(blocked.profile.parent().unwrap(), b"not a directory").unwrap();
        assert!(write_changes(&blocked, &current, &target).is_err());
        assert!(same_state(&paths.normal, &current[0]).unwrap());
        assert!(same_state(&paths.threep, &current[1]).unwrap());
        assert_eq!(
            read_object(&paths.threep).unwrap()["preferences"],
            config["preferences"]
        );
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    #[test]
    fn invalid_json_fails_without_writing_profile() {
        let (paths, provider) = fixture();
        atomic_write(&paths.meta, b"[").unwrap();
        assert!(sync_at(&paths, &provider, TEST_PORT, TEST_CRED).is_err());
        assert!(!paths.profile.exists());
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    fn catalog_provider(models: Vec<&str>) -> ProviderProfile {
        serde_json::from_value(json!({
            "id": "test", "name": "Test", "base_url": "https://example.com",
            "api_key": "test", "model": "deepseek-flash[1m]", "models": models
        }))
        .unwrap()
    }

    /// The whole point of the feature: models the user ticked on the provider
    /// reach Desktop as Claude-safe routes labelled with the model's own name.
    #[test]
    fn selected_catalog_models_become_generated_routes() {
        let (paths, _) = fixture();
        let provider = catalog_provider(vec!["deepseek-v4-pro[1m]", "kimi-k3"]);
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();

        let profile = read_object(&paths.profile).unwrap();
        let models = profile["inferenceModels"].as_array().unwrap();
        assert_eq!(models.len(), 5);
        assert_eq!(models[3]["name"], "claude-sonnet-5-r2");
        assert_eq!(models[3]["labelOverride"], "deepseek-v4-pro");
        assert_eq!(models[3]["supports1m"], true);
        assert_eq!(models[4]["name"], "claude-sonnet-5-r3");
        assert_eq!(models[4]["labelOverride"], "kimi-k3");
        // The upstream id never appears as an entry name.
        for entry in models {
            assert!(super::super::claude_desktop_models::is_safe_model_id(
                entry["name"].as_str().unwrap()
            ));
        }
        assert_eq!(profile["modelDiscoveryEnabled"], json!(true));
        assert_eq!(profile["disableDeploymentModeChooser"], json!(true));
        restore_at(&paths).unwrap();
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    /// The state an older build left behind: raw CLI model names that Desktop
    /// silently removes. The card needs to say so, or the user only sees
    /// Desktop's own warning and an almost empty picker.
    #[test]
    fn stale_raw_model_names_are_reported() {
        let (paths, provider) = fixture();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();
        let mut profile = read_object(&paths.profile).unwrap();
        profile["inferenceModels"] = json!(["deepseek-flash[1m]", {"name": "claude-sonnet-5"}]);
        assert_eq!(stale_model_names(&profile), ["deepseek-flash[1m]"]);
        // A profile written by this version has nothing stale in it.
        let fresh = prepare_objects(
            read_objects(&paths, &read_states(&paths).unwrap()).unwrap(),
            &catalog_provider(vec!["kimi-k3"]),
            TEST_PORT,
            TEST_CRED,
        )
        .unwrap();
        let fresh = object_from_state(&fresh[2], &paths.profile).unwrap();
        assert!(stale_model_names(&fresh).is_empty());
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    #[test]
    fn port_drift_is_detected_and_resync_updates_url_preserving_backup() {
        let (paths, provider) = fixture();
        let original = br#"{"userSetting":true}"#;
        atomic_write(&paths.profile, original).unwrap();
        assert_eq!(inspect_profile(&paths, Some(8905)), (false, None, vec![]));

        sync_at(&paths, &provider, 8905, TEST_CRED).unwrap();
        assert_eq!(
            inspect_profile(&paths, Some(8905)),
            (
                true,
                Some("http://127.0.0.1:8905/claude-desktop".into()),
                vec![]
            )
        );
        // Proxy fell back to a new port: live URL is still present, but configured is false.
        assert_eq!(
            inspect_profile(&paths, Some(10354)),
            (
                false,
                Some("http://127.0.0.1:8905/claude-desktop".into()),
                vec![]
            )
        );

        // Startup port sync re-applies with the new port without losing the pre-sync backup.
        sync_at(&paths, &provider, 10354, TEST_CRED).unwrap();
        assert_eq!(
            inspect_profile(&paths, Some(10354)),
            (
                true,
                Some("http://127.0.0.1:10354/claude-desktop".into()),
                vec![]
            )
        );
        restore_at(&paths).unwrap();
        assert_eq!(std::fs::read(&paths.profile).unwrap(), original);
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    /// Claude Desktop 4.4212.0+ seals `inferenceGatewayApiKey` at rest via
    /// Electron `safeStorage` (`__sealed__:v1:<base64>`). Re-syncing and
    /// restoring must accept it (even against a legacy snapshot without the
    /// `credential` field) and preserve the sealed value when the gateway token
    /// has not changed.
    #[test]
    fn sealed_api_key_survives_resync_and_restore() {
        let (paths, mut provider) = fixture();
        let original = br#"{"userSetting":true}"#;
        atomic_write(&paths.profile, original).unwrap();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();

        // Simulate a legacy snapshot created before the `credential` field existed.
        let mut legacy_snapshot = backup(&paths).unwrap();
        legacy_snapshot.credential = None;
        save_backup(&paths, &legacy_snapshot).unwrap();

        // Simulate Claude Desktop 4.4212+ sealing the plaintext key on disk.
        let sealed_v1 = "__sealed__:v1:AQAAANCMnd8BFdERjHoAwE/sealed-token-blob==";
        let mut profile = read_object(&paths.profile).unwrap();
        profile[API_KEY_FIELD] = json!(sealed_v1);
        atomic_write(&paths.profile, &serde_json::to_vec_pretty(&profile).unwrap()).unwrap();

        // Re-sync with updated model and port: must succeed and keep the sealed key intact.
        provider.model = "glm-5.3".into();
        sync_at(&paths, &provider, 10354, TEST_CRED).unwrap();
        let synced = read_object(&paths.profile).unwrap();
        assert_eq!(synced[API_KEY_FIELD], json!(sealed_v1));
        assert_eq!(
            synced["inferenceGatewayBaseUrl"],
            "http://127.0.0.1:10354/claude-desktop"
        );
        assert_eq!(
            synced["inferenceModels"][0]["labelOverride"],
            "glm-5.3 (Sonnet)"
        );

        // If Desktop re-seals into a new ciphertext later, subsequent syncs and restore still work.
        let sealed_again = "__sealed__:v1:AQAAANCMnd8BFdERjHoAwE/re-sealed-blob==";
        let mut profile = read_object(&paths.profile).unwrap();
        profile[API_KEY_FIELD] = json!(sealed_again);
        atomic_write(&paths.profile, &serde_json::to_vec_pretty(&profile).unwrap()).unwrap();

        provider.model = "kimi-k3".into();
        sync_at(&paths, &provider, 10354, TEST_CRED).unwrap();
        assert_eq!(
            read_object(&paths.profile).unwrap()[API_KEY_FIELD],
            json!(sealed_again)
        );

        restore_at(&paths).unwrap();
        assert_eq!(std::fs::read(&paths.profile).unwrap(), original);
        assert!(!paths.snapshot.exists());
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    #[test]
    fn sealed_api_key_rewrites_when_gateway_token_rotates() {
        let (paths, provider) = fixture();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();

        let sealed = "__sealed__:v1:AQAAANCMnd8BFdERjHoAwE/old-token-blob==";
        let mut profile = read_object(&paths.profile).unwrap();
        profile[API_KEY_FIELD] = json!(sealed);
        atomic_write(&paths.profile, &serde_json::to_vec_pretty(&profile).unwrap()).unwrap();

        // Rotating the local gateway token must push the new plaintext token so Desktop re-seals it.
        sync_at(&paths, &provider, TEST_PORT, "rotated-gateway-token").unwrap();
        assert_eq!(
            read_object(&paths.profile).unwrap()[API_KEY_FIELD],
            json!("rotated-gateway-token")
        );
        restore_at(&paths).unwrap();
        assert!(!paths.profile.exists());
        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }

    #[test]
    fn plaintext_or_malformed_api_key_tampering_still_fails() {
        let (paths, provider) = fixture();
        sync_at(&paths, &provider, TEST_PORT, TEST_CRED).unwrap();

        for tampered in ["sk-external-hijack", "__sealed__:", "__sealed__:v1:"] {
            let mut profile = read_object(&paths.profile).unwrap();
            profile[API_KEY_FIELD] = json!(tampered);
            atomic_write(&paths.profile, &serde_json::to_vec_pretty(&profile).unwrap()).unwrap();
            for result in [
                sync_at(&paths, &provider, TEST_PORT, TEST_CRED),
                restore_at(&paths),
            ] {
                assert!(
                    result.unwrap_err().to_string().contains(API_KEY_FIELD),
                    "expected conflict for tampered value {tampered:?}"
                );
            }
        }

        // A sealed key does not bypass conflict detection on other gateway fields.
        let mut profile = read_object(&paths.profile).unwrap();
        profile[API_KEY_FIELD] = json!("__sealed__:v1:AQAAANCMnd8BFdERjHoAwE/blob==");
        profile["inferenceGatewayBaseUrl"] = json!("https://external.example");
        atomic_write(&paths.profile, &serde_json::to_vec_pretty(&profile).unwrap()).unwrap();
        assert!(sync_at(&paths, &provider, TEST_PORT, TEST_CRED)
            .unwrap_err()
            .to_string()
            .contains("inferenceGatewayBaseUrl"));

        let _ = std::fs::remove_dir_all(paths.snapshot.parent().unwrap());
    }
}
