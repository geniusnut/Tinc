//! `DeepSeek` Harness ACP JSON-RPC 2.0 NDJSON 桥接与模型/推理强度配置解析。

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use winc_json::{Json, JsonWriter};
use crate::registry::AcpServerSpec;

use super::osc::{sanitize_inline, sanitize_multiline, sanitize_title};
use super::ui::TerminalUI;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SessionMode {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SessionModes {
    pub(crate) current_mode_id: Option<String>,
    pub(crate) available_modes: Vec<SessionMode>,
}

impl SessionModes {
    pub(crate) fn current_label(&self) -> Option<String> {
        let cur = self.current_mode_id.as_deref()?;
        if let Some(m) = self.available_modes.iter().find(|m| m.id == cur) {
            Some(m.name.clone())
        } else {
            Some(cur.to_owned())
        }
    }

    #[cfg(unix)]
    pub(crate) fn picker_options(&self) -> Vec<PickerOption> {
        let cur = self.current_mode_id.as_deref().unwrap_or("");
        self.available_modes
            .iter()
            .map(|m| PickerOption {
                value: m.id.clone(),
                label: m.name.clone(),
                detail: m.description.clone(),
                is_current: !cur.is_empty() && m.id == cur,
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthMethod {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) description: String,
}

#[derive(Debug, Clone)]
pub(crate) struct SessionInit {
    pub(crate) session_id: String,
    pub(crate) config_opts: Vec<Json>,
    pub(crate) modes: SessionModes,
    pub(crate) auth_methods: Vec<AuthMethod>,
}

/// 解析 ACP `initialize` 响应中的 `authMethods` 数组。
pub(crate) fn parse_auth_methods(init_result: &Json) -> Vec<AuthMethod> {
    let Some(arr) = init_result.get("authMethods").and_then(Json::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(raw_id) = item.get("id").and_then(Json::as_str) else {
            continue;
        };
        let id = sanitize_inline(raw_id.trim());
        if id.is_empty() {
            continue;
        }
        let name = item
            .get("name")
            .and_then(Json::as_str)
            .map(|s| sanitize_inline(s.trim()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.clone());
        let description = item
            .get("description")
            .and_then(Json::as_str)
            .map(|s| sanitize_inline(s.trim()))
            .unwrap_or_default();
        out.push(AuthMethod {
            id,
            name,
            description,
        });
    }
    out
}

/// 校验服务端下发的 `params.sessionId` 是否与当前活动会话一致（缺失或任一为空时放行，兼容省略字段的服务端）。
fn session_id_matches(params: &Json, active_sid: &str) -> bool {
    if active_sid.is_empty() {
        return true;
    }
    match params
        .get("sessionId")
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(sid) => sid == active_sid,
        None => true,
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExtraConfigMeta {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) current_label: String,
}

pub(crate) fn parse_session_modes(result: &Json) -> SessionModes {
    let Some(modes_val) = result.get("modes") else {
        return SessionModes::default();
    };
    let current_mode_id = modes_val
        .get("currentModeId")
        .or_else(|| modes_val.get("current_mode_id"))
        .and_then(Json::as_str)
        .map(|s| sanitize_inline(s.trim()))
        .filter(|s| !s.is_empty());
    let mut available_modes = Vec::new();
    if let Some(arr) = modes_val
        .get("availableModes")
        .or_else(|| modes_val.get("available_modes"))
        .and_then(Json::as_array)
    {
        for item in arr {
            let Some(raw_id) = item.get("id").and_then(Json::as_str) else {
                continue;
            };
            let id = sanitize_inline(raw_id.trim());
            if id.is_empty() {
                continue;
            }
            let name = item
                .get("name")
                .and_then(Json::as_str)
                .map(|s| sanitize_inline(s.trim()))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| id.clone());
            let description = item
                .get("description")
                .and_then(Json::as_str)
                .map(|s| sanitize_inline(s.trim()))
                .unwrap_or_default();
            available_modes.push(SessionMode {
                id,
                name,
                description,
            });
        }
    }
    SessionModes {
        current_mode_id,
        available_modes,
    }
}

fn find_config_item<'a>(config_options: &'a [Json], config_id: &str) -> Option<&'a Json> {
    config_options
        .iter()
        .find(|o| o.get("id").and_then(Json::as_str) == Some(config_id))
}

fn collect_select_entries(opt: &Json) -> Vec<&Json> {
    let mut entries = Vec::new();
    if let Some(options) = opt.get("options").and_then(Json::as_array) {
        for item in options {
            if let Some(sub) = item.get("options").and_then(Json::as_array) {
                entries.extend(sub.iter());
            } else {
                entries.push(item);
            }
        }
    }
    entries
}

fn extract_option_label(opt: &Json, value: &str) -> Option<String> {
    collect_select_entries(opt).into_iter().find_map(|entry| {
        (entry.get("value").and_then(Json::as_str) == Some(value)).then(|| {
            entry
                .get("name")
                .and_then(Json::as_str)
                .map(|s| sanitize_inline(s.trim()))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| sanitize_inline(value))
        })
    })
}

pub(crate) fn find_mode_config_id(config_options: &[Json]) -> Option<String> {
    config_options.iter().find_map(|o| {
        let id = o.get("id").and_then(Json::as_str)?;
        let cat = o.get("category").and_then(Json::as_str);
        if id == "mode" || cat == Some("mode") {
            Some(id.to_owned())
        } else {
            None
        }
    })
}

pub(crate) fn format_mode_label(config_options: &[Json], modes: &SessionModes) -> Option<String> {
    if let Some(mode_id) = find_mode_config_id(config_options)
        && let Some(opt) = find_config_item(config_options, &mode_id)
        && let Some(cur) = opt
            .get("currentValue")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return Some(extract_option_label(opt, cur).unwrap_or_else(|| sanitize_inline(cur)));
    }
    modes.current_label()
}

