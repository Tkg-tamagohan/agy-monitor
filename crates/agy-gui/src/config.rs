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
        self.warn_percent = self.warn_percent.clamp(1.0, 99.0);
        let min_danger = (self.warn_percent + 1.0).min(100.0);
        self.danger_percent = self.danger_percent.clamp(min_danger, 100.0);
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
    }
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
}
