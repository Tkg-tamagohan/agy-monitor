use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use agy_core::monitor::{MAX_POLL_INTERVAL_SECS, MIN_POLL_INTERVAL_SECS};
use serde::{Deserialize, Serialize};

use crate::theme::ThemeMode;

pub const CURRENT_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_NORMAL_SIZE: [f32; 2] = [1240.0, 820.0];
pub const MIN_NORMAL_SIZE: [f32; 2] = [760.0, 520.0];
pub const MAX_NORMAL_SIZE: [f32; 2] = [7680.0, 4320.0];
pub const DEFAULT_SIDEBAR_WIDTH: f32 = 290.0;
pub const MIN_SIDEBAR_WIDTH: f32 = 220.0;
pub const MAX_SIDEBAR_WIDTH: f32 = 460.0;
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 2;
pub const DEFAULT_WARN_PERCENT: f64 = 70.0;
pub const DEFAULT_DANGER_PERCENT: f64 = 85.0;
pub const MIN_WARN_PERCENT: f64 = 5.0;
pub const MAX_WARN_PERCENT: f64 = 99.0;
pub const MIN_DANGER_PERCENT: f64 = 6.0;
pub const MAX_DANGER_PERCENT: f64 = 100.0;
pub const MAX_PINNED_SESSIONS: usize = 50;

const MIN_WINDOW_POS_X: f32 = -4096.0;
const MAX_WINDOW_POS_X: f32 = 8192.0;
const MIN_WINDOW_POS_Y: f32 = -2160.0;
const MAX_WINDOW_POS_Y: f32 = 4320.0;

const RENAME_RETRY_DELAYS_MS: [u64; 5] = [10, 20, 40, 80, 160];

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AlertConfig {
    pub warn_percent: f64,
    pub danger_percent: f64,
    pub token_limit_threshold: Option<u64>,
    pub compaction_alert: bool,
    pub taskbar_flash: bool,
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self {
            warn_percent: DEFAULT_WARN_PERCENT,
            danger_percent: DEFAULT_DANGER_PERCENT,
            token_limit_threshold: None,
            compaction_alert: true,
            taskbar_flash: true,
        }
    }
}

impl AlertConfig {
    pub fn sanitize(&mut self) {
        if !self.warn_percent.is_finite() {
            self.warn_percent = DEFAULT_WARN_PERCENT;
        }
        if !self.danger_percent.is_finite() {
            self.danger_percent = DEFAULT_DANGER_PERCENT;
        }
        self.warn_percent = self.warn_percent.clamp(MIN_WARN_PERCENT, MAX_WARN_PERCENT);
        let min_danger = (self.warn_percent + 1.0).clamp(MIN_DANGER_PERCENT, MAX_DANGER_PERCENT);
        self.danger_percent = self.danger_percent.clamp(min_danger, MAX_DANGER_PERCENT);
        if self.token_limit_threshold == Some(0) {
            self.token_limit_threshold = None;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub schema_version: u32,
    pub theme_mode: ThemeMode,
    pub always_on_top: bool,
    pub compact_mode: bool,
    pub normal_window_size: [f32; 2],
    pub normal_window_pos: Option<[f32; 2]>,
    pub sidebar_width: f32,
    pub steps_newest_first: bool,
    pub poll_interval_secs: u64,
    pub alert_config: AlertConfig,
    pub pinned_session_ids: Vec<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            theme_mode: ThemeMode::Dark,
            always_on_top: false,
            compact_mode: false,
            normal_window_size: DEFAULT_NORMAL_SIZE,
            normal_window_pos: None,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            steps_newest_first: true,
            poll_interval_secs: DEFAULT_POLL_INTERVAL_SECS,
            alert_config: AlertConfig::default(),
            pinned_session_ids: Vec::new(),
        }
    }
}