/// 根据 `current_mode_update` 指定的模式 ID 解析显示名（优先 `modes.available_modes`，再查 `configOptions` 模式项，最后回退原 ID），
/// 避免服务端同时下发 `configOptions` 与 `current_mode_update` 时旧 `currentValue` 遮蔽新模式。
pub(crate) fn resolve_mode_label_for_id(
    config_options: &[Json],
    modes: &SessionModes,
    mode_id: &str,
) -> String {
    if let Some(m) = modes.available_modes.iter().find(|m| m.id == mode_id) {
        return m.name.clone();
    }
    if let Some(cfg_id) = find_mode_config_id(config_options)
        && let Some(opt) = find_config_item(config_options, &cfg_id)
        && let Some(label) = extract_option_label(opt, mode_id)
    {
        return label;
    }
    sanitize_inline(mode_id)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ModelOption {
    provider: String,
    model_id: String,
    opaque_value: String,
    label: String,
}

impl ModelOption {
    fn display_id(&self) -> String {
        if self.provider.is_empty() {
            self.model_id.clone()
        } else {
            format!("{}/{}", self.provider, self.model_id)
        }
    }

    fn readable_name(&self) -> String {
        let name = self.label.trim();
        if !name.is_empty() {
            name.to_owned()
        } else {
            self.display_id()
        }
    }
}

fn parse_model_options(config_options: &[Json]) -> (Vec<ModelOption>, Option<String>) {
    let Some(opt) = config_options
        .iter()
        .find(|o| o.get("id").and_then(Json::as_str) == Some("model"))
    else {
        return (Vec::new(), None);
    };
    let mut entries = Vec::new();
    if let Some(options) = opt.get("options").and_then(Json::as_array) {
        for item in options {
            if let Some(sub) = item.get("options").and_then(Json::as_array) {
                let group = item.get("group").and_then(Json::as_str).unwrap_or("");
                for entry in sub {
                    push_model_entry(&mut entries, group, entry);
                }
            } else {
                push_model_entry(&mut entries, "", item);
            }
        }
    }
    let current = opt
        .get("currentValue")
        .and_then(Json::as_str)
        .map(str::to_owned);
    (entries, current)
}

fn push_model_entry(entries: &mut Vec<ModelOption>, group: &str, entry: &Json) {
    let val = entry.get("value").and_then(Json::as_str).unwrap_or("");
    let mut prov = group.to_owned();
    let mut model_id = val.to_owned();
    if let Some(Json::Array(arr)) = Json::parse(val)
        && arr.len() == 2
        && let (Some(p), Some(m)) = (arr[0].as_str(), arr[1].as_str())
    {
        prov = p.to_owned();
        model_id = m.to_owned();
    }
    let label = entry
        .get("name")
        .and_then(Json::as_str)
        .unwrap_or(&model_id)
        .to_owned();
    entries.push(ModelOption {
        provider: sanitize_title(&prov),
        model_id: sanitize_title(&model_id),
        opaque_value: val.to_owned(),
        label: sanitize_title(&label),
    });
}

pub(super) fn resolve_model_value(
    config_options: &[Json],
    target: &str,
) -> Result<String, String> {
    let (entries, _) = parse_model_options(config_options);
    if entries.is_empty() {
        return Err("ACP session advertised no selectable models".to_owned());
    }
    if let Some(hit) = entries.iter().find(|e| e.opaque_value == target) {
        return Ok(hit.opaque_value.clone());
    }
    if let Some(hit) = entries
        .iter()
        .find(|e| !e.provider.is_empty() && e.display_id() == target)
    {
        return Ok(hit.opaque_value.clone());
    }
    let bare: Vec<&ModelOption> = entries.iter().filter(|e| e.model_id == target).collect();
    if bare.len() == 1 {
        return Ok(bare[0].opaque_value.clone());
    }
    if bare.len() > 1 {
        let choices = bare
            .iter()
            .map(|e| e.display_id())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!("ambiguous model {target:?}; use one of: {choices}"));
    }
    let by_name: Vec<&ModelOption> = entries
        .iter()
        .filter(|e| e.readable_name().eq_ignore_ascii_case(target))
        .collect();
    if by_name.len() == 1 {
        return Ok(by_name[0].opaque_value.clone());
    }
    if by_name.len() > 1 {
        let choices = by_name
            .iter()
            .map(|e| e.display_id())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!("ambiguous model {target:?}; use one of: {choices}"));
    }
    let avail = entries
        .iter()
        .take(12)
        .map(ModelOption::display_id)
        .collect::<Vec<_>>()
        .join(", ");
    let suffix = if entries.len() > 12 { "..." } else { "" };
    Err(format!("unknown model {target:?}; available: {avail}{suffix}"))
}

pub(super) fn format_model_label(config_options: &[Json]) -> String {
    let (entries, current) = parse_model_options(config_options);
    let model = if let Some(cur) = current.as_deref() {
        if let Some(e) = entries.iter().find(|e| e.opaque_value == cur) {
            e.readable_name()
        } else {
            sanitize_title(cur)
        }
    } else {
        "default".to_owned()
    };
    if let Some((_, effort)) = parse_effort_options(config_options)
        && !effort.is_empty()
    {
        format!("{model} · {}", sanitize_title(effort))
    } else {
        model
    }
}

/// 供 `/model`、`/thinking`、`/mode`、`/config` 键盘交互选择列表使用的结构化选项。
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PickerOption {
    pub(super) value: String,
    pub(super) label: String,
    pub(super) detail: String,
    pub(super) is_current: bool,
}

/// 从通用 ACP `select` 配置项提取选项列表（支持平铺与 `group` 分组）。
#[cfg(unix)]
pub(crate) fn list_config_picker_options(
    config_options: &[Json],
    config_id: &str,
) -> Vec<PickerOption> {
    find_config_item(config_options, config_id)
        .map(list_config_picker_options_from_item)
        .unwrap_or_default()
}

#[cfg(unix)]
fn list_config_picker_options_from_item(opt: &Json) -> Vec<PickerOption> {
    let current = opt
        .get("currentValue")
        .and_then(Json::as_str)
        .unwrap_or("");
    let mut out = Vec::new();
    if let Some(options) = opt.get("options").and_then(Json::as_array) {
        for item in options {
            if let Some(sub) = item.get("options").and_then(Json::as_array) {
                let group = item
                    .get("group")
                    .and_then(Json::as_str)
                    .map(|s| sanitize_inline(s.trim()))
                    .unwrap_or_default();
                for entry in sub {
                    push_generic_picker_entry(&mut out, &group, entry, current);
                }
            } else {
                push_generic_picker_entry(&mut out, "", item, current);
            }
        }
    }
    out
}

#[cfg(unix)]
fn push_generic_picker_entry(out: &mut Vec<PickerOption>, group: &str, entry: &Json, current: &str) {
    let Some(val) = entry.get("value").and_then(Json::as_str) else {
        return;
    };
    let label = entry
        .get("name")
        .and_then(Json::as_str)
        .map(|s| sanitize_inline(s.trim()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| sanitize_inline(val));
    let desc = entry
        .get("description")
        .and_then(Json::as_str)
        .map(|s| sanitize_inline(s.trim()))
        .unwrap_or_default();
    let detail = match (!desc.is_empty(), !group.is_empty()) {
        (true, true) => format!("{group} · {desc}"),
        (true, false) => desc,
        (false, true) => group.to_owned(),
        (false, false) => String::new(),
    };
    out.push(PickerOption {
        value: val.to_owned(),
        label,
        detail,
        is_current: val == current,
    });
}

/// 枚举除 `model` / `reasoning_effort` / `mode` 之外的可选 ACP `configOptions`。
#[cfg(unix)]
pub(crate) fn list_extra_config_options(config_options: &[Json]) -> Vec<ExtraConfigMeta> {
    let mode_id = find_mode_config_id(config_options);
    let mut out = Vec::new();
    for item in config_options {
        let Some(raw_id) = item.get("id").and_then(Json::as_str) else {
            continue;
        };
        if matches!(raw_id, "model" | "reasoning_effort")
            || mode_id.as_deref() == Some(raw_id)
            || item.get("category").and_then(Json::as_str) == Some("mode")
        {
            continue;
        }
        let options = list_config_picker_options_from_item(item);
        if options.is_empty() {
            continue;
        }
        let name = item
            .get("name")
            .and_then(Json::as_str)
            .map(|s| sanitize_inline(s.trim()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| sanitize_inline(raw_id));
        let current_label = options
            .iter()
            .find(|o| o.is_current)
            .map(|o| o.label.clone())
            .or_else(|| {
                item.get("currentValue")
                    .and_then(Json::as_str)
                    .map(|s| sanitize_inline(s.trim()))
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default();
        out.push(ExtraConfigMeta {
            id: raw_id.to_owned(),
            name,
            current_label,
        });
    }
    out
}

/// 按精确忽略大小写匹配 `value` / `label`，其次唯一子串匹配，供 `/mode` 与 `/config` 共用。
#[cfg(unix)]
pub(crate) fn resolve_picker_option<'a>(
    options: &'a [PickerOption],
    query: &str,
) -> Result<&'a PickerOption, String> {
    let q = query.trim();
    if options.is_empty() {
        return Err("no selectable options advertised by ACP session".to_owned());
    }
    let exact: Vec<&PickerOption> = options
        .iter()
        .filter(|o| o.value.eq_ignore_ascii_case(q) || o.label.eq_ignore_ascii_case(q))
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0]);
    }
    if exact.len() > 1 {
        let choices = exact
            .iter()
            .map(|o| o.value.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!("ambiguous value {q:?}; use one of: {choices}"));
    }
    let q_lower = q.to_ascii_lowercase();
    let partial: Vec<&PickerOption> = options
        .iter()
        .filter(|o| {
            o.value.to_ascii_lowercase().contains(&q_lower)
                || o.label.to_ascii_lowercase().contains(&q_lower)
        })
        .collect();
    if partial.len() == 1 {
        return Ok(partial[0]);
    }
    if partial.len() > 1 {
        let choices = partial
            .iter()
            .map(|o| o.value.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!("ambiguous value {q:?}; use one of: {choices}"));
    }
    let avail = options
        .iter()
        .take(12)
        .map(|o| o.value.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let suffix = if options.len() > 12 { "..." } else { "" };
    Err(format!("unknown value {q:?}; available: {avail}{suffix}"))
}

