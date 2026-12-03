#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod config;
mod fonts;
mod icon;
mod theme;
mod usage_view;

use std::path::PathBuf;
use std::process::ExitCode;

use agy_core::paths::GeminiPaths;
use eframe::egui;

use crate::app::{AgyMonitorApp, COMPACT_SIZE, CliRuntimeOverrides};
use crate::config::{
    AppConfig, ConfigLoadResult, MIN_NORMAL_SIZE, connected_monitor_work_areas,
    default_config_path, load_config_from_path, sanitize_window_pos_for_monitors,
    sanitize_window_size,
};
use crate::icon::load_app_icon;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CliOptions {
    gemini_dir: Option<PathBuf>,
    config_path: Option<PathBuf>,
    compact: bool,
    always_on_top: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliAction {
    Run(CliOptions),
    Help,
    Version,
}

fn help_text() -> String {
    format!(
        "agy-monitor {} - Antigravity ローカルコンテキスト監視モニター\n\n\
         使い方:\n  agy-monitor [オプション]\n\n\
         オプション:\n  \
         --gemini-dir <path>   監視対象の .gemini ディレクトリを指定\n  \
         --config <path>       設定 JSON ファイルのパスを指定（不在時は既定値で起動し保存時に作成）\n  \
         --compact             今回の起動のみコンパクト HUD で開始（設定ファイルへ書き戻さない）\n  \
         --always-on-top       今回の起動のみ最前面固定で開始（設定ファイルへ書き戻さない）\n  \
         -h, --help            このヘルプを表示して終了\n  \
         -V, --version         バージョンを表示して終了",
        env!("CARGO_PKG_VERSION")
    )
}

fn version_text() -> String {
    format!("agy-monitor {}", env!("CARGO_PKG_VERSION"))
}

fn parse_cli_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter().map(|s| s.as_ref().to_string());
    // Skip argv[0] (executable name)
    let _ = iter.next();

    let mut opts = CliOptions::default();

    while let Some(arg) = iter.next() {
        if arg == "--help" || arg == "-h" {
            return Ok(CliAction::Help);
        }
        if arg == "--version" || arg == "-V" {
            return Ok(CliAction::Version);
        }
        if arg == "--compact" {
            opts.compact = true;
            continue;
        }
        if arg == "--always-on-top" {
            opts.always_on_top = true;
            continue;
        }
        if arg == "--gemini-dir" {
            let val = iter
                .next()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| "--gemini-dir にはパスを指定してください".to_string())?;
            opts.gemini_dir = Some(PathBuf::from(val));
            continue;
        }
        if let Some(val) = arg.strip_prefix("--gemini-dir=") {
            if val.is_empty() {
                return Err("--gemini-dir にはパスを指定してください".to_string());
            }
            opts.gemini_dir = Some(PathBuf::from(val));
            continue;
        }
        if arg == "--config" {
            let val = iter
                .next()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| "--config にはファイルパスを指定してください".to_string())?;
            opts.config_path = Some(PathBuf::from(val));
            continue;
        }
        if let Some(val) = arg.strip_prefix("--config=") {
            if val.is_empty() {
                return Err("--config にはファイルパスを指定してください".to_string());
            }
            opts.config_path = Some(PathBuf::from(val));
            continue;
        }
        return Err(format!(
            "未知の引数です: {arg}\n--help で利用可能なオプションを確認してください"
        ));
    }

    Ok(CliAction::Run(opts))
}

#[derive(Debug, Clone)]
struct ResolvedLaunch {
    paths: GeminiPaths,
    config_path: Option<PathBuf>,
    loaded: ConfigLoadResult,
    overrides: CliRuntimeOverrides,
    viewport_config: AppConfig,
}

fn absolutize_cli_path(path: PathBuf, cwd: Option<&std::path::Path>) -> PathBuf {
    if path.is_relative()
        && let Some(base) = cwd
    {
        return base.join(path);
    }
    path
}

fn resolve_launch(opts: CliOptions) -> ResolvedLaunch {
    let cwd = std::env::current_dir().ok();
    resolve_launch_with_cwd(opts, cwd.as_deref())
}

fn resolve_launch_with_cwd(opts: CliOptions, cwd: Option<&std::path::Path>) -> ResolvedLaunch {
    let paths = match opts.gemini_dir {
        Some(dir) => GeminiPaths::from_gemini_dir(absolutize_cli_path(dir, cwd)),
        None => GeminiPaths::discover().unwrap_or_else(|_| GeminiPaths::from_gemini_dir(".gemini")),
    };
    let config_path = opts
        .config_path
        .map(|p| absolutize_cli_path(p, cwd))
        .or_else(default_config_path);
    let loaded = config_path
        .as_deref()
        .map(load_config_from_path)
        .unwrap_or_default();
    let overrides = CliRuntimeOverrides {
        compact_mode: opts.compact,
        always_on_top: opts.always_on_top,
    };

    let mut viewport_config = loaded.config.clone();
    viewport_config.sanitize();
    if overrides.compact_mode {
        viewport_config.compact_mode = true;
    }
    if overrides.always_on_top {
        viewport_config.always_on_top = true;
    }

    ResolvedLaunch {
        paths,
        config_path,
        loaded,
        overrides,
        viewport_config,
    }
}