impl AppConfig {
    pub fn sanitize(&mut self) {
        self.schema_version = CURRENT_SCHEMA_VERSION;
        self.normal_window_size = sanitize_window_size(self.normal_window_size);
        self.normal_window_pos = sanitize_window_pos(self.normal_window_pos);
        self.sidebar_width = sanitize_sidebar_width(self.sidebar_width);
        self.poll_interval_secs = sanitize_poll_interval_secs(self.poll_interval_secs);
        self.alert_config.sanitize();
        self.pinned_session_ids = sanitize_pinned_session_ids(&self.pinned_session_ids);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinToggleResult {
    Pinned,
    Unpinned,
    LimitReached,
}

pub fn sanitize_pinned_session_ids(ids: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(ids.len().min(MAX_PINNED_SESSIONS));
    for raw in ids {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if out.iter().any(|existing: &String| existing == trimmed) {
            continue;
        }
        out.push(trimmed.to_string());
        if out.len() >= MAX_PINNED_SESSIONS {
            break;
        }
    }
    out
}

pub fn toggle_pinned_session(ids: &mut Vec<String>, session_id: &str) -> PinToggleResult {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return PinToggleResult::Unpinned;
    }
    if let Some(pos) = ids.iter().position(|existing| existing == trimmed) {
        ids.remove(pos);
        return PinToggleResult::Unpinned;
    }
    if ids.len() >= MAX_PINNED_SESSIONS {
        return PinToggleResult::LimitReached;
    }
    ids.push(trimmed.to_string());
    PinToggleResult::Pinned
}

#[derive(Debug, Clone, Default)]
pub struct ConfigLoadResult {
    pub config: AppConfig,
    pub autosave_suppressed: bool,
    pub status_message: Option<String>,
}

#[derive(Debug)]
pub enum ConfigSaveError {
    ForbiddenGeminiPath(PathBuf),
    MissingParent(PathBuf),
    Serialize(serde_json::Error),
    Io { path: PathBuf, source: io::Error },
}

impl fmt::Display for ConfigSaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForbiddenGeminiPath(p) => {
                write!(
                    f,
                    "~/.gemini 配下への設定保存は禁止されています: {}",
                    p.display()
                )
            }
            Self::MissingParent(p) => {
                write!(
                    f,
                    "設定ファイルの親ディレクトリを特定できません: {}",
                    p.display()
                )
            }
            Self::Serialize(err) => write!(f, "設定のシリアライズに失敗しました: {err}"),
            Self::Io { path, source } => {
                write!(f, "設定の保存に失敗しました ({}): {source}", path.display())
            }
        }
    }
}

impl std::error::Error for ConfigSaveError {}

pub fn default_config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("agy-monitor").join("config.json"))
}

pub fn sanitize_window_size(size: [f32; 2]) -> [f32; 2] {
    if !size[0].is_finite() || !size[1].is_finite() || size[0] <= 0.0 || size[1] <= 0.0 {
        return DEFAULT_NORMAL_SIZE;
    }
    [
        size[0].clamp(MIN_NORMAL_SIZE[0], MAX_NORMAL_SIZE[0]),
        size[1].clamp(MIN_NORMAL_SIZE[1], MAX_NORMAL_SIZE[1]),
    ]
}