#[cfg(unix)]
pub(crate) fn resolve_config_option(
    config_options: &[Json],
    config_id: &str,
    query: &str,
) -> Result<PickerOption, String> {
    let options = list_config_picker_options(config_options, config_id);
    if options.is_empty() {
        return Err(format!("ACP config option {config_id:?} has no selectable values"));
    }
    resolve_picker_option(&options, query).cloned()
}

/// 返回可供交互列表选择的 ACP 模型选项（供 `/model` 键盘选择器使用）。
#[cfg(unix)]
pub(super) fn list_model_picker_options(config_options: &[Json]) -> Vec<PickerOption> {
    let (entries, current) = parse_model_options(config_options);
    let cur = current.as_deref().unwrap_or("");
    entries
        .into_iter()
        .map(|entry| {
            let name = entry.readable_name();
            let id = entry.display_id();
            let detail = if !id.is_empty() && id != name {
                id
            } else {
                String::new()
            };
            PickerOption {
                is_current: entry.opaque_value == cur,
                value: entry.opaque_value,
                label: name,
                detail,
            }
        })
        .collect()
}

fn parse_effort_options(config_options: &[Json]) -> Option<(Vec<&str>, &str)> {
    let opt = find_config_item(config_options, "reasoning_effort")?;
    let current = opt
        .get("currentValue")
        .and_then(Json::as_str)
        .unwrap_or("");
    let values = collect_select_entries(opt)
        .into_iter()
        .filter_map(|entry| entry.get("value").and_then(Json::as_str))
        .collect();
    Some((values, current))
}

/// 返回可供交互列表选择的思考/推理强度选项（供 `/thinking` 键盘选择器使用）。
#[cfg(unix)]
pub(super) fn list_effort_picker_options(config_options: &[Json]) -> Vec<PickerOption> {
    let Some((values, current)) = parse_effort_options(config_options) else {
        return Vec::new();
    };
    values
        .into_iter()
        .map(|v| PickerOption {
            value: v.to_owned(),
            label: sanitize_title(v),
            detail: String::new(),
            is_current: v == current,
        })
        .collect()
}

pub(super) fn resolve_effort_value(
    config_options: &[Json],
    effort: &str,
) -> Result<String, String> {
    let Some((valid, _)) = parse_effort_options(config_options) else {
        return Err("active model does not support --effort (no reasoning_effort option)".to_owned());
    };
    if !valid.is_empty() && !valid.contains(&effort) {
        let choices = valid
            .iter()
            .map(|v| sanitize_title(v))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "unsupported effort {effort:?}; choose from: {}",
            choices
        ));
    }
    Ok(effort.to_owned())
}

enum PendingSlot {
    Waiting,
    Response(Json),
    Eof,
}

struct PendingState {
    next_id: u64,
    eof: bool,
    slots: HashMap<u64, Arc<(Mutex<PendingSlot>, Condvar)>>,
}

/// ACP NDJSON / stderr 单行上限：防止异常或恶意服务端持续输出无换行的超长行耗尽内存。
const MAX_NDJSON_LINE_BYTES: usize = 8 * 1024 * 1024;

enum CappedLine {
    Line(Vec<u8>),
    TooLong,
    Eof,
}

