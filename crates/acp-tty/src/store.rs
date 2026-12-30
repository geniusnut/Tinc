//! `acp-tty` 轻量本地持久化存储（`<tinc_config_dir>/acp-tty-state.json`）。
//!
//! 按 `(workspace, service)` 维度持久化：
//! - `autoApprove`：显式 `/approve on|off` 偏好；
//! - `permissionAllow`：按工具签名记录的 `allow_always` 白名单（FIFO 淘汰，上限 500 条）；
//! - `sessionConfig`：每个历史会话选择的 `select` 配置项（如 `model` / `reasoning_effort`，上限 100 会话）。

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use winc_json::Json;

const PERMISSION_ALLOW_CAP: usize = 500;
const SESSION_CONFIG_CAP: usize = 100;
const MAX_STATE_BYTES: u64 = 2 * 1024 * 1024;

static STATE_CACHE: Mutex<Option<(PathBuf, Json)>> = Mutex::new(None);
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ScopeState {
    pub(crate) auto_approve: Option<bool>,
    pub(crate) permission_allow: Vec<String>,
}

/// 返回与 `tinc-app/src/paths.rs` 一致的 `acp-tty` 状态文件路径。
pub(crate) fn state_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")?;
        if home.is_empty() {
            return None;
        }
        Some(
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("tinc")
                .join("acp-tty-state.json"),
        )
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
                Some(PathBuf::from(home).join(".config"))
            })?;
        Some(base.join("tinc").join("acp-tty-state.json"))
    }
    #[cfg(not(unix))]
    {
        let base = std::env::var_os("APPDATA").filter(|v| !v.is_empty())?;
        Some(PathBuf::from(base).join("tinc").join("acp-tty-state.json"))
    }
}

fn empty_root() -> Json {
    let mut root = BTreeMap::new();
    root.insert("version".to_owned(), Json::Number(1.0));
    root.insert("workspaces".to_owned(), Json::Object(BTreeMap::new()));
    Json::Object(root)
}

fn ensure_object<'a>(
    map: &'a mut BTreeMap<String, Json>,
    key: &str,
) -> &'a mut BTreeMap<String, Json> {
    let entry = map
        .entry(key.to_owned())
        .or_insert_with(|| Json::Object(BTreeMap::new()));
    if !matches!(entry, Json::Object(_)) {
        *entry = Json::Object(BTreeMap::new());
    }
    match entry {
        Json::Object(m) => m,
        _ => unreachable!(),
    }
}

fn ensure_array<'a>(map: &'a mut BTreeMap<String, Json>, key: &str) -> &'a mut Vec<Json> {
    let entry = map.entry(key.to_owned()).or_insert_with(|| Json::Array(Vec::new()));
    if !matches!(entry, Json::Array(_)) {
        *entry = Json::Array(Vec::new());
    }
    match entry {
        Json::Array(arr) => arr,
        _ => unreachable!(),
    }
}

fn ensure_scope<'a>(
    root: &'a mut Json,
    workspace: &str,
    service: &str,
) -> &'a mut BTreeMap<String, Json> {
    if !matches!(root, Json::Object(_)) {
        *root = empty_root();
    }
    let root_map = match root {
        Json::Object(m) => m,
        _ => unreachable!(),
    };
    root_map
        .entry("version".to_owned())
        .or_insert(Json::Number(1.0));
    let workspaces = ensure_object(root_map, "workspaces");
    let ws = ensure_object(workspaces, workspace);
    ensure_object(ws, service)
}

fn scope_ref<'a>(root: &'a Json, workspace: &str, service: &str) -> Option<&'a BTreeMap<String, Json>> {
    root.get("workspaces")?
        .get(workspace)?
        .get(service)?
        .as_object()
}

fn read_state_from_disk(path: &Path) -> Json {
    let Ok(meta) = std::fs::metadata(path) else {
        return empty_root();
    };
    if !meta.is_file() || meta.len() > MAX_STATE_BYTES {
        return empty_root();
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return empty_root();
    };
    match Json::parse(&text) {
        Some(v) if matches!(v, Json::Object(_)) => v,
        _ => empty_root(),
    }
}