fn build_viewport_builder(cfg: &AppConfig) -> egui::ViewportBuilder {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Antigravity Monitor")
        .with_icon(load_app_icon());
    let effective_size = if cfg.compact_mode {
        viewport = viewport
            .with_inner_size(COMPACT_SIZE)
            .with_min_inner_size(COMPACT_SIZE);
        [COMPACT_SIZE.x, COMPACT_SIZE.y]
    } else {
        let size = sanitize_window_size(cfg.normal_window_size);
        viewport = viewport
            .with_inner_size(size)
            .with_min_inner_size(MIN_NORMAL_SIZE);
        size
    };
    let monitors = connected_monitor_work_areas();
    if let Some(pos) =
        sanitize_window_pos_for_monitors(cfg.normal_window_pos, effective_size, &monitors)
    {
        viewport = viewport.with_position(pos);
    }
    if cfg.always_on_top {
        viewport = viewport.with_window_level(egui::WindowLevel::AlwaysOnTop);
    }
    viewport
}

fn main() -> ExitCode {
    let action = match parse_cli_args(std::env::args()) {
        Ok(action) => action,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(2);
        }
    };

    let opts = match action {
        CliAction::Help => {
            println!("{}", help_text());
            return ExitCode::SUCCESS;
        }
        CliAction::Version => {
            println!("{}", version_text());
            return ExitCode::SUCCESS;
        }
        CliAction::Run(opts) => opts,
    };

    let launch = resolve_launch(opts);
    let options = eframe::NativeOptions {
        viewport: build_viewport_builder(&launch.viewport_config),
        ..Default::default()
    };

    let res = eframe::run_native(
        "Antigravity Monitor",
        options,
        Box::new(move |cc| {
            let app = AgyMonitorApp::try_new_with_overrides(
                cc,
                launch.paths,
                launch.config_path,
                launch.loaded,
                launch.overrides,
            )?;
            Ok(Box::new(app))
        }),
    );

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("GUI の起動に失敗しました: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
mod tests {
    use super::*;
    use crate::config::save_config_to_path;
    use tempfile::TempDir;

    #[test]
    fn cli_01_parses_all_supported_flags() {
        let parsed = parse_cli_args([
            "agy-monitor",
            "--gemini-dir",
            "C:/tmp/my-gemini",
            "--config=C:/tmp/my-config.json",
            "--compact",
            "--always-on-top",
        ])
        .unwrap();

        assert_eq!(
            parsed,
            CliAction::Run(CliOptions {
                gemini_dir: Some(PathBuf::from("C:/tmp/my-gemini")),
                config_path: Some(PathBuf::from("C:/tmp/my-config.json")),
                compact: true,
                always_on_top: true,
            })
        );
    }

    #[test]
    fn cli_02_help_version_and_error_cases() {
        assert_eq!(
            parse_cli_args(["agy-monitor", "--help"]).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_cli_args(["agy-monitor", "-h"]).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_cli_args(["agy-monitor", "--version"]).unwrap(),
            CliAction::Version
        );
        assert_eq!(
            parse_cli_args(["agy-monitor", "-V"]).unwrap(),
            CliAction::Version
        );

        assert!(parse_cli_args(["agy-monitor", "--unknown-flag"]).is_err());
        assert!(parse_cli_args(["agy-monitor", "--gemini-dir"]).is_err());
        assert!(parse_cli_args(["agy-monitor", "--config="]).is_err());
    }

    #[test]
    fn cli_03_priority_cli_over_saved_config_over_default_without_mutating_loaded_config() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("custom_config.json");
        let saved = AppConfig {
            compact_mode: false,
            always_on_top: false,
            poll_interval_secs: 9,
            ..AppConfig::default()
        };
        save_config_to_path(&cfg_path, &saved, None).unwrap();

        let launch = resolve_launch(CliOptions {
            gemini_dir: Some(tmp.path().join("gemini_root")),
            config_path: Some(cfg_path.clone()),
            compact: true,
            always_on_top: true,
        });

        // Runtime viewport reflects CLI overrides.
        assert!(launch.viewport_config.compact_mode);
        assert!(launch.viewport_config.always_on_top);
        assert_eq!(launch.viewport_config.poll_interval_secs, 9);

        // Loaded persisted config retains original false values so autosave will not write back CLI overrides.
        assert!(!launch.loaded.config.compact_mode);
        assert!(!launch.loaded.config.always_on_top);
        assert!(launch.overrides.compact_mode);
        assert!(launch.overrides.always_on_top);
        assert_eq!(launch.paths.gemini_dir, tmp.path().join("gemini_root"));
    }

    #[test]
    fn cli_04_missing_config_path_uses_defaults() {
        let tmp = TempDir::new().unwrap();
        let missing_cfg = tmp.path().join("does_not_exist").join("config.json");

        let launch = resolve_launch(CliOptions {
            gemini_dir: Some(tmp.path().join("gemini_root")),
            config_path: Some(missing_cfg.clone()),
            compact: false,
            always_on_top: false,
        });

        assert_eq!(launch.config_path, Some(missing_cfg));
        assert_eq!(launch.loaded.config, AppConfig::default());
        assert!(!launch.loaded.autosave_suppressed);
    }

    #[test]
    fn cli_05_bare_relative_config_filename_saves_successfully() {
        let tmp = TempDir::new().unwrap();
        let launch = resolve_launch_with_cwd(
            CliOptions {
                gemini_dir: Some(PathBuf::from("my_gemini")),
                config_path: Some(PathBuf::from("my_config.json")),
                compact: false,
                always_on_top: false,
            },
            Some(tmp.path()),
        );

        let cfg_path = launch.config_path.expect("config path expected");
        assert_eq!(cfg_path, tmp.path().join("my_config.json"));
        assert_eq!(launch.paths.gemini_dir, tmp.path().join("my_gemini"));

        save_config_to_path(
            &cfg_path,
            &launch.loaded.config,
            Some(&launch.paths.gemini_dir),
        )
        .expect("saving bare relative --config filename must succeed");
        assert!(cfg_path.is_file());
    }
}