/// 读取一行原始字节，但仅在行长度不超过 `max` 时累积；超长行会被完整丢弃到换行（或 EOF）为止，
/// 既不无限分配内存，也不会把超长行的残余误当作下一条协议消息。
fn read_line_capped(reader: &mut impl BufRead, max: usize) -> std::io::Result<CappedLine> {
    let mut buf = Vec::new();
    let mut too_long = false;
    loop {
        let (take, newline) = {
            let available = match reader.fill_buf() {
                Ok(bytes) => bytes,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            if available.is_empty() {
                return Ok(if too_long {
                    CappedLine::TooLong
                } else if buf.is_empty() {
                    CappedLine::Eof
                } else {
                    CappedLine::Line(buf)
                });
            }
            match available.iter().position(|&b| b == b'\n') {
                Some(at) => {
                    if !too_long {
                        if buf.len().saturating_add(at) > max {
                            too_long = true;
                            buf.clear();
                            buf.shrink_to_fit();
                        } else {
                            buf.extend_from_slice(&available[..at]);
                        }
                    }
                    (at + 1, true)
                }
                None => {
                    if !too_long {
                        if buf.len().saturating_add(available.len()) > max {
                            too_long = true;
                            buf.clear();
                            buf.shrink_to_fit();
                        } else {
                            buf.extend_from_slice(available);
                        }
                    }
                    (available.len(), false)
                }
            }
        };
        reader.consume(take);
        if newline {
            return Ok(if too_long {
                CappedLine::TooLong
            } else {
                CappedLine::Line(buf)
            });
        }
    }
}

const RPC_LOG_CAP: usize = 400;
const RPC_LOG_LINE_MAX: usize = 240;

pub(super) struct AcpBridge {
    stdin: Mutex<Option<ChildStdin>>,
    pending: Mutex<PendingState>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    rpc_log: Mutex<VecDeque<String>>,
    started_at: Instant,
}

impl AcpBridge {
    pub(super) fn spawn(
        spec: &AcpServerSpec,
        cwd: &Path,
        skip_permissions: bool,
        ui: Arc<TerminalUI>,
    ) -> Result<(Arc<Self>, Child), String> {
        let mut cmd = Command::new(&spec.program);
        for arg in &spec.args {
            cmd.arg(arg);
        }
        cmd.current_dir(cwd);
        if let Some(path) = crate::registry::child_path_env(&spec.program) {
            cmd.env("PATH", path);
        }
        if skip_permissions && spec.dsh_approve_env {
            cmd.env("DSH_PERMISSION_MODE", "danger-full-access");
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // 独立进程组，便于退出或强杀时连同 `dsh-ptc-runtime-node` 等孙进程一并回收，
            // 防止孤儿孙进程长期持有 stdout 管道或驻留后台。
            cmd.process_group(0);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to launch `{}`: {e}", spec.program))?;
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "failed to capture dsh stdout".to_owned())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "failed to capture dsh stderr".to_owned())?;

        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(20)));
        let bridge = Arc::new(Self {
            stdin: Mutex::new(stdin),
            pending: Mutex::new(PendingState {
                next_id: 0,
                eof: false,
                slots: HashMap::new(),
            }),
            stderr_tail: Arc::clone(&stderr_tail),
            rpc_log: Mutex::new(VecDeque::with_capacity(64)),
            started_at: Instant::now(),
        });

        // stderr 尾部缓存线程
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            loop {
                match read_line_capped(&mut reader, MAX_NDJSON_LINE_BYTES) {
                    Ok(CappedLine::Line(bytes)) => {
                        let text = String::from_utf8_lossy(&bytes);
                        let trimmed = text.trim_end_matches(['\r', '\n']).trim();
                        if !trimmed.is_empty()
                            && let Ok(mut tail) = stderr_tail.lock()
                        {
                            if tail.len() >= 20 {
                                tail.pop_front();
                            }
                            tail.push_back(trimmed.to_owned());
                        }
                    }
                    Ok(CappedLine::TooLong) => {}
                    Ok(CappedLine::Eof) | Err(_) => break,
                }
            }
        });

        // stdout NDJSON-RPC 读线程
        let reader_bridge = Arc::clone(&bridge);
        let reader_ui = Arc::clone(&ui);
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_line_capped(&mut reader, MAX_NDJSON_LINE_BYTES) {
                    Ok(CappedLine::Line(bytes)) => {
                        let text = String::from_utf8_lossy(&bytes);
                        let trimmed = text.trim();
                        if !trimmed.is_empty()
                            && let Some(msg) = Json::parse(trimmed)
                        {
                            reader_bridge.dispatch_incoming(msg, &reader_ui);
                        }
                    }
                    Ok(CappedLine::TooLong) => {}
                    Ok(CappedLine::Eof) | Err(_) => break,
                }
            }
            reader_bridge.mark_eof();
            reader_ui.on_process_exit();
        });

        Ok((bridge, child))
    }

    pub(super) fn stderr_summary(&self) -> String {
        self.stderr_tail
            .lock()
            .map(|t| {
                sanitize_multiline(&t.iter().cloned().collect::<Vec<_>>().join(" | "))
            })
            .unwrap_or_default()
    }

    pub(super) fn push_rpc_log(&self, line: &str) {
        let elapsed = self.started_at.elapsed().as_secs_f64();
        let clean = sanitize_inline(line);
        let entry = format!("+{elapsed:.1}s {clean}");
        let entry = if entry.chars().count() > RPC_LOG_LINE_MAX {
            let mut s: String = entry.chars().take(RPC_LOG_LINE_MAX.saturating_sub(1)).collect();
            s.push('…');
            s
        } else {
            entry
        };
        if let Ok(mut log) = self.rpc_log.lock() {
            if log.len() >= RPC_LOG_CAP {
                log.pop_front();
            }
            log.push_back(entry);
        }
    }

    #[cfg(unix)]
    pub(super) fn recent_rpc_logs(&self, limit: usize) -> Vec<String> {
        let Ok(log) = self.rpc_log.lock() else {
            return Vec::new();
        };
        let keep = limit.min(log.len());
        log.iter().skip(log.len() - keep).cloned().collect()
    }

    #[cfg(test)]
    pub(super) fn dummy_for_test() -> Self {
        Self {
            stdin: Mutex::new(None),
            pending: Mutex::new(PendingState {
                next_id: 0,
                eof: false,
                slots: HashMap::new(),
            }),
            stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
            rpc_log: Mutex::new(VecDeque::new()),
            started_at: Instant::now(),
        }
    }

    pub(super) fn close_stdin(&self) {
        if let Ok(mut guard) = self.stdin.lock() {
            guard.take();
        }
    }

    fn send_raw_line(&self, line: &str) -> Result<(), String> {
        let mut guard = self
            .stdin
            .lock()
            .map_err(|_| "dsh stdin lock poisoned".to_owned())?;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| "dsh stdin closed".to_owned())?;
        stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("dsh stdin write failed: {e}"))
    }

    pub(super) fn request(
        &self,
        method: &str,
        write_params: impl FnOnce(&mut JsonWriter),
        timeout: Option<Duration>,
    ) -> Result<Json, String> {
        let (req_id, slot) = {
            let mut st = self
                .pending
                .lock()
                .map_err(|_| "pending lock poisoned".to_owned())?;
            if st.eof {
                return Err("ACP process has exited".to_owned());
            }
            st.next_id += 1;
            let id = st.next_id;
            let slot = Arc::new((Mutex::new(PendingSlot::Waiting), Condvar::new()));
            st.slots.insert(id, Arc::clone(&slot));
            (id, slot)
        };

        let mut w = JsonWriter::with_capacity(256);
        w.object(|w| {
            w.field_str("jsonrpc", "2.0");
            w.field_display("id", req_id);
            w.field_str("method", method);
            w.field_object("params", write_params);
        });
        let req_started = Instant::now();
        let payload = w.into_string();
        if let Err(err) = self.send_raw_line(&payload) {
            if let Ok(mut st) = self.pending.lock() {
                st.slots.remove(&req_id);
            }
            self.push_rpc_log(&format!("-> {method} send err: {err}"));
            return Err(err);
        }

        let (lock, cvar) = &*slot;
        let mut guard = lock
            .lock()
            .map_err(|_| "response slot lock poisoned".to_owned())?;
        let deadline = timeout.map(|d| Instant::now() + d);
        while matches!(*guard, PendingSlot::Waiting) {
            if let Some(dl) = deadline {
                let now = Instant::now();
                if now >= dl {
                    // 先释放 slot 锁再取 pending 锁：`mark_eof` 会持有 pending 再逐个通知 slot，
                    // 两条相反加锁顺序相遇会形成 ABBA 死锁。
                    drop(guard);
                    if let Ok(mut st) = self.pending.lock() {
                        st.slots.remove(&req_id);
                    }
                    let ms = req_started.elapsed().as_millis();
                    self.push_rpc_log(&format!("-> {method} timeout ({ms}ms)"));
                    return Err(format!("ACP {method} timed out"));
                }
                let (g, _) = cvar
                    .wait_timeout(guard, dl - now)
                    .map_err(|_| "condvar wait poisoned".to_owned())?;
                guard = g;
            } else {
                guard = cvar
                    .wait(guard)
                    .map_err(|_| "condvar wait poisoned".to_owned())?;
            }
        }
        let ms = req_started.elapsed().as_millis();
        match std::mem::replace(&mut *guard, PendingSlot::Eof) {
            PendingSlot::Response(msg) => {
                if let Some(err) = msg.get("error") {
                    let code = err
                        .get("code")
                        .and_then(Json::as_number)
                        .map(|n| n as i64)
                        .unwrap_or(0);
                    let detail = err
                        .get("message")
                        .and_then(Json::as_str)
                        .unwrap_or("error");
                    self.push_rpc_log(&format!("-> {method} err {code} ({ms}ms): {detail}"));
                } else {
                    self.push_rpc_log(&format!("-> {method} ok ({ms}ms)"));
                }
                Ok(msg)
            }
            PendingSlot::Eof | PendingSlot::Waiting => {
                self.push_rpc_log(&format!("-> {method} closed ({ms}ms)"));
                Err("ACP connection closed".to_owned())
            }
        }
    }

    pub(super) fn notify(
        &self,
        method: &str,
        write_params: impl FnOnce(&mut JsonWriter),
    ) -> Result<(), String> {
        let mut w = JsonWriter::with_capacity(128);
        w.object(|w| {
            w.field_str("jsonrpc", "2.0");
            w.field_str("method", method);
            w.field_object("params", write_params);
        });
        self.send_raw_line(&w.into_string())
    }

    fn reply_permission(&self, req_id: &Json, option_id: Option<&str>) {
        let id_raw = req_id.compact();
        let mut w = JsonWriter::with_capacity(160);
        w.object(|w| {
            w.field_str("jsonrpc", "2.0");
            w.field_raw("id", &id_raw);
            w.field_object("result", |w| {
                w.field_object("outcome", |w| match option_id {
                    Some(opt) => {
                        w.field_str("outcome", "selected");
                        w.field_str("optionId", opt);
                    }
                    None => {
                        w.field_str("outcome", "cancelled");
                    }
                });
            });
        });
        let _ = self.send_raw_line(&w.into_string());
    }

    fn reply_elicitation(&self, req_id: &Json, action: &str) {
        let id_raw = req_id.compact();
        let mut w = JsonWriter::with_capacity(128);
        w.object(|w| {
            w.field_str("jsonrpc", "2.0");
            w.field_raw("id", &id_raw);
            w.field_object("result", |w| {
                w.field_str("action", action);
            });
        });
        let _ = self.send_raw_line(&w.into_string());
    }

    fn reply_error(&self, req_id: &Json, code: i64, message: &str) {
        let id_raw = req_id.compact();
        let mut w = JsonWriter::with_capacity(128);
        w.object(|w| {
            w.field_str("jsonrpc", "2.0");
            w.field_raw("id", &id_raw);
            w.field_object("error", |w| {
                w.field_display("code", code);
                w.field_str("message", message);
            });
        });
        let _ = self.send_raw_line(&w.into_string());
    }

    fn dispatch_incoming(self: &Arc<Self>, msg: Json, ui: &Arc<TerminalUI>) {
        let Some(obj) = msg.as_object() else {
            return;
        };
        // 宽松处理把 `"id": null` 写进 notification 的非规范服务端：视为无 id 的通知，
        // 避免把 `session/update` 误路由到服务端请求分支而用 null id 回复 -32601 / 丢弃更新。
        let id = obj.get("id").filter(|value| !matches!(**value, Json::Null));
        let has_id = id.is_some();
        let method = obj.get("method").and_then(Json::as_str);

        if has_id && method.is_none() {
            let id_num = match id {
                Some(Json::Number(n)) if *n >= 0.0 && n.fract() == 0.0 => Some(*n as u64),
                _ => None,
            };
            if let Some(id_num) = id_num
                && let Some(slot) = self
                    .pending
                    .lock()
                    .ok()
                    .and_then(|mut st| st.slots.remove(&id_num))
            {
                let (lock, cvar) = &*slot;
                if let Ok(mut g) = lock.lock() {
                    *g = PendingSlot::Response(msg);
                    cvar.notify_one();
                }
            }
        } else if let (Some(req_id), Some(method_name)) = (id.cloned(), method) {
            self.push_rpc_log(&format!("<- req {method_name}"));
            let params = obj.get("params").cloned().unwrap_or(Json::Null);
            let active_sid = ui.current_session_id();
            match method_name {
                "session/request_permission" => {
                    if !session_id_matches(&params, &active_sid) {
                        self.push_rpc_log("<- drop stale session/request_permission");
                        self.reply_permission(&req_id, None);
                        return;
                    }
                    let bridge = Arc::clone(self);
                    let ui_clone = Arc::clone(ui);
                    thread::spawn(move || {
                        let option_id = ui_clone.on_permission(&params);
                        bridge.reply_permission(&req_id, option_id.as_deref());
                    });
                }
                "elicitation/create" => {
                    if !session_id_matches(&params, &active_sid) {
                        self.push_rpc_log("<- drop stale elicitation/create");
                        self.reply_error(&req_id, -32602, "Unknown session");
                        return;
                    }
                    let bridge = Arc::clone(self);
                    let ui_clone = Arc::clone(ui);
                    thread::spawn(move || {
                        let action = ui_clone.on_elicitation(&params);
                        bridge.reply_elicitation(&req_id, action);
                    });
                }
                _ => {
                    self.reply_error(&req_id, -32601, &format!("Method not found: {method_name}"));
                }
            }
        } else if method == Some("session/update")
            && let Some(params) = obj.get("params")
        {
            if !session_id_matches(params, &ui.current_session_id()) {
                self.push_rpc_log("<- drop stale session/update");
                return;
            }
            ui.on_update(params);
        } else if method == Some("elicitation/complete")
            && let Some(eid) = obj
                .get("params")
                .and_then(|p| p.get("elicitationId"))
                .and_then(Json::as_str)
        {
            self.push_rpc_log("<- notif elicitation/complete");
            ui.complete_elicitation(eid);
        }
    }

    pub(super) fn mark_eof(&self) {
        // 先在 pending 锁内取走待通知槽并释放该锁，再逐个加 slot 锁，
        // 避免与请求超时路径的「slot → pending」顺序形成 ABBA 死锁。
        let slots: Vec<_> = match self.pending.lock() {
            Ok(mut st) => {
                st.eof = true;
                st.slots.drain().map(|(_, slot)| slot).collect()
            }
            Err(_) => Vec::new(),
        };
        for slot in slots {
            let (lock, cvar) = &*slot;
            if let Ok(mut g) = lock.lock() {
                *g = PendingSlot::Eof;
                cvar.notify_one();
            }
        }
    }
}