fn write_atomic_private(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let pid = std::process::id();
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("acp-tty-state.json");
    let tmp = path.with_file_name(format!(".{file_name}.{pid}.{seq}.tmp"));

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let write_res = opts
        .open(&tmp)
        .and_then(|mut f| f.write_all(content.as_bytes()).and_then(|()| f.sync_data()));
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn read_cached_at(path: &Path) -> Json {
    let mut cache = STATE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((cached_path, val)) = cache.as_ref()
        && cached_path == path
    {
        return val.clone();
    }
    let loaded = read_state_from_disk(path);
    *cache = Some((path.to_path_buf(), loaded.clone()));
    loaded
}

fn mutate_at(path: &Path, f: impl FnOnce(&mut Json) -> bool) {
    let mut cache = STATE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let mut root = if let Some((cached_path, val)) = cache.as_ref()
        && cached_path == path
    {
        val.clone()
    } else {
        read_state_from_disk(path)
    };
    if !f(&mut root) {
        return;
    }
    let payload = root.compact();
    if write_atomic_private(path, &payload).is_ok() {
        *cache = Some((path.to_path_buf(), root));
    }
}

pub(crate) fn load_scope_at(path: &Path, workspace: &str, service: &str) -> ScopeState {
    if workspace.is_empty() || service.is_empty() {
        return ScopeState::default();
    }
    let root = read_cached_at(path);
    let Some(scope) = scope_ref(&root, workspace, service) else {
        return ScopeState::default();
    };
    let auto_approve = scope.get("autoApprove").and_then(Json::as_bool);
    let permission_allow = scope
        .get("permissionAllow")
        .and_then(Json::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Json::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    ScopeState {
        auto_approve,
        permission_allow,
    }
}

#[cfg(unix)]
pub(crate) fn remember_auto_approve_at(path: &Path, workspace: &str, service: &str, enabled: bool) {
    if workspace.is_empty() || service.is_empty() {
        return;
    }
    mutate_at(path, |root| {
        let scope = ensure_scope(root, workspace, service);
        scope.insert("autoApprove".to_owned(), Json::Bool(enabled));
        true
    });
}

pub(crate) fn remember_permission_allowed_at(
    path: &Path,
    workspace: &str,
    service: &str,
    signature: &str,
) {
    let sig = signature.trim();
    if workspace.is_empty() || service.is_empty() || sig.is_empty() {
        return;
    }
    mutate_at(path, |root| {
        let scope = ensure_scope(root, workspace, service);
        let arr = ensure_array(scope, "permissionAllow");
        if arr.iter().any(|item| item.as_str() == Some(sig)) {
            return false;
        }
        arr.push(Json::String(sig.to_owned()));
        if arr.len() > PERMISSION_ALLOW_CAP {
            let drop_n = arr.len() - PERMISSION_ALLOW_CAP;
            arr.drain(..drop_n);
        }
        true
    });
}

#[cfg(unix)]
pub(crate) fn remember_session_config_at(
    path: &Path,
    workspace: &str,
    service: &str,
    session_id: &str,
    config_id: &str,
    value: &str,
) {
    if workspace.is_empty()
        || service.is_empty()
        || session_id.is_empty()
        || config_id.is_empty()
        || value.is_empty()
    {
        return;
    }
    mutate_at(path, |root| {
        let scope = ensure_scope(root, workspace, service);
        let sessions = ensure_object(scope, "sessionConfig");
        if !sessions.contains_key(session_id)
            && sessions.len() >= SESSION_CONFIG_CAP
            && let Some(first_key) = sessions.keys().next().cloned()
        {
            sessions.remove(&first_key);
        }
        let cfg = ensure_object(sessions, session_id);
        cfg.insert(config_id.to_owned(), Json::String(value.to_owned()));
        true
    });
}

pub(crate) fn load_session_config_at(
    path: &Path,
    workspace: &str,
    service: &str,
    session_id: &str,
) -> Vec<(String, String)> {
    if workspace.is_empty() || service.is_empty() || session_id.is_empty() {
        return Vec::new();
    }
    let root = read_cached_at(path);
    let Some(scope) = scope_ref(&root, workspace, service) else {
        return Vec::new();
    };
    let Some(cfg) = scope
        .get("sessionConfig")
        .and_then(|v| v.get(session_id))
        .and_then(Json::as_object)
    else {
        return Vec::new();
    };
    cfg.iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
        .collect()
}

pub(crate) fn load_scope(workspace: &str, service: &str) -> ScopeState {
    let Some(path) = state_path() else {
        return ScopeState::default();
    };
    load_scope_at(&path, workspace, service)
}

#[cfg(unix)]
pub(crate) fn remember_auto_approve(workspace: &str, service: &str, enabled: bool) {
    if let Some(path) = state_path() {
        remember_auto_approve_at(&path, workspace, service, enabled);
    }
}

pub(crate) fn remember_permission_allowed(workspace: &str, service: &str, signature: &str) {
    if let Some(path) = state_path() {
        remember_permission_allowed_at(&path, workspace, service, signature);
    }
}

#[cfg(unix)]
pub(crate) fn remember_session_config(
    workspace: &str,
    service: &str,
    session_id: &str,
    config_id: &str,
    value: &str,
) {
    if let Some(path) = state_path() {
        remember_session_config_at(&path, workspace, service, session_id, config_id, value);
    }
}

pub(crate) fn load_session_config(
    workspace: &str,
    service: &str,
    session_id: &str,
) -> Vec<(String, String)> {
    let Some(path) = state_path() else {
        return Vec::new();
    };
    load_session_config_at(&path, workspace, service, session_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_state_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "acp-tty-store-test-{}-{}-{tag}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir.join("acp-tty-state.json")
    }

    #[test]
    fn roundtrips_auto_approve_signatures_and_session_config() {
        let path = temp_state_path("roundtrip");
        let ws = "/tmp/project";
        let svc = "dsh";

        #[cfg(unix)]
        remember_auto_approve_at(&path, ws, svc, true);
        remember_permission_allowed_at(&path, ws, svc, "execute:cargo");
        remember_permission_allowed_at(&path, ws, svc, "execute:cargo");
        remember_permission_allowed_at(&path, ws, svc, "edit:src/main.rs");
        #[cfg(unix)]
        remember_session_config_at(&path, ws, svc, "s1", "model", "deepseek-chat");
        #[cfg(unix)]
        remember_session_config_at(&path, ws, svc, "s1", "reasoning_effort", "high");

        // 清空内存缓存，验证真正从磁盘读回。
        if let Ok(mut cache) = STATE_CACHE.lock() {
            *cache = None;
        }
        let scope = load_scope_at(&path, ws, svc);
        #[cfg(unix)]
        assert_eq!(scope.auto_approve, Some(true));
        assert_eq!(
            scope.permission_allow,
            vec!["execute:cargo".to_owned(), "edit:src/main.rs".to_owned()]
        );
        #[cfg(unix)]
        assert_eq!(
            load_session_config_at(&path, ws, svc, "s1"),
            vec![
                ("model".to_owned(), "deepseek-chat".to_owned()),
                ("reasoning_effort".to_owned(), "high".to_owned()),
            ]
        );

        let _ = std::fs::remove_file(&path);
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn permission_allow_enforces_fifo_cap() {
        let path = temp_state_path("cap");
        let ws = "/tmp/cap";
        let svc = "claude";
        for i in 0..(PERMISSION_ALLOW_CAP + 5) {
            remember_permission_allowed_at(&path, ws, svc, &format!("sig-{i}"));
        }
        let scope = load_scope_at(&path, ws, svc);
        assert_eq!(scope.permission_allow.len(), PERMISSION_ALLOW_CAP);
        assert_eq!(scope.permission_allow.first().map(String::as_str), Some("sig-5"));
        let expected_last = format!("sig-{}", PERMISSION_ALLOW_CAP + 4);
        assert_eq!(
            scope.permission_allow.last().map(String::as_str),
            Some(expected_last.as_str())
        );

        let _ = std::fs::remove_file(&path);
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