pub fn sanitize_window_pos(pos: Option<[f32; 2]>) -> Option<[f32; 2]> {
    let [x, y] = pos?;
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    if !(MIN_WINDOW_POS_X..=MAX_WINDOW_POS_X).contains(&x)
        || !(MIN_WINDOW_POS_Y..=MAX_WINDOW_POS_Y).contains(&y)
    {
        return None;
    }
    Some([x, y])
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LogicalRect {
    pub min_x: f32,
    pub min_y: f32,
    pub max_x: f32,
    pub max_y: f32,
}

/// Returns `true` if a window at `pos` with `size` has enough of its title bar
/// overlapping at least one connected monitor work area to remain reachable.
pub fn is_window_pos_visible_on_monitors(
    pos: [f32; 2],
    size: [f32; 2],
    monitors: &[LogicalRect],
) -> bool {
    if sanitize_window_pos(Some(pos)).is_none() {
        return false;
    }
    if monitors.is_empty() {
        return true;
    }
    let width = size[0].max(100.0);
    let height = size[1].max(40.0);
    let title_bar_h = 40.0_f32.min(height);
    let win_left = pos[0];
    let win_right = pos[0] + width;
    let win_top = pos[1];
    let win_bottom = pos[1] + title_bar_h;
    let min_visible_w = 100.0_f32.min(width * 0.5).max(32.0);
    let min_visible_h = 24.0_f32.min(title_bar_h);

    monitors.iter().any(|m| {
        let overlap_w = (win_right.min(m.max_x) - win_left.max(m.min_x)).max(0.0);
        let overlap_h = (win_bottom.min(m.max_y) - win_top.max(m.min_y)).max(0.0);
        overlap_w >= min_visible_w && overlap_h >= min_visible_h
    })
}

pub fn sanitize_window_pos_for_monitors(
    pos: Option<[f32; 2]>,
    size: [f32; 2],
    monitors: &[LogicalRect],
) -> Option<[f32; 2]> {
    let pos = sanitize_window_pos(pos)?;
    if is_window_pos_visible_on_monitors(pos, size, monitors) {
        Some(pos)
    } else {
        None
    }
}

#[cfg(windows)]
pub fn connected_monitor_work_areas() -> Vec<LogicalRect> {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct MonitorInfo {
        cb_size: u32,
        rc_monitor: Rect,
        rc_work: Rect,
        dw_flags: u32,
    }

    type Hmonitor = *mut c_void;
    type Hdc = *mut c_void;
    type Lparam = isize;
    type Bool = i32;
    type DpiAwarenessContext = *mut c_void;

    const MDT_EFFECTIVE_DPI: u32 = 0;
    const DPI_AWARENESS_UNAWARE: i32 = 0;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumDisplayMonitors(
            hdc: Hdc,
            lprc_clip: *const Rect,
            lpfn_enum: unsafe extern "system" fn(Hmonitor, Hdc, *mut Rect, Lparam) -> Bool,
            dw_data: Lparam,
        ) -> Bool;
        fn GetMonitorInfoW(hmonitor: Hmonitor, lpmi: *mut MonitorInfo) -> Bool;
        fn GetThreadDpiAwarenessContext() -> DpiAwarenessContext;
        fn GetAwarenessFromDpiAwarenessContext(value: DpiAwarenessContext) -> i32;
    }

    #[link(name = "shcore")]
    unsafe extern "system" {
        fn GetDpiForMonitor(
            hmonitor: Hmonitor,
            dpi_type: u32,
            dpi_x: *mut u32,
            dpi_y: *mut u32,
        ) -> i32;
    }

    struct EnumState {
        is_dpi_unaware: bool,
        rects: Vec<LogicalRect>,
    }

    unsafe extern "system" fn enum_proc(
        hmonitor: Hmonitor,
        _hdc: Hdc,
        _rect: *mut Rect,
        lparam: Lparam,
    ) -> Bool {
        // SAFETY: `lparam` points to the stack-allocated `EnumState` inside `connected_monitor_work_areas`.
        let state = unsafe { &mut *(lparam as *mut EnumState) };
        let mut info = MonitorInfo {
            cb_size: std::mem::size_of::<MonitorInfo>() as u32,
            rc_monitor: Rect::default(),
            rc_work: Rect::default(),
            dw_flags: 0,
        };
        // SAFETY: `info.cb_size` is initialized to `size_of::<MonitorInfo>()`.
        if unsafe { GetMonitorInfoW(hmonitor, &mut info) } != 0 {
            let scale = if state.is_dpi_unaware {
                1.0_f32
            } else {
                let mut dpi_x: u32 = 96;
                let mut dpi_y: u32 = 96;
                // SAFETY: valid out-pointers for `GetDpiForMonitor`.
                let hr = unsafe {
                    GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)
                };
                if hr == 0 && dpi_x > 0 {
                    (dpi_x as f32) / 96.0
                } else {
                    1.0_f32
                }
            };
            state.rects.push(LogicalRect {
                min_x: (info.rc_work.left as f32) / scale,
                min_y: (info.rc_work.top as f32) / scale,
                max_x: (info.rc_work.right as f32) / scale,
                max_y: (info.rc_work.bottom as f32) / scale,
            });
        }
        1
    }

    // SAFETY: Querying thread DPI awareness and enumerating connected display monitors.
    let is_dpi_unaware = unsafe {
        let ctx = GetThreadDpiAwarenessContext();
        GetAwarenessFromDpiAwarenessContext(ctx) == DPI_AWARENESS_UNAWARE
    };
    let mut state = EnumState {
        is_dpi_unaware,
        rects: Vec::new(),
    };
    // SAFETY: `state` outlives the synchronous `EnumDisplayMonitors` call.
    unsafe {
        let _ = EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            enum_proc,
            (&mut state as *mut EnumState) as Lparam,
        );
    }
    state.rects
}