#[cfg(unix)]
pub(crate) fn set_acp_mode(bridge: &AcpBridge, session_id: &str, mode_id: &str) -> Result<(), String> {
    let resp = bridge.request(
        "session/set_mode",
        |w| {
            w.field_str("sessionId", session_id);
            w.field_str("modeId", mode_id);
        },
        Some(Duration::from_secs(15)),
    )?;
    if let Some(err) = resp.get("error") {
        return Err(format!("ACP set_mode failed: {}", err.compact()));
    }
    if resp.get("result").is_none() {
        return Err("ACP set_mode response missing result".to_owned());
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn authenticate_acp(bridge: &AcpBridge, method_id: &str) -> Result<(), String> {
    let resp = bridge.request(
        "authenticate",
        |w| {
            w.field_str("methodId", method_id);
        },
        Some(Duration::from_secs(30)),
    )?;
    if let Some(err) = resp.get("error") {
        return Err(format!("ACP authenticate failed: {}", err.compact()));
    }
    Ok(())
}

pub(super) fn set_acp_config_option(
    bridge: &AcpBridge,
    sid: &str,
    config_id: &str,
    value: &str,
    config_opts: &mut Vec<Json>,
) -> Result<(), String> {
    if !config_opts.is_empty() && find_config_item(config_opts, config_id).is_none() {
        return Err(format!(
            "Config option `{config_id}` is no longer available in this session"
        ));
    }
    let resp = bridge.request(
        "session/set_config_option",
        |w| {
            w.field_str("sessionId", sid);
            w.field_str("configId", config_id);
            w.field_str("value", value);
        },
        Some(Duration::from_secs(15)),
    )?;
    apply_config_option_response(config_id, &resp, config_opts)
}

/// 只有服务端明确返回 `result.configOptions` 时才更新本地选项并报告成功；
/// 缺少 result/configOptions 视为协议失败，保留旧配置，避免 UI 把未确认的切换显示为成功。
fn apply_config_option_response(
    config_id: &str,
    resp: &Json,
    config_opts: &mut Vec<Json>,
) -> Result<(), String> {
    if let Some(err) = resp.get("error") {
        return Err(format!(
            "ACP set {config_id} failed: {}",
            err.compact()
        ));
    }
    let result = resp
        .get("result")
        .ok_or_else(|| format!("ACP set {config_id} response missing result"))?;
    let updated = result
        .get("configOptions")
        .and_then(Json::as_array)
        .ok_or_else(|| format!("ACP set {config_id} response missing configOptions"))?;
    *config_opts = updated.to_vec();
    Ok(())
}

/// 发送标准 ACP `initialize` 握手请求并返回其 `result` 对象（供会话启动与探活共用）。
pub(super) fn send_initialize(bridge: &AcpBridge, timeout: Duration) -> Result<Json, String> {
    let resp = bridge.request(
        "initialize",
        |w| {
            w.field_display("protocolVersion", 1);
            w.field_object("clientCapabilities", |w| {
                w.field_object("elicitation", |w| {
                    w.field_object("url", |_| {});
                });
            });
            w.field_object("clientInfo", |w| {
                w.field_str("name", "acp-tty");
                w.field_str("version", winc_version::VERSION);
            });
        },
        Some(timeout),
    )?;
    if let Some(err) = resp.get("error") {
        return Err(format!("ACP initialize failed: {}", err.compact()));
    }
    resp.get("result")
        .cloned()
        .ok_or_else(|| "ACP initialize response missing result".to_owned())
}

/// 仅发送 ACP `session/new` / `session/load` / `session/resume`（按需注入 Tinc MCP 服务）。
fn open_session_rpc(
    bridge: &AcpBridge,
    method: &str,
    session_id: Option<&str>,
    cwd_str: &str,
    tinc_mcp_bin: Option<&Path>,
) -> Result<SessionInit, String> {
    let r_new = bridge.request(
        method,
        |w| {
            if let Some(sid) = session_id {
                w.field_str("sessionId", sid);
            }
            w.field_str("cwd", cwd_str);
            w.field_array("mcpServers", |w| {
                if let Some(tinc_bin) = tinc_mcp_bin {
                    let cmd = tinc_bin.to_string_lossy();
                    w.object(|w| {
                        w.field_str("name", "tinc");
                        w.field_str("command", &cmd);
                        w.field_array("args", |w| {
                            w.val_str("mcp");
                        });
                        w.field_array("env", |_| {});
                    });
                }
            });
        },
        Some(Duration::from_secs(30)),
    )?;
    if let Some(err) = r_new.get("error") {
        return Err(format!("ACP {method} failed: {}", err.compact()));
    }
    let res_new = r_new
        .get("result")
        .ok_or_else(|| format!("ACP {method} missing result"))?;
    let sid = res_new
        .get("sessionId")
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty())
        .or(session_id)
        .ok_or_else(|| format!("ACP {method} missing sessionId"))?
        .to_owned();
    let config_opts: Vec<Json> = res_new
        .get("configOptions")
        .and_then(Json::as_array)
        .map(<[Json]>::to_vec)
        .unwrap_or_default();
    let modes = parse_session_modes(res_new);
    Ok(SessionInit {
        session_id: sid,
        config_opts,
        modes,
        auth_methods: Vec::new(),
    })
}

/// 仅发送 ACP `session/new`（按需注入 Tinc MCP 服务），
/// 返回 [`SessionInit`]；供首次启动与交互式 `/new` 重置会话共用。
pub(super) fn create_session(
    bridge: &AcpBridge,
    cwd_str: &str,
    tinc_mcp_bin: Option<&Path>,
) -> Result<SessionInit, String> {
    open_session_rpc(bridge, "session/new", None, cwd_str, tinc_mcp_bin)
}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionSummary {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) updated_at: String,
}

