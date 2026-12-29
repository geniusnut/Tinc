//! 配置文件：各平台的路径、JSON 解析、范围校验和写回（Tinc 精简内化版）。

mod config;
mod lsp_command;
pub use lsp_command::LspCommand;
pub mod files;
mod font;
pub(crate) use winc_json as json;
mod locate;
mod problem;
pub use problem::{ConfigProblem, LspOptionsError};
#[allow(dead_code)]
mod run;
pub use run::{RunConfig, split_tool_command};
mod state;
#[allow(dead_code)]
mod tree;
mod version;

pub use config::{
    AiProtocol, AutoPair, AutoPairs, AutoSave, BackgroundFit, Backup, BracketGuides,
    CommandConflict, Config, CursorStyle, ENVIRONMENT_SELECT, FolderDrop, ForwardPort,
    Imported, LogPlacement, LspServer, NO_TOOL, OptionAsMeta, OutlinePosition, PathSeparator,
    PullMode, RemoteHost, RenderWhitespace, Saved, SearchStyle, SmoothCaret, SplitPosition,
    StartupView, TerminalRightClick, TextWidth, ThemeChoice, TreeSortOrder, VimClipboard,
    VimMapMode, VimMapping, WorktreeOpen, add_settings_sections, config_path, export_config,
    import_config, move_server_options, project_config_path, server_settings_span, themes_dir,
};
pub use font::{FontRequest, font_list, parse_font_features, resolve_font, resolve_font_list};
pub use winc_json::Json;
pub use state::{BADGE_COLORS, SettingsView, WindowFrame, terminal_outputs_dir};
pub use version::compare_versions;