#[cfg(not(windows))]
pub fn connected_monitor_work_areas() -> Vec<LogicalRect> {
    Vec::new()
}

pub fn sanitize_sidebar_width(width: f32) -> f32 {
    if !width.is_finite() {
        return DEFAULT_SIDEBAR_WIDTH;
    }
    width.clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH)
}

pub fn sanitize_poll_interval_secs(secs: u64) -> u64 {
    secs.clamp(MIN_POLL_INTERVAL_SECS, MAX_POLL_INTERVAL_SECS)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_best_effort(path: &Path) -> PathBuf {
    let normalized = normalize_lexical(path);
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = normalized.as_path();
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            return normalized;
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return normalized;
        };
        cur = parent;
    }
    let Ok(mut base) = fs::canonicalize(cur) else {
        return normalized;
    };
    for name in tail.into_iter().rev() {
        base.push(name);
    }
    base
}

fn canonical_compare_key(path: &Path) -> String {
    let s = resolve_best_effort(path).to_string_lossy().into_owned();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    if cfg!(windows) {
        stripped.replace('/', "\\").to_ascii_lowercase()
    } else {
        stripped.to_string()
    }
}

fn path_starts_with_dir(target: &Path, dir: &Path) -> bool {
    let t = canonical_compare_key(target);
    let d = canonical_compare_key(dir);
    let d_trimmed = d.trim_end_matches(['\\', '/']);
    if d_trimmed.is_empty() {
        return false;
    }
    if t == d_trimmed {
        return true;
    }
    if let Some(rest) = t.strip_prefix(d_trimmed) {
        return rest.starts_with('\\') || rest.starts_with('/');
    }
    false
}

/// Returns `true` if `path` resides inside `~/.gemini/` (or the supplied `gemini_root`).
pub fn is_path_inside_gemini(path: &Path, gemini_root: Option<&Path>) -> bool {
    if let Some(root) = gemini_root
        && path_starts_with_dir(path, root)
    {
        return true;
    }
    if let Some(home) = dirs::home_dir() {
        let default_gemini = home.join(".gemini");
        if path_starts_with_dir(path, &default_gemini) {
            return true;
        }
    }
    let normalized = normalize_lexical(path);
    normalized.components().any(|c| match c {
        Component::Normal(seg) => seg
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(".gemini")),
        _ => false,
    })
}