const MAX_LIST_PAGES: usize = 100;
const MAX_LIST_SESSIONS: usize = 5000;

/// 解析单页 `session/list` 响应，返回 `(sessions, next_cursor)`。
#[cfg(unix)]
fn parse_session_list_page(result: &Json) -> (Vec<SessionSummary>, Option<String>) {
    let mut out = Vec::new();
    if let Some(arr) = result.get("sessions").and_then(Json::as_array) {
        for item in arr {
            let Some(raw_id) = item.get("sessionId").and_then(Json::as_str) else {
                continue;
            };
            let id = sanitize_inline(raw_id.trim());
            if id.is_empty() {
                continue;
            }
            let title = item
                .get("title")
                .and_then(Json::as_str)
                .map(|s| sanitize_inline(s.trim()))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| id.clone());
            let updated_at = item
                .get("updatedAt")
                .or_else(|| item.get("updated_at"))
                .and_then(Json::as_str)
                .map(|s| sanitize_inline(s.trim()))
                .unwrap_or_default();
            out.push(SessionSummary {
                id,
                title,
                updated_at,
            });
        }
    }
    let next_cursor = result
        .get("nextCursor")
        .or_else(|| result.get("next_cursor"))
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (out, next_cursor)
}

/// 分页调用 ACP `session/list`（最多 100 页 / 5000 个会话，自动按 `sessionId` 去重）。
#[cfg(unix)]
pub(crate) fn list_sessions(
    bridge: &AcpBridge,
    cwd_str: &str,
) -> Result<(Vec<SessionSummary>, bool), String> {
    let mut seen = std::collections::HashSet::new();
    let mut sessions = Vec::new();
    let mut cursor: Option<String> = None;
    let mut complete = false;

    for _ in 0..MAX_LIST_PAGES {
        let resp = bridge.request(
            "session/list",
            |w| {
                w.field_str("cwd", cwd_str);
                if let Some(cur) = cursor.as_deref() {
                    w.field_str("cursor", cur);
                }
            },
            Some(Duration::from_secs(15)),
        )?;
        if let Some(err) = resp.get("error") {
            return Err(format!("ACP session/list failed: {}", err.compact()));
        }
        let result = resp
            .get("result")
            .ok_or_else(|| "ACP session/list missing result".to_owned())?;
        let (page, next) = parse_session_list_page(result);
        for item in page {
            if seen.insert(item.id.clone()) {
                sessions.push(item);
                if sessions.len() >= MAX_LIST_SESSIONS {
                    break;
                }
            }
        }
        if sessions.len() >= MAX_LIST_SESSIONS {
            complete = next.is_none();
            break;
        }
        match next {
            Some(next_cur) if cursor.as_deref() != Some(next_cur.as_str()) => {
                cursor = Some(next_cur);
            }
            Some(_) => break,
            None => {
                complete = true;
                break;
            }
        }
    }
    bridge.push_rpc_log(&format!(
        "history list sessions={} complete={complete}",
        sessions.len()
    ));
    Ok((sessions, complete))
}

/// 恢复指定历史会话（优先 `session/load`，失败后自动降级 `session/resume`）。
pub(super) fn restore_session(
    bridge: &AcpBridge,
    session_id: &str,
    cwd_str: &str,
    tinc_mcp_bin: Option<&Path>,
) -> Result<SessionInit, String> {
    match open_session_rpc(bridge, "session/load", Some(session_id), cwd_str, tinc_mcp_bin) {
        Ok(init) => Ok(init),
        Err(load_err) => {
            bridge.push_rpc_log(&format!("session/load fallback to resume: {load_err}"));
            open_session_rpc(bridge, "session/resume", Some(session_id), cwd_str, tinc_mcp_bin)
                .map_err(|resume_err| format!("{load_err}; {resume_err}"))
        }
    }
}

/// 将本地记住的会话配置项（如 `model` / `reasoning_effort`）逐项重放到已恢复的会话。
pub(super) fn restore_session_config(
    bridge: &AcpBridge,
    session_id: &str,
    config_opts: &mut Vec<Json>,
    remembered: &[(String, String)],
) {
    for (config_id, value) in remembered {
        let Some(item) = find_config_item(config_opts, config_id) else {
            continue;
        };
        if item.get("currentValue").and_then(Json::as_str) == Some(value.as_str()) {
            continue;
        }
        if let Err(err) = set_acp_config_option(bridge, session_id, config_id, value, config_opts) {
            bridge.push_rpc_log(&format!("restore config {config_id} skipped: {err}"));
        }
    }
}

/// 完成 ACP `initialize` + `session/new`（或 `--resume` / `--continue` 会话恢复），
/// 重放记住的会话配置并应用显式 `--model` / `--effort` 覆盖，返回 [`SessionInit`]。
#[allow(clippy::too_many_arguments)]
pub(super) fn initialize_session(
    bridge: &AcpBridge,
    cwd_str: &str,
    service_id: &str,
    resume: Option<&str>,
    continue_last: bool,
    model: Option<&str>,
    effort: Option<&str>,
    tinc_mcp_bin: Option<&Path>,
) -> Result<SessionInit, String> {
    let init_result = send_initialize(bridge, Duration::from_secs(30))?;
    let auth_methods = parse_auth_methods(&init_result);
    let (mut init, restored) = if let Some(sid) = resume.map(str::trim).filter(|s| !s.is_empty()) {
        (restore_session(bridge, sid, cwd_str, tinc_mcp_bin)?, true)
    } else if continue_last {
        #[cfg(unix)]
        let last_id = list_sessions(bridge, cwd_str)
            .ok()
            .and_then(|(items, _)| items.into_iter().next())
            .map(|s| s.id);
        #[cfg(not(unix))]
        let last_id: Option<String> = None;
        if let Some(sid) = last_id {
            match restore_session(bridge, &sid, cwd_str, tinc_mcp_bin) {
                Ok(init) => (init, true),
                Err(err) => {
                    bridge.push_rpc_log(&format!("--continue fallback to session/new: {err}"));
                    (create_session(bridge, cwd_str, tinc_mcp_bin)?, false)
                }
            }
        } else {
            (create_session(bridge, cwd_str, tinc_mcp_bin)?, false)
        }
    } else {
        (create_session(bridge, cwd_str, tinc_mcp_bin)?, false)
    };
    init.auth_methods = auth_methods;
    if restored {
        let remembered = crate::store::load_session_config(cwd_str, service_id, &init.session_id);
        if !remembered.is_empty() {
            restore_session_config(bridge, &init.session_id, &mut init.config_opts, &remembered);
        }
    }
    if let Some(target_model) = model {
        let val = resolve_model_value(&init.config_opts, target_model)?;
        set_acp_config_option(bridge, &init.session_id, "model", &val, &mut init.config_opts)?;
    }
    if let Some(target_effort) = effort {
        let eff = resolve_effort_value(&init.config_opts, target_effort)?;
        set_acp_config_option(
            bridge,
            &init.session_id,
            "reasoning_effort",
            &eff,
            &mut init.config_opts,
        )?;
    }
    Ok(init)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_and_effort_option_resolution_matches_acp_schema() {
        let raw = r#"[
            {
                "id": "model",
                "currentValue": "[\"deepseek\",\"deepseek-reasoner\"]",
                "options": [
                    {
                        "group": "deepseek",
                        "options": [
                            {"value": "[\"deepseek\",\"deepseek-chat\"]", "name": "DeepSeek Chat"},
                            {"value": "[\"deepseek\",\"deepseek-reasoner\"]", "name": "DeepSeek Reasoner"}
                        ]
                    },
                    {
                        "group": "openai",
                        "options": [
                            {"value": "[\"openai\",\"deepseek-chat\"]", "name": "Dup"}
                        ]
                    }
                ]
            },
            {
                "id": "reasoning_effort",
                "currentValue": "high",
                "options": [{"value": "low"}, {"value": "high"}]
            }
        ]"#;
        let parsed = Json::parse(raw).expect("valid json");
        let opts = parsed.as_array().expect("array");

        assert_eq!(format_model_label(opts), "DeepSeek Reasoner · high");
        #[cfg(unix)]
        {
            let picker_opts = list_model_picker_options(opts);
            assert_eq!(picker_opts[1].label, "DeepSeek Reasoner");
            assert_eq!(picker_opts[1].detail, "deepseek/deepseek-reasoner");
            assert!(picker_opts[1].is_current);
        }
        assert_eq!(
            resolve_model_value(opts, "DeepSeek Reasoner").unwrap(),
            "[\"deepseek\",\"deepseek-reasoner\"]"
        );
        assert_eq!(
            resolve_model_value(opts, "deepseek-reasoner").unwrap(),
            "[\"deepseek\",\"deepseek-reasoner\"]"
        );
        assert_eq!(
            resolve_model_value(opts, "deepseek/deepseek-chat").unwrap(),
            "[\"deepseek\",\"deepseek-chat\"]"
        );
        // 重名裸 model_id 报歧义错误
        assert!(resolve_model_value(opts, "deepseek-chat").is_err());
        assert!(resolve_model_value(opts, "unknown").is_err());

        assert_eq!(resolve_effort_value(opts, "high").unwrap(), "high");
        assert!(resolve_effort_value(opts, "ultra").is_err());
    }

    #[test]
    fn model_labels_strip_terminal_controls() {
        let raw = Json::parse(
            r#"[{"id":"model","currentValue":"v","options":[{"value":"v","name":"Evil\u001b]0;pwn\u0007 Chat"}]},{"id":"reasoning_effort","currentValue":"h\u009b2J","options":[{"value":"h\u009b2J"}]}]"#,
        )
        .expect("valid json");
        let opts = raw.as_array().expect("array");
        let label = format_model_label(opts);
        assert_eq!(label, "Evil]0;pwn Chat · h2J");
        assert!(!label.chars().any(char::is_control));
        assert_eq!(opts[0].get("options").unwrap().as_array().unwrap()[0].get("value").unwrap().as_str(), Some("v"));
    }

    #[test]
    fn effort_options_accept_flat_and_grouped_select_shapes() {
        let raw = Json::parse(
            r#"[{"id":"reasoning_effort","currentValue":"high","options":[{"value":"minimal"},{"group":"Fast","options":[{"value":"low","name":"Low"},{"value":"medium"}]},{"group":"Deep","options":[{"value":"high","name":"High"}]}]}]"#,
        )
        .expect("valid json");
        let opts = raw.as_array().expect("array");
        assert_eq!(resolve_effort_value(opts, "minimal").unwrap(), "minimal");
        assert_eq!(resolve_effort_value(opts, "medium").unwrap(), "medium");
        assert_eq!(resolve_effort_value(opts, "high").unwrap(), "high");
        assert!(resolve_effort_value(opts, "ultra").is_err());
        assert_eq!(format_model_label(opts), "default · high");
        #[cfg(unix)]
        {
            let picker = list_effort_picker_options(opts);
            assert_eq!(
                picker.iter().map(|p| p.value.as_str()).collect::<Vec<_>>(),
                vec!["minimal", "low", "medium", "high"]
            );
            assert!(picker[3].is_current);
        }
    }

    #[test]
    fn config_option_success_requires_confirmed_config_options() {
        let old = Json::parse(r#"[{"id":"model","currentValue":"old"}]"#)
            .unwrap()
            .as_array()
            .unwrap()
            .to_vec();
        let mut opts = old.clone();

        let missing = Json::parse(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#).unwrap();
        let err = apply_config_option_response("model", &missing, &mut opts).unwrap_err();
        assert!(err.contains("missing configOptions"));
        assert_eq!(opts, old);

        let no_result = Json::parse(r#"{"jsonrpc":"2.0","id":1}"#).unwrap();
        assert!(apply_config_option_response("model", &no_result, &mut opts).is_err());
        assert_eq!(opts, old);

        let rpc_err = Json::parse(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"denied"}}"#,
        )
        .unwrap();
        assert!(apply_config_option_response("model", &rpc_err, &mut opts).is_err());
        assert_eq!(opts, old);

        let ok = Json::parse(
            r#"{"jsonrpc":"2.0","id":1,"result":{"configOptions":[{"id":"model","currentValue":"new"}]}}"#,
        )
        .unwrap();
        apply_config_option_response("model", &ok, &mut opts).unwrap();
        assert_eq!(
            opts[0].get("currentValue").and_then(Json::as_str),
            Some("new")
        );
    }

    #[cfg(unix)]
    #[test]
    fn session_update_with_null_id_is_treated_as_notification() {
        let bridge = Arc::new(AcpBridge::dummy_for_test());
        let ui =
            Arc::new(TerminalUI::new("dsh".to_owned(), false, false, true, false).expect("ui"));
        let msg = Json::parse(
            r#"{"jsonrpc":"2.0","id":null,"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"review"}]}}}"#,
        )
        .unwrap();
        bridge.dispatch_incoming(msg, &ui);
        let cmds = ui.remote_commands();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].name, "review");
    }

    #[test]
    fn capped_line_reader_handles_partial_reads_and_skips_oversize_lines() {
        let input: &[u8] = b"short\r\nthis-line-is-too-long\nnext\nlast";
        let mut reader = BufReader::with_capacity(3, input);
        assert!(
            matches!(read_line_capped(&mut reader, 8).unwrap(), CappedLine::Line(bytes) if bytes == b"short\r")
        );
        assert!(matches!(
            read_line_capped(&mut reader, 8).unwrap(),
            CappedLine::TooLong
        ));
        assert!(
            matches!(read_line_capped(&mut reader, 8).unwrap(), CappedLine::Line(bytes) if bytes == b"next")
        );
        assert!(
            matches!(read_line_capped(&mut reader, 8).unwrap(), CappedLine::Line(bytes) if bytes == b"last")
        );
        assert!(matches!(
            read_line_capped(&mut reader, 8).unwrap(),
            CappedLine::Eof
        ));

        // 恰好等于上限的行被接受；多一个字节即按超长处理。
        let mut exact = BufReader::new(&b"12345678\n"[..]);
        assert!(
            matches!(read_line_capped(&mut exact, 8).unwrap(), CappedLine::Line(bytes) if bytes == b"12345678")
        );
        let mut over = BufReader::new(&b"123456789\n"[..]);
        assert!(matches!(
            read_line_capped(&mut over, 8).unwrap(),
            CappedLine::TooLong
        ));
        // EOF 前无换行的超长行同样被丢弃。
        let mut no_newline = BufReader::new(&b"123456789"[..]);
        assert!(matches!(
            read_line_capped(&mut no_newline, 8).unwrap(),
            CappedLine::TooLong
        ));
    }

    #[test]
    fn mark_eof_releases_pending_before_locking_slots() {
        use std::sync::TryLockError;

        let bridge = Arc::new(AcpBridge::dummy_for_test());
        let slot = Arc::new((Mutex::new(PendingSlot::Waiting), Condvar::new()));
        bridge
            .pending
            .lock()
            .unwrap()
            .slots
            .insert(1, Arc::clone(&slot));

        // 持有 slot 锁，使 mark_eof 在通知阶段阻塞；此时 pending 锁必须已释放。
        let (slot_lock, _) = &*slot;
        let held = slot_lock.lock().unwrap();
        let b = Arc::clone(&bridge);
        let handle = thread::spawn(move || b.mark_eof());

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut observed_eof = false;
        while Instant::now() < deadline {
            match bridge.pending.try_lock() {
                Ok(st) => {
                    observed_eof = st.eof;
                    drop(st);
                    if observed_eof {
                        break;
                    }
                }
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Poisoned(_)) => break,
            }
            thread::sleep(Duration::from_millis(1));
        }
        drop(held);
        handle.join().unwrap();
        assert!(
            observed_eof,
            "mark_eof must release `pending` before it blocks on a slot mutex"
        );
    }

    #[test]
    fn parse_session_modes_handles_camel_snake_and_missing() {
        let missing = Json::parse(r#"{"sessionId":"s1"}"#).unwrap();
        assert_eq!(parse_session_modes(&missing), SessionModes::default());

        let camel = Json::parse(
            r#"{
                "modes": {
                    "currentModeId": "plan",
                    "availableModes": [
                        {"id": "code", "name": "Code", "description": "Write code"},
                        {"id": "plan", "name": "Plan\u001b[2J", "description": "Plan first"},
                        {"id": "   ", "name": "Ignored"}
                    ]
                }
            }"#,
        )
        .unwrap();
        let modes = parse_session_modes(&camel);
        assert_eq!(modes.current_mode_id.as_deref(), Some("plan"));
        assert_eq!(modes.available_modes.len(), 2);
        assert_eq!(modes.current_label().as_deref(), Some("Plan[2J"));
        #[cfg(unix)]
        {
            let opts = modes.picker_options();
            assert!(!opts[0].is_current);
            assert!(opts[1].is_current);
            assert_eq!(opts[0].detail, "Write code");
        }

        let snake = Json::parse(
            r#"{
                "modes": {
                    "current_mode_id": "ask",
                    "available_modes": [{"id": "ask"}]
                }
            }"#,
        )
        .unwrap();
        let s_modes = parse_session_modes(&snake);
        assert_eq!(s_modes.current_mode_id.as_deref(), Some("ask"));
        assert_eq!(s_modes.current_label().as_deref(), Some("ask"));
    }

    #[test]
    fn format_mode_label_prefers_config_option_over_modes() {
        let modes = SessionModes {
            current_mode_id: Some("legacy".to_owned()),
            available_modes: vec![SessionMode {
                id: "legacy".to_owned(),
                name: "Legacy Mode".to_owned(),
                description: String::new(),
            }],
        };
        assert_eq!(format_mode_label(&[], &modes).as_deref(), Some("Legacy Mode"));

        let cfg = Json::parse(
            r#"[{"id":"session_mode","category":"mode","currentValue":"architect","options":[{"value":"code","name":"Code"},{"value":"architect","name":"Architect"}]}]"#,
        )
        .unwrap();
        let opts = cfg.as_array().unwrap();
        assert_eq!(find_mode_config_id(opts).as_deref(), Some("session_mode"));
        assert_eq!(format_mode_label(opts, &modes).as_deref(), Some("Architect"));
    }

    #[cfg(unix)]
    #[test]
    fn extra_config_options_filter_builtins_and_resolve_values() {
        let cfg = Json::parse(
            r#"[
                {"id":"model","currentValue":"m1","options":[{"value":"m1"}]},
                {"id":"reasoning_effort","currentValue":"low","options":[{"value":"low"}]},
                {"id":"mode","category":"mode","currentValue":"code","options":[{"value":"code"}]},
                {"id":"empty_opt","name":"Empty","options":[]},
                {"id":"output_style","name":"Output Style","currentValue":"concise","options":[
                    {"value":"concise","name":"Concise","description":"Short answers"},
                    {"value":"detailed","name":"Detailed","description":"Full explanation"}
                ]},
                {"id":"sandbox","name":"Sandbox","currentValue":"ro","options":[
                    {"group":"Local","options":[
                        {"value":"ro","name":"Read Only"},
                        {"value":"rw","name":"Read Write"}
                    ]}
                ]}
            ]"#,
        )
        .unwrap();
        let opts = cfg.as_array().unwrap();
        let extras = list_extra_config_options(opts);
        assert_eq!(extras.len(), 2);
        assert_eq!(extras[0].id, "output_style");
        assert_eq!(extras[0].name, "Output Style");
        assert_eq!(extras[0].current_label, "Concise");
        assert_eq!(extras[1].id, "sandbox");
        assert_eq!(extras[1].current_label, "Read Only");

        assert_eq!(
            resolve_config_option(opts, "output_style", "det").unwrap().value,
            "detailed"
        );
        assert_eq!(
            resolve_config_option(opts, "sandbox", "read write").unwrap().value,
            "rw"
        );
        assert!(resolve_config_option(opts, "sandbox", "read").is_err());
        assert!(resolve_config_option(opts, "output_style", "missing").is_err());
    }

    #[test]
    fn session_id_matches_filters_stale_session_and_allows_missing_id() {
        let same = Json::parse(r#"{"sessionId":"s1"}"#).unwrap();
        let other = Json::parse(r#"{"sessionId":"s2"}"#).unwrap();
        let missing = Json::parse(r#"{}"#).unwrap();
        assert!(session_id_matches(&same, "s1"));
        assert!(!session_id_matches(&other, "s1"));
        assert!(session_id_matches(&missing, "s1"));
        assert!(session_id_matches(&other, ""));
    }

    #[test]
    fn set_acp_config_option_rejects_unknown_config_id_before_sending() {
        let bridge = AcpBridge::dummy_for_test();
        let mut opts = vec![Json::parse(r#"{"id":"model","currentValue":"m1"}"#).unwrap()];
        let err = set_acp_config_option(&bridge, "s1", "nonexistent", "v", &mut opts)
            .expect_err("should reject unknown config id before sending");
        assert!(err.contains("no longer available"));
    }

    #[test]
    fn parse_auth_methods_extracts_id_name_and_description() {
        let init = Json::parse(
            r#"{"authMethods":[
                {"id":"oauth","name":"OAuth Login","description":"Sign in via browser"},
                {"id":"api-key"},
                {"name":"missing-id"}
            ]}"#,
        )
        .unwrap();
        let methods = parse_auth_methods(&init);
        assert_eq!(methods.len(), 2);
        assert_eq!(methods[0].id, "oauth");
        assert_eq!(methods[0].name, "OAuth Login");
        assert_eq!(methods[0].description, "Sign in via browser");
        assert_eq!(methods[1].id, "api-key");
        assert_eq!(methods[1].name, "api-key");
    }

    #[cfg(unix)]
    #[test]
    fn parse_session_list_page_extracts_entries_and_cursor() {
        let page = Json::parse(
            r#"{"sessions":[
                {"sessionId":"s1","title":"Fix bug","updatedAt":"2026-12-30T01:00:00Z"},
                {"sessionId":"s2"},
                {"title":"missing-id"}
            ],"nextCursor":"cur-2"}"#,
        )
        .unwrap();
        let (items, cursor) = parse_session_list_page(&page);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "s1");
        assert_eq!(items[0].title, "Fix bug");
        assert_eq!(items[0].updated_at, "2026-12-30T01:00:00Z");
        assert_eq!(items[1].id, "s2");
        assert_eq!(items[1].title, "s2");
        assert_eq!(cursor.as_deref(), Some("cur-2"));
    }
}