pub fn load_config_from_path(path: &Path) -> ConfigLoadResult {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return ConfigLoadResult::default();
        }
        Err(err) => {
            return ConfigLoadResult {
                config: AppConfig::default(),
                autosave_suppressed: false,
                status_message: Some(format!("設定ファイルの読み込みに失敗しました: {err}")),
            };
        }
    };

    let value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => {
            return ConfigLoadResult {
                config: AppConfig::default(),
                autosave_suppressed: false,
                status_message: Some(
                    "設定ファイルが破損していたため既定値で起動しました".to_string(),
                ),
            };
        }
    };

    if let Some(version) = value.get("schema_version").and_then(|v| v.as_u64())
        && version > CURRENT_SCHEMA_VERSION as u64
    {
        return ConfigLoadResult {
            config: AppConfig::default(),
            autosave_suppressed: true,
            status_message: Some(format!(
                "未知の設定バージョン (v{version}) を検出したため既定値で起動し自動保存を抑止しました"
            )),
        };
    }

    match serde_json::from_value::<AppConfig>(value) {
        Ok(mut cfg) => {
            cfg.sanitize();
            ConfigLoadResult {
                config: cfg,
                autosave_suppressed: false,
                status_message: None,
            }
        }
        Err(_) => ConfigLoadResult {
            config: AppConfig::default(),
            autosave_suppressed: false,
            status_message: Some("設定ファイルの形式が不正なため既定値で起動しました".to_string()),
        },
    }
}

pub fn save_config_to_path(
    path: &Path,
    config: &AppConfig,
    gemini_root: Option<&Path>,
) -> Result<(), ConfigSaveError> {
    if is_path_inside_gemini(path, gemini_root) {
        return Err(ConfigSaveError::ForbiddenGeminiPath(path.to_path_buf()));
    }
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(ConfigSaveError::MissingParent(path.to_path_buf()));
    };
    fs::create_dir_all(parent).map_err(|source| ConfigSaveError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    let mut sanitized = config.clone();
    sanitized.sanitize();
    let payload = serde_json::to_string_pretty(&sanitized).map_err(ConfigSaveError::Serialize)?;

    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.json");
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!("{file_name}.tmp.{}.{seq}", std::process::id()));

    {
        let mut file = fs::File::create(&tmp_path).map_err(|source| ConfigSaveError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        file.write_all(payload.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|source| {
                let _ = fs::remove_file(&tmp_path);
                ConfigSaveError::Io {
                    path: tmp_path.clone(),
                    source,
                }
            })?;
    }

    let mut last_err: Option<io::Error> = None;
    for (attempt, delay_ms) in std::iter::once(0u64)
        .chain(RENAME_RETRY_DELAYS_MS.iter().copied())
        .enumerate()
    {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(delay_ms));
        }
        match fs::rename(&tmp_path, path) {
            Ok(()) => return Ok(()),
            Err(err) => {
                let retryable = matches!(
                    err.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::AlreadyExists
                ) || err.raw_os_error() == Some(32)
                    || err.raw_os_error() == Some(5);
                last_err = Some(err);
                if !retryable {
                    break;
                }
            }
        }
    }

    let _ = fs::remove_file(&tmp_path);
    Err(ConfigSaveError::Io {
        path: path.to_path_buf(),
        source: last_err.unwrap_or_else(|| io::Error::other("rename failed")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// CFG-01: AppConfig roundtrip serialization and atomic write leave no leftover temp files.
    #[test]
    fn cfg_01_roundtrip_serialize_and_load() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("agy-monitor").join("config.json");
        let original = AppConfig {
            schema_version: CURRENT_SCHEMA_VERSION,
            theme_mode: ThemeMode::Light,
            always_on_top: true,
            compact_mode: true,
            normal_window_size: [1024.0, 720.0],
            normal_window_pos: Some([120.0, 80.0]),
            sidebar_width: 340.0,
            steps_newest_first: false,
            poll_interval_secs: 5,
            alert_config: AlertConfig {
                warn_percent: 65.0,
                danger_percent: 82.0,
                token_limit_threshold: Some(120_000),
                compaction_alert: false,
                taskbar_flash: false,
            },
            pinned_session_ids: vec!["sess-1".to_string(), "sess-2".to_string()],
        };

        save_config_to_path(&cfg_path, &original, None).unwrap();
        let loaded = load_config_from_path(&cfg_path);
        assert!(!loaded.autosave_suppressed);
        assert!(loaded.status_message.is_none());
        assert_eq!(loaded.config, original);

        // Verify atomic write left no `.tmp.` artifacts behind.
        let entries: Vec<String> = fs::read_dir(cfg_path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.json".to_string()]);
    }

    /// CFG-02: Corrupted JSON falls back to default config without suppressing autosave.
    #[test]
    fn cfg_02_corrupted_json_falls_back_to_default() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.json");
        fs::write(&cfg_path, "{broken json!!!").unwrap();

        let loaded = load_config_from_path(&cfg_path);
        assert_eq!(loaded.config, AppConfig::default());
        assert!(!loaded.autosave_suppressed);
        assert!(loaded.status_message.is_some());
    }

    /// CFG-03: Future schema_version > 1 falls back to default and suppresses autosave.
    #[test]
    fn cfg_03_future_schema_version_suppresses_autosave() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.json");
        fs::write(
            &cfg_path,
            r#"{"schema_version": 99, "theme_mode": "unknown_future_theme"}"#,
        )
        .unwrap();

        let loaded = load_config_from_path(&cfg_path);
        assert_eq!(loaded.config, AppConfig::default());
        assert!(loaded.autosave_suppressed);
        assert!(loaded.status_message.is_some());
    }

    /// CFG-04: Saving inside ~/.gemini/ or explicit gemini_root is rejected.
    #[test]
    fn cfg_04_rejects_gemini_directory_paths() {
        let tmp = TempDir::new().unwrap();
        let gemini_dir = tmp.path().join(".gemini");
        fs::create_dir_all(&gemini_dir).unwrap();

        let direct = gemini_dir.join("config.json");
        let nested = gemini_dir.join("antigravity").join("config.json");
        let traversal = tmp
            .path()
            .join("other")
            .join("..")
            .join(".gemini")
            .join("config.json");

        for bad in [&direct, &nested, &traversal] {
            let err = save_config_to_path(bad, &AppConfig::default(), Some(&gemini_dir))
                .expect_err("must reject saving inside .gemini");
            assert!(matches!(err, ConfigSaveError::ForbiddenGeminiPath(_)));
            assert!(!bad.exists());
        }

        // Non-gemini custom root passed explicitly as gemini_root must also be rejected.
        let custom_root = tmp.path().join("custom_gemini_data");
        fs::create_dir_all(&custom_root).unwrap();
        let inside_custom = custom_root.join("config.json");
        let err = save_config_to_path(&inside_custom, &AppConfig::default(), Some(&custom_root))
            .expect_err("must reject explicit gemini_root");
        assert!(matches!(err, ConfigSaveError::ForbiddenGeminiPath(_)));
        assert!(!inside_custom.exists());
    }

    /// CFG-05: Non-finite and extreme out-of-range window coordinates reset, while valid multi-monitor coords stay.
    #[test]
    fn cfg_05_resets_invalid_and_out_of_range_window_geometry() {
        assert_eq!(sanitize_window_pos(Some([f32::NAN, 100.0])), None);
        assert_eq!(sanitize_window_pos(Some([100.0, f32::INFINITY])), None);
        assert_eq!(sanitize_window_pos(Some([-32000.0, -32000.0])), None);
        assert_eq!(sanitize_window_pos(Some([12000.0, 200.0])), None);
        assert_eq!(sanitize_window_pos(Some([200.0, -5000.0])), None);

        assert_eq!(
            sanitize_window_pos(Some([-1280.0, 100.0])),
            Some([-1280.0, 100.0])
        );
        assert_eq!(
            sanitize_window_pos(Some([1920.0, 0.0])),
            Some([1920.0, 0.0])
        );

        assert_eq!(sanitize_window_size([400.0, 300.0]), MIN_NORMAL_SIZE);
        assert_eq!(sanitize_window_size([f32::NAN, 800.0]), DEFAULT_NORMAL_SIZE);
        assert_eq!(sanitize_window_size([0.0, 800.0]), DEFAULT_NORMAL_SIZE);
        assert_eq!(sanitize_window_size([1100.0, 750.0]), [1100.0, 750.0]);
    }

    /// CFG-07: Monitor work-area check rejects disconnected-monitor coords while keeping valid negative multi-monitor coords,
    /// and AlertConfig::sanitize enforces the 5% minimum warn threshold.
    #[test]
    fn cfg_07_monitor_visibility_and_alert_warn_floor() {
        let primary_only = [LogicalRect {
            min_x: 0.0,
            min_y: 0.0,
            max_x: 1920.0,
            max_y: 1040.0,
        }];
        let size = [1240.0, 820.0];

        // Position from a disconnected right-hand external monitor must be reset.
        assert_eq!(
            sanitize_window_pos_for_monitors(Some([2300.0, 100.0]), size, &primary_only),
            None
        );
        // Position on the connected primary monitor is kept.
        assert_eq!(
            sanitize_window_pos_for_monitors(Some([100.0, 80.0]), size, &primary_only),
            Some([100.0, 80.0])
        );

        // Negative coordinate on a connected left-hand monitor is preserved.
        let dual_monitors = [
            LogicalRect {
                min_x: -1920.0,
                min_y: 0.0,
                max_x: 0.0,
                max_y: 1040.0,
            },
            primary_only[0],
        ];
        assert_eq!(
            sanitize_window_pos_for_monitors(Some([-1500.0, 100.0]), size, &dual_monitors),
            Some([-1500.0, 100.0])
        );

        // AlertConfig::sanitize enforces warn_percent >= 5.0 and danger_percent >= warn + 1.0.
        let mut alert = AlertConfig {
            warn_percent: 2.0,
            danger_percent: 4.0,
            ..Default::default()
        };
        alert.sanitize();
        assert_eq!(alert.warn_percent, MIN_WARN_PERCENT);
        assert_eq!(alert.danger_percent, MIN_DANGER_PERCENT);
    }

    /// CFG-08: Pinned session IDs are deduplicated, trimmed, capped at MAX_PINNED_SESSIONS (50),
    /// and toggle rejects additions once the cap is reached.
    #[test]
    fn cfg_08_pinned_sessions_sanitized_and_capped_at_50() {
        let mut raw: Vec<String> = (0..60).map(|i| format!("sess-{i:02}")).collect();
        raw.insert(0, "   ".to_string());
        raw.insert(2, "sess-00".to_string()); // duplicate
        let mut cfg = AppConfig {
            pinned_session_ids: raw,
            ..Default::default()
        };
        cfg.sanitize();
        assert_eq!(cfg.pinned_session_ids.len(), MAX_PINNED_SESSIONS);
        assert_eq!(cfg.pinned_session_ids.first().unwrap(), "sess-00");
        assert_eq!(cfg.pinned_session_ids.last().unwrap(), "sess-49");

        // At limit: adding a new ID is rejected.
        assert_eq!(
            toggle_pinned_session(&mut cfg.pinned_session_ids, "sess-new"),
            PinToggleResult::LimitReached
        );
        assert_eq!(cfg.pinned_session_ids.len(), MAX_PINNED_SESSIONS);

        // Removing an existing ID succeeds, and then a new ID can be added.
        assert_eq!(
            toggle_pinned_session(&mut cfg.pinned_session_ids, "sess-10"),
            PinToggleResult::Unpinned
        );
        assert_eq!(cfg.pinned_session_ids.len(), MAX_PINNED_SESSIONS - 1);
        assert_eq!(
            toggle_pinned_session(&mut cfg.pinned_session_ids, "sess-new"),
            PinToggleResult::Pinned
        );
        assert_eq!(cfg.pinned_session_ids.len(), MAX_PINNED_SESSIONS);
        assert!(cfg.pinned_session_ids.contains(&"sess-new".to_string()));
    }
}
