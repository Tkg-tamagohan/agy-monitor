use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agy_core::analyzer::{ConversationAnalysis, StepSummary, detect_cache_hit_drops};
use agy_core::export::{
    default_export_dir, format_session_summary_json, format_session_summary_markdown,
    format_usage_report_csv, format_usage_report_markdown, write_export_file,
};
use agy_core::models::format_model_short_label;
use agy_core::monitor::{MonitorCommand, MonitorConfig, MonitorHandle, MonitorSnapshot};
use agy_core::paths::{GeminiPaths, Surface};
use agy_core::sessions::{SessionSummary, short_id};
use agy_core::usage::UsageReport;
use chrono::{DateTime, Local, TimeZone, Utc};
use eframe::egui;
use egui_plot::{Corner, HLine, Legend, Line, Plot, PlotPoints, Points, VLine};

use crate::config::{
    AlertConfig, AppConfig, ConfigLoadResult, MAX_DANGER_PERCENT, MAX_PINNED_SESSIONS,
    MAX_WARN_PERCENT, MIN_DANGER_PERCENT, MIN_NORMAL_SIZE, MIN_WARN_PERCENT, PinToggleResult,
    sanitize_poll_interval_secs, sanitize_sidebar_width, sanitize_window_pos, sanitize_window_size,
    save_config_to_path, toggle_pinned_session,
};
use crate::fonts::install_japanese_fonts;
use crate::theme::{Palette, ThemeMode, apply_theme};
use crate::usage_view::{
    ProjectScanContext, UsageExportAction, UsageViewState, render_usage_phase2_with_project,
};

pub(crate) const COMPACT_SIZE: egui::Vec2 = egui::vec2(380.0, 170.0);
const CONFIG_SAVE_DEBOUNCE: Duration = Duration::from_millis(500);
const EXPORT_NOTICE_DURATION: Duration = Duration::from_secs(6);
const ALERT_RECOVERY_HYSTERESIS_PCT: f64 = 5.0;
const SIDEBAR_SEARCH_ID: &str = "sidebar_search_input";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CliRuntimeOverrides {
    pub compact_mode: bool,
    pub always_on_top: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub(crate) enum AlertLevel {
    #[default]
    None,
    Warning,
    Danger,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AlertState {
    pub armed_level: AlertLevel,
    pub last_compaction_count: Option<usize>,
    pub compaction_alert_count: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AlertEvaluation {
    pub banner_level: AlertLevel,
    pub token_limit_exceeded: bool,
    pub compaction_notice_count: Option<usize>,
    pub attention: Option<egui::UserAttentionType>,
}

pub(crate) fn evaluate_session_alert(
    state: &mut AlertState,
    used_percent: f64,
    used_tokens: u64,
    compaction_count: usize,
    cfg: &AlertConfig,
    window_focused: bool,
) -> AlertEvaluation {
    let token_exceeded = cfg
        .token_limit_threshold
        .is_some_and(|lim| lim > 0 && used_tokens >= lim);
    let token_recovered = cfg
        .token_limit_threshold
        .is_none_or(|lim| lim == 0 || used_tokens <= lim.saturating_sub((lim / 20).max(1)));

    let raw_level = if used_percent >= cfg.danger_percent || token_exceeded {
        AlertLevel::Danger
    } else if used_percent >= cfg.warn_percent {
        AlertLevel::Warning
    } else {
        AlertLevel::None
    };

    let warn_recovery = (cfg.warn_percent - ALERT_RECOVERY_HYSTERESIS_PCT).max(0.0);
    let danger_recovery = (cfg.danger_percent - ALERT_RECOVERY_HYSTERESIS_PCT).max(0.0);

    let mut triggered_usage_level: Option<AlertLevel> = None;
    match state.armed_level {
        AlertLevel::None => {
            if raw_level == AlertLevel::Danger {
                state.armed_level = AlertLevel::Danger;
                triggered_usage_level = Some(AlertLevel::Danger);
            } else if raw_level == AlertLevel::Warning {
                state.armed_level = AlertLevel::Warning;
                triggered_usage_level = Some(AlertLevel::Warning);
            }
        }
        AlertLevel::Warning => {
            if raw_level == AlertLevel::Danger {
                state.armed_level = AlertLevel::Danger;
                triggered_usage_level = Some(AlertLevel::Danger);
            } else if used_percent <= warn_recovery && token_recovered {
                state.armed_level = AlertLevel::None;
            }
        }
        AlertLevel::Danger => {
            if used_percent <= warn_recovery && token_recovered {
                state.armed_level = AlertLevel::None;
            } else if used_percent <= danger_recovery && token_recovered {
                state.armed_level = AlertLevel::Warning;
            }
        }
    }

    let mut triggered_compaction = false;
    match state.last_compaction_count {
        None => {
            state.last_compaction_count = Some(compaction_count);
        }
        Some(prev) => {
            if compaction_count > prev {
                state.last_compaction_count = Some(compaction_count);
                if cfg.compaction_alert {
                    triggered_compaction = true;
                    state.compaction_alert_count = Some(compaction_count);
                }
            } else if compaction_count < prev {
                state.last_compaction_count = Some(compaction_count);
            }
        }
    }
    if !cfg.compaction_alert {
        state.compaction_alert_count = None;
    }

    let raw_attention = if triggered_usage_level == Some(AlertLevel::Danger) {
        Some(egui::UserAttentionType::Critical)
    } else if triggered_usage_level == Some(AlertLevel::Warning) || triggered_compaction {
        Some(egui::UserAttentionType::Informational)
    } else {
        None
    };

    let attention = if cfg.taskbar_flash && !window_focused {
        raw_attention
    } else {
        None
    };

    AlertEvaluation {
        banner_level: raw_level,
        token_limit_exceeded: token_exceeded,
        compaction_notice_count: state.compaction_alert_count,
        attention,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainTab {
    Realtime,
    UsagePhase2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetailTab {
    Steps,
    HeavyTools,
    Subagents,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum StepTypeFilter {
    #[default]
    All,
    User,
    Planner,
    Tool,
    CompactionOnly,
}

impl StepTypeFilter {
    const ALL_OPTIONS: [StepTypeFilter; 5] = [
        StepTypeFilter::All,
        StepTypeFilter::User,
        StepTypeFilter::Planner,
        StepTypeFilter::Tool,
        StepTypeFilter::CompactionOnly,
    ];

    fn label(self) -> &'static str {
        match self {
            StepTypeFilter::All => "全件",
            StepTypeFilter::User => "User",
            StepTypeFilter::Planner => "Planner",
            StepTypeFilter::Tool => "Tool",
            StepTypeFilter::CompactionOnly => "Compaction",
        }
    }

    fn matches(self, step: &StepSummary) -> bool {
        match self {
            StepTypeFilter::All => true,
            StepTypeFilter::User => step.step_type == "USER_INPUT",
            StepTypeFilter::Planner => step.step_type == "PLANNER_RESPONSE",
            StepTypeFilter::Tool => step.step_type == "GENERIC" || step.step_type.contains("TOOL"),
            StepTypeFilter::CompactionOnly => step.compacted || step.step_type == "CHECKPOINT",
        }
    }
}

pub(crate) fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        if n.len() > h.len() {
            return false;
        }
        return h
            .windows(n.len())
            .any(|w| w.iter().zip(n).all(|(a, b)| a.to_ascii_lowercase() == *b));
    }
    haystack.to_lowercase().contains(needle_lower)
}

fn step_matches_query(step: &StepSummary, q_lower: &str) -> bool {
    if q_lower.is_empty() {
        return true;
    }
    contains_ignore_case(&step.summary, q_lower)
        || contains_ignore_case(&step.step_type, q_lower)
        || step.step_index.to_string().contains(q_lower)
        || contains_ignore_case(&step.source, q_lower)
        || contains_ignore_case(&step.status, q_lower)
}

fn surface_index(surface: Surface) -> usize {
    match surface {
        Surface::App => 0,
        Surface::Cli => 1,
        Surface::Ide => 2,
        Surface::Backup => 3,
    }
}

fn surface_display_label(surface: Surface) -> &'static str {
    match surface {
        Surface::App => "App",
        Surface::Cli => "CLI",
        Surface::Ide => "IDE",
        Surface::Backup => "Backup",
    }
}

pub struct AgyMonitorApp {
    monitor: MonitorHandle,
    main_tab: MainTab,
    detail_tab: DetailTab,
    steps_newest_first: bool,
    step_type_filter: StepTypeFilter,
    step_search_query: String,
    selected_step: Option<(String, u64)>,
    step_preview_open: bool,
    theme_mode: ThemeMode,
    always_on_top: bool,
    compact_mode: bool,
    persisted_always_on_top: bool,
    persisted_compact_mode: bool,
    cli_always_on_top_override: bool,
    cli_compact_override: bool,
    saved_normal_size: egui::Vec2,
    saved_normal_pos: Option<egui::Pos2>,
    sidebar_width: f32,
    poll_interval_secs: u64,
    alert_config: AlertConfig,
    pinned_session_ids: Vec<String>,
    alert_states: HashMap<String, AlertState>,
    settings_open: bool,
    config_path: Option<PathBuf>,
    gemini_root: PathBuf,
    autosave_suppressed: bool,
    config_status_message: Option<String>,
    config_dirty_since: Option<Instant>,
    project_filter: String,
    surface_filter: [bool; 4],
    search_query: String,
    focus_sidebar_search: bool,
    expanded_roots: HashSet<String>,
    copied_until: Option<Instant>,
    export_dir_override: Option<PathBuf>,
    export_notice: Option<(String, bool, Instant)>,
    usage_view_state: UsageViewState,
    phase2_initialized: bool,
    frame_snapshot: Option<MonitorSnapshot>,
}

impl AgyMonitorApp {
    pub fn try_new_with_overrides(
        cc: &eframe::CreationContext<'_>,
        paths: GeminiPaths,
        config_path: Option<PathBuf>,
        loaded: ConfigLoadResult,
        overrides: CliRuntimeOverrides,
    ) -> std::io::Result<Self> {
        install_japanese_fonts(&cc.egui_ctx);
        let mut app_cfg = loaded.config;
        app_cfg.sanitize();
        let theme_mode = app_cfg.theme_mode;
        apply_theme(&cc.egui_ctx, theme_mode);

        let gemini_root = paths.gemini_dir.clone();
        let egui_ctx = cc.egui_ctx.clone();
        let mut monitor_cfg = MonitorConfig::new(paths);
        monitor_cfg.poll_interval = Duration::from_secs(app_cfg.poll_interval_secs);
        monitor_cfg.notify = Some(Arc::new(move || {
            egui_ctx.request_repaint();
        }));
        let monitor = MonitorHandle::try_start(monitor_cfg)?;

        let persisted_always_on_top = app_cfg.always_on_top;
        let persisted_compact_mode = app_cfg.compact_mode;
        let runtime_always_on_top = persisted_always_on_top || overrides.always_on_top;
        let runtime_compact_mode = persisted_compact_mode || overrides.compact_mode;

        Ok(Self {
            monitor,
            main_tab: MainTab::Realtime,
            detail_tab: DetailTab::Steps,
            steps_newest_first: app_cfg.steps_newest_first,
            step_type_filter: StepTypeFilter::All,
            step_search_query: String::new(),
            selected_step: None,
            step_preview_open: true,
            theme_mode,
            always_on_top: runtime_always_on_top,
            compact_mode: runtime_compact_mode,
            persisted_always_on_top,
            persisted_compact_mode,
            cli_always_on_top_override: overrides.always_on_top,
            cli_compact_override: overrides.compact_mode,
            saved_normal_size: egui::vec2(
                app_cfg.normal_window_size[0],
                app_cfg.normal_window_size[1],
            ),
            saved_normal_pos: app_cfg.normal_window_pos.map(|[x, y]| egui::pos2(x, y)),
            sidebar_width: app_cfg.sidebar_width,
            poll_interval_secs: app_cfg.poll_interval_secs,
            alert_config: app_cfg.alert_config,
            pinned_session_ids: app_cfg.pinned_session_ids,
            alert_states: HashMap::new(),
            settings_open: false,
            config_path,
            gemini_root,
            autosave_suppressed: loaded.autosave_suppressed,
            config_status_message: loaded.status_message,
            config_dirty_since: None,
            project_filter: String::new(),
            surface_filter: [true; 4],
            search_query: String::new(),
            focus_sidebar_search: false,
            expanded_roots: HashSet::new(),
            copied_until: None,
            export_dir_override: None,
            export_notice: None,
            usage_view_state: UsageViewState::default(),
            phase2_initialized: false,
            frame_snapshot: None,
        })
    }

    pub(crate) fn to_app_config(&self) -> AppConfig {
        let mut cfg = AppConfig {
            schema_version: crate::config::CURRENT_SCHEMA_VERSION,
            theme_mode: self.theme_mode,
            always_on_top: if self.cli_always_on_top_override {
                self.persisted_always_on_top
            } else {
                self.always_on_top
            },
            compact_mode: if self.cli_compact_override {
                self.persisted_compact_mode
            } else {
                self.compact_mode
            },
            normal_window_size: [self.saved_normal_size.x, self.saved_normal_size.y],
            normal_window_pos: self.saved_normal_pos.map(|p| [p.x, p.y]),
            sidebar_width: self.sidebar_width,
            steps_newest_first: self.steps_newest_first,
            poll_interval_secs: self.poll_interval_secs,
            alert_config: self.alert_config.clone(),
            pinned_session_ids: self.pinned_session_ids.clone(),
        };
        cfg.sanitize();
        cfg
    }

    fn mark_config_dirty(&mut self) {
        if !self.autosave_suppressed {
            self.config_dirty_since = Some(Instant::now());
        }
    }

    pub(crate) fn flush_config_save(&mut self) {
        if self.autosave_suppressed {
            self.config_dirty_since = None;
            return;
        }
        self.config_dirty_since = None;
        let Some(path) = self.config_path.as_deref() else {
            return;
        };
        let cfg = self.to_app_config();
        match save_config_to_path(path, &cfg, Some(&self.gemini_root)) {
            Ok(()) => {
                self.config_status_message = None;
            }
            Err(err) => {
                self.config_status_message = Some(err.to_string());
            }
        }
    }

    fn maybe_save_debounced(&mut self, ctx: &egui::Context) {
        if self.autosave_suppressed {
            return;
        }
        let Some(dirty_since) = self.config_dirty_since else {
            return;
        };
        let elapsed = dirty_since.elapsed();
        if elapsed >= CONFIG_SAVE_DEBOUNCE {
            self.flush_config_save();
        } else {
            ctx.request_repaint_after(CONFIG_SAVE_DEBOUNCE.saturating_sub(elapsed));
        }
    }

    pub(crate) fn record_window_geometry(
        &mut self,
        inner_rect: Option<egui::Rect>,
        outer_rect: Option<egui::Rect>,
        maximized: bool,
        minimized: bool,
    ) {
        if self.compact_mode || maximized || minimized {
            return;
        }
        let mut changed = false;
        if let Some(rect) = inner_rect {
            let sz = rect.size();
            if sz.x.is_finite()
                && sz.y.is_finite()
                && sz.x >= MIN_NORMAL_SIZE[0] - 1.0
                && sz.y >= MIN_NORMAL_SIZE[1] - 1.0
            {
                let clamped = sanitize_window_size([sz.x, sz.y]);
                let next = egui::vec2(clamped[0], clamped[1]);
                if (next - self.saved_normal_size).length() > 1.0 {
                    self.saved_normal_size = next;
                    changed = true;
                }
            }
        }
        if let Some(rect) = outer_rect
            && let Some([x, y]) = sanitize_window_pos(Some([rect.min.x, rect.min.y]))
        {
            let next = egui::pos2(x, y);
            let pos_changed = match self.saved_normal_pos {
                Some(prev) => (next - prev).length() > 1.0,
                None => true,
            };
            if pos_changed {
                self.saved_normal_pos = Some(next);
                changed = true;
            }
        }
        if changed {
            self.mark_config_dirty();
        }
    }

    fn toggle_always_on_top(&mut self, ctx: &egui::Context) {
        self.always_on_top = !self.always_on_top;
        self.cli_always_on_top_override = false;
        self.persisted_always_on_top = self.always_on_top;
        let level = if self.always_on_top {
            egui::WindowLevel::AlwaysOnTop
        } else {
            egui::WindowLevel::Normal
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
        self.mark_config_dirty();
    }

    fn toggle_compact_mode(&mut self, ctx: &egui::Context) {
        if !self.compact_mode {
            let (inner_rect, maximized, minimized) = ctx.input(|i| {
                let vp = i.viewport();
                (
                    vp.inner_rect,
                    vp.maximized.unwrap_or(false),
                    vp.minimized.unwrap_or(false),
                )
            });
            if !maximized
                && !minimized
                && let Some(rect) = inner_rect
            {
                let sz = rect.size();
                if sz.x >= MIN_NORMAL_SIZE[0] - 1.0 && sz.y >= MIN_NORMAL_SIZE[1] - 1.0 {
                    let clamped = sanitize_window_size([sz.x, sz.y]);
                    self.saved_normal_size = egui::vec2(clamped[0], clamped[1]);
                }
            }
            self.compact_mode = true;
            self.settings_open = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(COMPACT_SIZE));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(COMPACT_SIZE));
        } else {
            self.compact_mode = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(
                MIN_NORMAL_SIZE[0],
                MIN_NORMAL_SIZE[1],
            )));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(self.saved_normal_size));
        }
        self.cli_compact_override = false;
        self.persisted_compact_mode = self.compact_mode;
        self.mark_config_dirty();
    }

    fn export_dir(&self) -> PathBuf {
        self.export_dir_override
            .clone()
            .unwrap_or_else(default_export_dir)
    }

    fn set_export_notice(&mut self, ctx: &egui::Context, message: String, is_error: bool) {
        self.export_notice = Some((message, is_error, Instant::now() + EXPORT_NOTICE_DURATION));
        ctx.request_repaint_after(EXPORT_NOTICE_DURATION);
    }

    fn save_export(&mut self, ctx: &egui::Context, stem: &str, ext: &str, content: &str) {
        let dir = self.export_dir();
        match write_export_file(&dir, stem, ext, content, Some(&self.gemini_root)) {
            Ok(saved_path) => {
                self.set_export_notice(
                    ctx,
                    format!("保存しました: {}", saved_path.display()),
                    false,
                );
            }
            Err(err) => {
                self.set_export_notice(ctx, err.to_string(), true);
            }
        }
    }

    fn handle_usage_export(
        &mut self,
        ctx: &egui::Context,
        action: UsageExportAction,
        report: &UsageReport,
    ) {
        match action {
            UsageExportAction::CopyCsv => {
                let csv = format_usage_report_csv(report);
                ctx.copy_text(csv);
                self.set_export_notice(
                    ctx,
                    "期間統計テーブル (CSV) をクリップボードへコピーしました".to_string(),
                    false,
                );
            }
            UsageExportAction::SaveCsv => {
                let csv = format_usage_report_csv(report);
                self.save_export(ctx, "usage_report", "csv", &csv);
            }
            UsageExportAction::CopyMarkdown => {
                let md = format_usage_report_markdown(report);
                ctx.copy_text(md);
                self.set_export_notice(
                    ctx,
                    "期間統計レポート (Markdown) をクリップボードへコピーしました".to_string(),
                    false,
                );
            }
            UsageExportAction::SaveMarkdown => {
                let md = format_usage_report_markdown(report);
                self.save_export(ctx, "usage_report", "md", &md);
            }
        }
    }

    fn toggle_theme(&mut self, ctx: &egui::Context) {
        self.theme_mode = match self.theme_mode {
            ThemeMode::Dark => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::Dark,
        };
        apply_theme(ctx, self.theme_mode);
        self.mark_config_dirty();
    }

    pub(crate) fn run_logic_pass(
        &mut self,
        ctx: &egui::Context,
        snap: &MonitorSnapshot,
    ) -> Option<AlertEvaluation> {
        let eval = self.evaluate_current_alert(ctx, snap);
        self.maybe_save_debounced(ctx);
        eval
    }

    fn evaluate_current_alert(
        &mut self,
        ctx: &egui::Context,
        snap: &MonitorSnapshot,
    ) -> Option<AlertEvaluation> {
        let analysis = snap.analysis.as_ref()?;
        let (focused, minimized) = ctx.input(|i| {
            let vp = i.viewport();
            (vp.focused.unwrap_or(true), vp.minimized.unwrap_or(false))
        });
        let window_focused = focused && !minimized;
        let state = self
            .alert_states
            .entry(analysis.conversation_id.clone())
            .or_default();
        let eval = evaluate_session_alert(
            state,
            analysis.used_percent,
            analysis.used_tokens,
            analysis.compactions.len(),
            &self.alert_config,
            window_focused,
        );
        if let Some(attention) = eval.attention {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(attention));
        }
        Some(eval)
    }
    fn run_frame_logic(&mut self, ctx: &egui::Context) {
        let snap = self.monitor.snapshot();
        let _ = self.run_logic_pass(ctx, &snap);
        self.frame_snapshot = Some(snap);
    }

    fn take_frame_snapshot(&mut self) -> MonitorSnapshot {
        self.frame_snapshot
            .take()
            .unwrap_or_else(|| self.monitor.snapshot())
    }
}

impl eframe::App for AgyMonitorApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.run_frame_logic(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let (inner_rect, outer_rect, maximized, minimized) = ui.ctx().input(|i| {
            let vp = i.viewport();
            (
                vp.inner_rect,
                vp.outer_rect,
                vp.maximized.unwrap_or(false),
                vp.minimized.unwrap_or(false),
            )
        });
        self.record_window_geometry(inner_rect, outer_rect, maximized, minimized);

        let snap = self.take_frame_snapshot();
        self.render_ui(ui, &snap);
        self.maybe_save_debounced(ui.ctx());
    }

    fn on_exit(&mut self) {
        if !self.autosave_suppressed && self.config_dirty_since.is_some() {
            self.flush_config_save();
        }
    }
}

enum SidebarPinnedEntry<'a> {
    Root(
        &'a agy_core::sessions::SessionTreeNode,
        Vec<&'a SessionSummary>,
    ),
    Standalone(&'a SessionSummary),
}

struct SidebarEntries<'a> {
    pinned: Vec<SidebarPinnedEntry<'a>>,
    normal: Vec<(
        &'a agy_core::sessions::SessionTreeNode,
        Vec<&'a SessionSummary>,
    )>,
}

impl AgyMonitorApp {
    fn surface_enabled(&self, surface: Surface) -> bool {
        self.surface_filter[surface_index(surface)]
    }

    fn effective_project_filter<'a>(&'a self, snap: &MonitorSnapshot) -> &'a str {
        if self.project_filter.is_empty()
            || !snap
                .index
                .projects
                .iter()
                .any(|p| p.key == self.project_filter)
        {
            ""
        } else {
            &self.project_filter
        }
    }

    fn session_passes_filters(
        &self,
        summary: &SessionSummary,
        proj_filter: &str,
        q_lower: &str,
    ) -> bool {
        if !self.surface_enabled(summary.surface) {
            return false;
        }
        if !proj_filter.is_empty() && summary.project_key != proj_filter {
            return false;
        }
        q_lower.is_empty() || session_matches_query(summary, q_lower)
    }

    fn toggle_pin(&mut self, session_id: &str) -> PinToggleResult {
        let res = toggle_pinned_session(&mut self.pinned_session_ids, session_id);
        if matches!(res, PinToggleResult::Pinned | PinToggleResult::Unpinned) {
            self.mark_config_dirty();
        }
        res
    }

    fn collect_sidebar_entries<'a>(&self, snap: &'a MonitorSnapshot) -> SidebarEntries<'a> {
        let proj_filter = self.effective_project_filter(snap);
        let q = self.search_query.trim().to_lowercase();

        let root_id_set: HashSet<&str> = snap
            .index
            .roots
            .iter()
            .map(|n| n.summary.conversation_id.as_str())
            .collect();

        // Pre-compute visible standalone pinned sessions (e.g., pinned subagents) so they are
        // excluded from parent nodes' matching_children and never duplicated.
        let mut pinned_standalone_ids: HashSet<&str> = HashSet::new();
        for pin_id in &self.pinned_session_ids {
            if root_id_set.contains(pin_id.as_str()) {
                continue;
            }
            if let Some(summary) = snap.index.by_id.get(pin_id)
                && self.session_passes_filters(summary, proj_filter, &q)
            {
                pinned_standalone_ids.insert(summary.conversation_id.as_str());
            }
        }

        let mut pinned = Vec::new();
        let mut pinned_root_ids: HashSet<&str> = HashSet::new();

        // 1. Pinned group (in saved pin order; missing IDs ignored)
        for pin_id in &self.pinned_session_ids {
            if let Some(node) = snap
                .index
                .roots
                .iter()
                .find(|n| n.summary.conversation_id == *pin_id)
            {
                let root = &node.summary;
                if !proj_filter.is_empty() && root.project_key != proj_filter {
                    continue;
                }
                let root_matches = self.surface_enabled(root.surface)
                    && (q.is_empty() || session_matches_query(root, &q));
                let matching_children: Vec<&SessionSummary> = node
                    .children
                    .iter()
                    .filter(|c| {
                        !pinned_standalone_ids.contains(c.conversation_id.as_str())
                            && self.surface_enabled(c.surface)
                            && (q.is_empty() || session_matches_query(c, &q))
                    })
                    .collect();
                if !root_matches && matching_children.is_empty() {
                    continue;
                }
                pinned_root_ids.insert(root.conversation_id.as_str());
                pinned.push(SidebarPinnedEntry::Root(node, matching_children));
            } else if let Some(summary) = snap.index.by_id.get(pin_id)
                && pinned_standalone_ids.contains(summary.conversation_id.as_str())
            {
                pinned.push(SidebarPinnedEntry::Standalone(summary));
            }
        }

        // 2. Normal root sessions (excluding roots already shown in Pinned group)
        let mut normal = Vec::new();
        for node in &snap.index.roots {
            let root = &node.summary;
            if pinned_root_ids.contains(root.conversation_id.as_str()) {
                continue;
            }
            if !proj_filter.is_empty() && root.project_key != proj_filter {
                continue;
            }
            let root_matches = self.surface_enabled(root.surface)
                && (q.is_empty() || session_matches_query(root, &q));
            let matching_children: Vec<&SessionSummary> = node
                .children
                .iter()
                .filter(|c| {
                    !pinned_standalone_ids.contains(c.conversation_id.as_str())
                        && self.surface_enabled(c.surface)
                        && (q.is_empty() || session_matches_query(c, &q))
                })
                .collect();
            if !root_matches && matching_children.is_empty() {
                continue;
            }
            normal.push((node, matching_children));
        }

        SidebarEntries { pinned, normal }
    }

    fn visible_sidebar_session_ids(&self, snap: &MonitorSnapshot) -> Vec<String> {
        let q = self.search_query.trim();
        let entries = self.collect_sidebar_entries(snap);
        let mut out = Vec::new();

        for entry in entries.pinned {
            match entry {
                SidebarPinnedEntry::Root(node, matching_children) => {
                    let root = &node.summary;
                    out.push(root.conversation_id.clone());
                    let is_expanded = if !q.is_empty() && !matching_children.is_empty() {
                        true
                    } else {
                        self.expanded_roots.contains(&root.conversation_id)
                    };
                    if is_expanded {
                        for child in matching_children {
                            out.push(child.conversation_id.clone());
                        }
                    }
                }
                SidebarPinnedEntry::Standalone(summary) => {
                    out.push(summary.conversation_id.clone());
                }
            }
        }

        for (node, matching_children) in entries.normal {
            let root = &node.summary;
            out.push(root.conversation_id.clone());
            let is_expanded = if !q.is_empty() && !matching_children.is_empty() {
                true
            } else {
                self.expanded_roots.contains(&root.conversation_id)
            };
            if is_expanded {
                for child in matching_children {
                    out.push(child.conversation_id.clone());
                }
            }
        }

        out
    }

    fn handle_keyboard_shortcuts(&mut self, ctx: &egui::Context, snap: &MonitorSnapshot) {
        let wants_kb = ctx.egui_wants_keyboard_input();

        let (focus_search, refresh_now, toggle_compact, toggle_pause, step_dir) =
            ctx.input_mut(|i| {
                let focus_search = self.main_tab == MainTab::Realtime
                    && !self.compact_mode
                    && i.consume_shortcut(&egui::KeyboardShortcut::new(
                        egui::Modifiers::COMMAND,
                        egui::Key::F,
                    ));
                let refresh_f5 = i.consume_shortcut(&egui::KeyboardShortcut::new(
                    egui::Modifiers::NONE,
                    egui::Key::F5,
                ));
                let refresh_ctrl_r = i.consume_shortcut(&egui::KeyboardShortcut::new(
                    egui::Modifiers::COMMAND,
                    egui::Key::R,
                ));
                let toggle_compact = i.consume_shortcut(&egui::KeyboardShortcut::new(
                    egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                    egui::Key::M,
                ));

                let mut toggle_pause = false;
                let mut step_dir: i32 = 0;
                if !wants_kb {
                    toggle_pause = i.consume_shortcut(&egui::KeyboardShortcut::new(
                        egui::Modifiers::NONE,
                        egui::Key::Space,
                    ));
                    if self.main_tab == MainTab::Realtime && !self.compact_mode {
                        if i.consume_shortcut(&egui::KeyboardShortcut::new(
                            egui::Modifiers::NONE,
                            egui::Key::ArrowDown,
                        )) {
                            step_dir = 1;
                        } else if i.consume_shortcut(&egui::KeyboardShortcut::new(
                            egui::Modifiers::NONE,
                            egui::Key::ArrowUp,
                        )) {
                            step_dir = -1;
                        }
                    }
                }
                (
                    focus_search,
                    refresh_f5 || refresh_ctrl_r,
                    toggle_compact,
                    toggle_pause,
                    step_dir,
                )
            });

        if focus_search {
            self.focus_sidebar_search = true;
        }
        if refresh_now {
            self.monitor.send(MonitorCommand::RefreshNow);
        }
        if toggle_compact {
            self.toggle_compact_mode(ctx);
        }
        if toggle_pause {
            self.monitor.send(MonitorCommand::SetPaused(!snap.paused));
        }
        if step_dir != 0 {
            let visible = self.visible_sidebar_session_ids(snap);
            if !visible.is_empty() {
                let target_idx = match snap
                    .selected_id
                    .as_deref()
                    .and_then(|sel| visible.iter().position(|id| id == sel))
                {
                    Some(idx) if step_dir > 0 => (idx + 1).min(visible.len() - 1),
                    Some(idx) => idx.saturating_sub(1),
                    None if step_dir > 0 => 0,
                    None => visible.len() - 1,
                };
                let target_id = visible[target_idx].clone();
                if snap.selected_id.as_deref() != Some(target_id.as_str()) {
                    self.monitor.send(MonitorCommand::SetFollowLatest(false));
                    self.monitor
                        .send(MonitorCommand::SelectConversation(Some(target_id)));
                }
            }
        }
    }

    fn render_ui(&mut self, ui: &mut egui::Ui, snap: &MonitorSnapshot) {
        let ctx = ui.ctx().clone();
        self.handle_keyboard_shortcuts(&ctx, snap);
        let palette = Palette::for_mode(self.theme_mode);
        let alert_eval = self.evaluate_current_alert(&ctx, snap);

        if self.compact_mode {
            self.render_compact_hud(ui, &ctx, snap, &palette, alert_eval);
            return;
        }

        self.render_top_bar(ui, &ctx, snap, &palette);

        match self.main_tab {
            MainTab::UsagePhase2 => {
                if !self.phase2_initialized {
                    self.phase2_initialized = true;
                    self.monitor.send(MonitorCommand::RefreshUsage(
                        self.usage_view_state.selected_period,
                    ));
                    self.monitor.send(MonitorCommand::RefreshCustomizations);
                }
                egui::CentralPanel::default().show(ui, |ui| {
                    let project_ctx = ProjectScanContext {
                        selected_project_root: snap.selected_project_root.as_deref(),
                        project_customizations: snap.project_customizations.as_deref(),
                        project_customizations_root: snap.project_customizations_root.as_deref(),
                        project_customizations_loading: snap.project_customizations_loading,
                    };
                    let actions = render_usage_phase2_with_project(
                        ui,
                        &mut self.usage_view_state,
                        snap.usage_report.as_deref(),
                        snap.usage_loading,
                        snap.customizations.as_deref(),
                        snap.customizations_loading,
                        project_ctx,
                        &palette,
                    );
                    if let Some(period) = actions.refresh_usage {
                        self.monitor.send(MonitorCommand::RefreshUsage(period));
                    }
                    if actions.refresh_customizations {
                        self.monitor.send(MonitorCommand::RefreshCustomizations);
                    }
                    if let Some(export_action) = actions.export_action
                        && let Some(report) = snap.usage_report.as_ref()
                    {
                        self.handle_usage_export(&ctx, export_action, report);
                    }
                    if let Some(root) = actions.refresh_project_customizations {
                        self.monitor
                            .send(MonitorCommand::RefreshProjectCustomizations(root));
                    }
                    if let Some(conv_id) = actions.select_conversation {
                        self.main_tab = MainTab::Realtime;
                        self.monitor
                            .send(MonitorCommand::SelectConversation(Some(conv_id)));
                    }
                });
            }
            MainTab::Realtime => {
                self.render_sidebar(ui, snap, &palette);
                self.render_main_pane(ui, &ctx, snap, &palette, alert_eval);
            }
        }

        if self.settings_open {
            self.render_settings_window(&ctx, &palette);
        }
    }

    fn render_settings_window(&mut self, ctx: &egui::Context, palette: &Palette) {
        let mut open = self.settings_open;
        let mut changed = false;
        let mut poll_changed = false;

        egui::Window::new("設定")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(340.0)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new("監視間隔")
                        .strong()
                        .color(palette.text_primary),
                );
                ui.horizontal(|ui| {
                    ui.label("ポーリング間隔:");
                    let mut secs = self.poll_interval_secs;
                    let resp = ui.add(egui::DragValue::new(&mut secs).range(1..=60).suffix(" 秒"));
                    if resp.changed() {
                        let clamped = sanitize_poll_interval_secs(secs);
                        if clamped != self.poll_interval_secs {
                            self.poll_interval_secs = clamped;
                            poll_changed = true;
                            changed = true;
                        }
                    }
                });

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);

                ui.label(
                    egui::RichText::new("コンテキスト逼迫アラート")
                        .strong()
                        .color(palette.text_primary),
                );

                ui.horizontal(|ui| {
                    ui.label("警告しきい値:");
                    let mut warn = self.alert_config.warn_percent;
                    if ui
                        .add(
                            egui::DragValue::new(&mut warn)
                                .range(MIN_WARN_PERCENT..=MAX_WARN_PERCENT)
                                .speed(0.5)
                                .suffix("%"),
                        )
                        .changed()
                    {
                        self.alert_config.warn_percent = warn;
                        self.alert_config.sanitize();
                        changed = true;
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("危険しきい値:");
                    let mut danger = self.alert_config.danger_percent;
                    if ui
                        .add(
                            egui::DragValue::new(&mut danger)
                                .range(MIN_DANGER_PERCENT..=MAX_DANGER_PERCENT)
                                .speed(0.5)
                                .suffix("%"),
                        )
                        .changed()
                    {
                        self.alert_config.danger_percent = danger;
                        self.alert_config.sanitize();
                        changed = true;
                    }
                });

                ui.horizontal(|ui| {
                    let mut limit_enabled = self.alert_config.token_limit_threshold.is_some();
                    if ui
                        .checkbox(&mut limit_enabled, "任意トークン上限")
                        .changed()
                    {
                        self.alert_config.token_limit_threshold =
                            if limit_enabled { Some(150_000) } else { None };
                        changed = true;
                    }
                    if let Some(mut tok_limit) = self.alert_config.token_limit_threshold
                        && ui
                            .add(
                                egui::DragValue::new(&mut tok_limit)
                                    .range(1_000..=10_000_000)
                                    .speed(1_000)
                                    .suffix(" tok"),
                            )
                            .changed()
                    {
                        self.alert_config.token_limit_threshold = Some(tok_limit);
                        self.alert_config.sanitize();
                        changed = true;
                    }
                });

                if ui
                    .checkbox(
                        &mut self.alert_config.compaction_alert,
                        "Compaction アラート",
                    )
                    .changed()
                {
                    changed = true;
                }

                if ui
                    .checkbox(
                        &mut self.alert_config.taskbar_flash,
                        "非フォーカス時にタスクバー点滅",
                    )
                    .changed()
                {
                    changed = true;
                }

                if self.autosave_suppressed {
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(
                            "未知の設定バージョンを検出したため自動保存を抑止中です",
                        )
                        .small()
                        .color(palette.warn),
                    );
                }
                if let Some(msg) = &self.config_status_message {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(msg).small().color(palette.warn));
                }
            });

        self.settings_open = open;
        if poll_changed {
            self.monitor
                .send(MonitorCommand::SetPollInterval(Duration::from_secs(
                    self.poll_interval_secs,
                )));
        }
        if changed {
            self.mark_config_dirty();
        }
    }

    fn render_top_bar(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        snap: &MonitorSnapshot,
        palette: &Palette,
    ) {
        egui::Panel::top("top_bar").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(&mut self.main_tab, MainTab::Realtime, "リアルタイム監視");
                ui.selectable_value(&mut self.main_tab, MainTab::UsagePhase2, "期間統計・棚卸し");

                ui.separator();

                let mut follow = snap.follow_latest;
                if ui.toggle_value(&mut follow, "最新追従").changed() {
                    self.monitor.send(MonitorCommand::SetFollowLatest(follow));
                }

                if ui.selectable_label(self.always_on_top, "最前面").clicked() {
                    self.toggle_always_on_top(ctx);
                }

                if ui.button("コンパクト").clicked() {
                    self.toggle_compact_mode(ctx);
                }

                if ui.button("更新").clicked() {
                    self.monitor.send(MonitorCommand::RefreshNow);
                }

                let pause_label = if snap.paused {
                    "再開"
                } else {
                    "一時停止"
                };
                if ui.selectable_label(snap.paused, pause_label).clicked() {
                    self.monitor.send(MonitorCommand::SetPaused(!snap.paused));
                }

                let theme_label = match self.theme_mode {
                    ThemeMode::Dark => "Light",
                    ThemeMode::Light => "Dark",
                };
                if ui.button(theme_label).clicked() {
                    self.toggle_theme(ctx);
                }

                if ui.selectable_label(self.settings_open, "設定").clicked() {
                    self.settings_open = !self.settings_open;
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(ts) = snap.last_updated_at {
                        let local_ts: DateTime<Local> = ts.with_timezone(&Local);
                        ui.label(
                            egui::RichText::new(local_ts.format("%H:%M:%S").to_string())
                                .monospace()
                                .color(palette.text_muted),
                        );
                    }
                    if snap.db_busy {
                        ui.label(
                            egui::RichText::new("DBロック中")
                                .color(palette.warn)
                                .strong(),
                        );
                    }
                    if let Some(msg) = &self.config_status_message {
                        ui.label(egui::RichText::new("設定注意").color(palette.warn).small())
                            .on_hover_text(msg);
                    }
                    if let Some(err) = &snap.last_error {
                        ui.label(egui::RichText::new(err).color(palette.danger).small());
                    }
                });
            });
            if let Some((msg, is_error, expires_at)) = self.export_notice.clone() {
                if expires_at > Instant::now() {
                    let mut dismiss = false;
                    ui.add_space(2.0);
                    ui.horizontal_wrapped(|ui| {
                        let color = if is_error { palette.danger } else { palette.ok };
                        ui.label(egui::RichText::new(&msg).small().color(color));
                        if ui.small_button("×").clicked() {
                            dismiss = true;
                        }
                    });
                    if dismiss {
                        self.export_notice = None;
                    }
                } else {
                    self.export_notice = None;
                }
            }
            ui.add_space(2.0);
        });
    }

    fn render_pin_button(&mut self, ui: &mut egui::Ui, session_id: &str, palette: &Palette) {
        let is_pinned = self.pinned_session_ids.iter().any(|id| id == session_id);
        let at_limit = !is_pinned && self.pinned_session_ids.len() >= MAX_PINNED_SESSIONS;
        let label = if is_pinned {
            egui::RichText::new("★").color(palette.warn)
        } else {
            egui::RichText::new("☆").color(palette.text_muted)
        };
        let mut resp = ui.add_enabled(!at_limit, egui::Button::new(label).small().frame(false));
        if at_limit {
            resp = resp.on_disabled_hover_text(format!(
                "ピン留め上限（{MAX_PINNED_SESSIONS}件）に達しています"
            ));
        } else {
            resp = resp.on_hover_text(if is_pinned {
                "ピン留め解除"
            } else {
                "ピン留め"
            });
        }
        if resp.clicked() {
            let _ = self.toggle_pin(session_id);
        }
    }

    fn render_sidebar_root_node(
        &mut self,
        ui: &mut egui::Ui,
        snap: &MonitorSnapshot,
        node: &agy_core::sessions::SessionTreeNode,
        q: &str,
        matching_children: &[&SessionSummary],
        palette: &Palette,
    ) {
        let root = &node.summary;
        let has_children = !matching_children.is_empty();
        let is_expanded = if !q.is_empty() && has_children {
            true
        } else {
            self.expanded_roots.contains(&root.conversation_id)
        };
        let is_selected = snap.selected_id.as_deref() == Some(&root.conversation_id);

        ui.horizontal(|ui| {
            if has_children {
                let arrow = if is_expanded { "▼" } else { "▶" };
                if ui.small_button(arrow).clicked() {
                    if is_expanded {
                        self.expanded_roots.remove(&root.conversation_id);
                    } else {
                        self.expanded_roots.insert(root.conversation_id.clone());
                    }
                }
            } else {
                ui.add_space(18.0);
            }

            self.render_pin_button(ui, &root.conversation_id, palette);

            let time_str = format_mtime_short(root.effective_mtime_ms);
            let sub_tag = if has_children {
                format!(" [{}]", matching_children.len())
            } else {
                String::new()
            };
            let short_model = format_model_short_label(&root.model_label);
            let proj_or_surface = if root.project_label.is_empty() {
                root.surface.label()
            } else {
                &root.project_label
            };

            let mut job = egui::text::LayoutJob::default();
            job.append(
                &truncate_ui(
                    &root.display_title,
                    if short_model.is_empty() { 30 } else { 22 },
                ),
                0.0,
                egui::TextFormat {
                    font_id: egui::FontId::proportional(13.0),
                    color: palette.text_primary,
                    ..Default::default()
                },
            );
            if !short_model.is_empty() {
                job.append(
                    &format!("  {short_model}"),
                    0.0,
                    egui::TextFormat {
                        font_id: egui::FontId::proportional(11.5),
                        color: palette.accent,
                        ..Default::default()
                    },
                );
            }
            if !sub_tag.is_empty() {
                job.append(
                    &sub_tag,
                    0.0,
                    egui::TextFormat {
                        font_id: egui::FontId::proportional(11.5),
                        color: palette.text_muted,
                        ..Default::default()
                    },
                );
            }
            job.append(
                &format!("\n{proj_or_surface} · {time_str}"),
                0.0,
                egui::TextFormat {
                    font_id: egui::FontId::proportional(11.5),
                    color: palette.text_muted,
                    ..Default::default()
                },
            );

            let mut resp = ui.selectable_label(is_selected, job);
            if !root.model_label.is_empty() {
                resp = resp.on_hover_text(format!(
                    "{}\nモデル: {}",
                    root.display_title, root.model_label
                ));
            } else {
                resp = resp.on_hover_text(&root.display_title);
            }
            if resp.clicked() {
                self.monitor.send(MonitorCommand::SetFollowLatest(false));
                self.monitor.send(MonitorCommand::SelectConversation(Some(
                    root.conversation_id.clone(),
                )));
            }
        });

        if is_expanded {
            for child in matching_children {
                self.render_sidebar_child_row(ui, snap, child, palette, 26.0);
            }
        }
    }

    fn render_sidebar_child_row(
        &mut self,
        ui: &mut egui::Ui,
        snap: &MonitorSnapshot,
        child: &SessionSummary,
        palette: &Palette,
        indent: f32,
    ) {
        let child_selected = snap.selected_id.as_deref() == Some(&child.conversation_id);
        ui.horizontal(|ui| {
            if indent > 0.0 {
                ui.add_space(indent);
            }
            self.render_pin_button(ui, &child.conversation_id, palette);

            let short_model = format_model_short_label(&child.model_label);
            let mut job = egui::text::LayoutJob::default();
            job.append(
                &format!(
                    "↳ {}",
                    truncate_ui(
                        &child.display_title,
                        if short_model.is_empty() { 24 } else { 18 }
                    )
                ),
                0.0,
                egui::TextFormat {
                    font_id: egui::FontId::proportional(12.5),
                    color: palette.text_primary,
                    ..Default::default()
                },
            );
            if !short_model.is_empty() {
                job.append(
                    &format!("  {short_model}"),
                    0.0,
                    egui::TextFormat {
                        font_id: egui::FontId::proportional(11.0),
                        color: palette.accent,
                        ..Default::default()
                    },
                );
            }
            job.append(
                &format!(" ({})", format_mtime_short(child.effective_mtime_ms)),
                0.0,
                egui::TextFormat {
                    font_id: egui::FontId::proportional(11.0),
                    color: palette.text_muted,
                    ..Default::default()
                },
            );

            let mut resp = ui.selectable_label(child_selected, job);
            if !child.model_label.is_empty() {
                resp = resp.on_hover_text(format!(
                    "{}\nモデル: {}",
                    child.display_title, child.model_label
                ));
            } else {
                resp = resp.on_hover_text(&child.display_title);
            }
            if resp.clicked() {
                self.monitor.send(MonitorCommand::SetFollowLatest(false));
                self.monitor.send(MonitorCommand::SelectConversation(Some(
                    child.conversation_id.clone(),
                )));
            }
        });
    }

    fn render_sidebar(&mut self, ui: &mut egui::Ui, snap: &MonitorSnapshot, palette: &Palette) {
        let resp = egui::Panel::left("session_sidebar")
            .resizable(true)
            .default_size(self.sidebar_width)
            .min_size(220.0)
            .max_size(460.0)
            .show(ui, |ui| {
                ui.add_space(4.0);

                // Clear stale project filter if that project disappeared on reload.
                if !self.project_filter.is_empty()
                    && !snap
                        .index
                        .projects
                        .iter()
                        .any(|p| p.key == self.project_filter)
                {
                    self.project_filter.clear();
                }

                // Project filter
                let selected_proj_label = if self.project_filter.is_empty() {
                    "すべて".to_string()
                } else {
                    snap.index
                        .projects
                        .iter()
                        .find(|p| p.key == self.project_filter)
                        .map(|p| p.label.clone())
                        .unwrap_or_else(|| "すべて".to_string())
                };
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("project_filter")
                        .width(ui.available_width())
                        .selected_text(selected_proj_label)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.project_filter, String::new(), "すべて");
                            for proj in &snap.index.projects {
                                ui.selectable_value(
                                    &mut self.project_filter,
                                    proj.key.clone(),
                                    &proj.label,
                                );
                            }
                        });
                });

                ui.add_space(4.0);

                // Surface filter toggles
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for surface in Surface::ALL {
                        let idx = surface_index(surface);
                        let active = self.surface_filter[idx];
                        if ui
                            .selectable_label(active, surface_display_label(surface))
                            .clicked()
                        {
                            self.surface_filter[idx] = !active;
                        }
                    }
                });

                ui.add_space(4.0);

                // Search input
                ui.horizontal(|ui| {
                    let query_empty = self.search_query.is_empty();
                    let desired_w = if query_empty {
                        ui.available_width()
                    } else {
                        (ui.available_width() - 26.0).max(80.0)
                    };
                    let edit = egui::TextEdit::singleline(&mut self.search_query)
                        .id_salt(SIDEBAR_SEARCH_ID)
                        .hint_text("タイトル・ID検索...")
                        .desired_width(desired_w);
                    let resp = ui.add(edit);
                    if self.focus_sidebar_search {
                        resp.request_focus();
                        self.focus_sidebar_search = false;
                    }
                    if !query_empty && ui.button("×").clicked() {
                        self.search_query.clear();
                    }
                });

                ui.separator();

                let q = self.search_query.trim().to_lowercase();
                let entries = self.collect_sidebar_entries(snap);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let any_shown = !entries.pinned.is_empty() || !entries.normal.is_empty();

                        if !entries.pinned.is_empty() {
                            ui.label(
                                egui::RichText::new(format!("ピン留め ({})", entries.pinned.len()))
                                    .small()
                                    .strong()
                                    .color(palette.warn),
                            );
                            for entry in entries.pinned {
                                match entry {
                                    SidebarPinnedEntry::Root(node, matching_children) => {
                                        self.render_sidebar_root_node(
                                            ui,
                                            snap,
                                            node,
                                            &q,
                                            &matching_children,
                                            palette,
                                        );
                                    }
                                    SidebarPinnedEntry::Standalone(summary) => {
                                        self.render_sidebar_child_row(
                                            ui, snap, summary, palette, 4.0,
                                        );
                                    }
                                }
                            }
                            ui.separator();
                        }

                        for (node, matching_children) in entries.normal {
                            self.render_sidebar_root_node(
                                ui,
                                snap,
                                node,
                                &q,
                                &matching_children,
                                palette,
                            );
                        }

                        if !any_shown {
                            ui.add_space(12.0);
                            ui.label(
                                egui::RichText::new("一致するセッションがありません")
                                    .color(palette.text_muted),
                            );
                        }
                    });
            });
        let actual_width = sanitize_sidebar_width(resp.response.rect.width());
        if (actual_width - self.sidebar_width).abs() > 1.0 {
            self.sidebar_width = actual_width;
            self.mark_config_dirty();
        }
    }

    fn render_main_pane(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        snap: &MonitorSnapshot,
        palette: &Palette,
        alert_eval: Option<AlertEvaluation>,
    ) {
        egui::CentralPanel::default().show(ui, |ui| {
            let Some(analysis) = snap.analysis.as_ref() else {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        egui::RichText::new("セッションが選択されていません")
                            .color(palette.text_muted),
                    );
                });
                return;
            };

            let summary = snap.index.by_id.get(&analysis.conversation_id);
            let title = summary
                .map(|s| s.display_title.as_str())
                .unwrap_or(&analysis.conversation_id);

            let avail_w = ui.available_width();
            let avail_h = ui.available_height();
            let side_by_side = avail_w >= 540.0;
            let plot_h = if avail_h >= 760.0 {
                185.0
            } else if avail_h >= 620.0 {
                150.0
            } else {
                125.0
            };

            let render_monitor_section = |ui: &mut egui::Ui, app: &mut Self| {
                app.render_session_header(ctx, ui, title, summary, analysis, palette, alert_eval);
                ui.add_space(8.0);
                app.render_kpi_cards(ui, analysis, palette);
                ui.add_space(8.0);
                Self::render_buckets_bar(ui, analysis, palette);
                ui.add_space(10.0);
                Self::render_plots(ui, analysis, palette, plot_h);
            };

            // Keep the monitor section fixed at the top while scrolling STEP details below.
            // On narrow panes or short windows, bound the upper monitor height so the bottom detail tabs
            // (including step filters and optional step preview) stay visible.
            let has_open_step_preview = self.detail_tab == DetailTab::Steps
                && self.step_preview_open
                && self
                    .selected_step
                    .as_ref()
                    .is_some_and(|(cid, _)| cid == &analysis.conversation_id);
            let reserved_detail_h = if avail_h < 320.0 {
                avail_h * 0.48
            } else if has_open_step_preview {
                (avail_h * 0.49).clamp(280.0, 360.0)
            } else {
                (avail_h * 0.38).clamp(210.0, 280.0)
            };
            let max_monitor_h = (avail_h - reserved_detail_h).max(160.0);
            if !side_by_side || avail_h < 680.0 {
                egui::ScrollArea::vertical()
                    .id_salt("monitor_upper_scroll")
                    .auto_shrink([false, true])
                    .max_height(max_monitor_h)
                    .show(ui, |ui| {
                        render_monitor_section(ui, self);
                    });
            } else {
                render_monitor_section(ui, self);
            }

            ui.add_space(8.0);
            ui.separator();
            self.render_bottom_details(ui, snap, analysis, palette);
        });
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "GUI 描画ヘルパーの引数構造体化は別 PR で対応する"
    )]
    fn render_session_header(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        title: &str,
        summary: Option<&SessionSummary>,
        analysis: &ConversationAnalysis,
        palette: &Palette,
        alert_eval: Option<AlertEvaluation>,
    ) {
        ui.horizontal_wrapped(|ui| {
            ui.heading(title);
            ui.add_space(4.0);

            egui::Frame::new()
                .fill(palette.bg_subtle)
                .stroke(egui::Stroke::new(1.0, palette.border))
                .corner_radius(4.0)
                .inner_margin(egui::Margin::symmetric(6, 2))
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&analysis.model.model_label)
                                .color(palette.accent)
                                .strong(),
                        )
                        .extend(),
                    );
                });

            if let Some(raw_id) = analysis.model.raw_model_id {
                let badge_resp = egui::Frame::new()
                    .fill(palette.bg_subtle)
                    .stroke(egui::Stroke::new(1.0, palette.warn))
                    .corner_radius(4.0)
                    .inner_margin(egui::Margin::symmetric(6, 2))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(format!("未登録 ID: {raw_id}"))
                                .small()
                                .color(palette.warn)
                                .strong(),
                        );
                    })
                    .response;
                let mut tooltip =
                    format!("DB から未登録のモデル数値 ID ({raw_id}) を検出しました。");
                if !analysis.model.model_id.is_empty() {
                    tooltip.push_str("\n表示中のモデル名は設定ファイル由来の代替値です。");
                }
                if let Some(raw_slug) = analysis.model.raw_model_slug.as_deref()
                    && !raw_slug.is_empty()
                {
                    use std::fmt::Write;
                    let _ = write!(tooltip, "\n生 slug: {raw_slug}");
                }
                tooltip.push_str("\nmodels.rs の lookup_model_id への登録候補です。");
                badge_resp.on_hover_text(tooltip);
            }

            ui.add_space(4.0);

            let copied_active = self.copied_until.is_some_and(|t| t > Instant::now());
            let copy_lbl = if copied_active {
                "コピー済"
            } else {
                "IDコピー"
            };
            if ui.small_button(copy_lbl).clicked() {
                ctx.copy_text(analysis.conversation_id.clone());
                self.copied_until = Some(Instant::now() + Duration::from_secs(2));
                ctx.request_repaint_after(Duration::from_secs(2));
            }

            if ui
                .small_button("MDコピー")
                .on_hover_text("セッション診断サマリーを Markdown 形式でコピー")
                .clicked()
            {
                let md = format_session_summary_markdown(analysis, summary);
                ctx.copy_text(md);
                self.set_export_notice(
                    ctx,
                    "診断サマリー (Markdown) をクリップボードへコピーしました".to_string(),
                    false,
                );
            }
            if ui
                .small_button("MD保存")
                .on_hover_text("セッション診断サマリーを Markdown ファイルへ保存")
                .clicked()
            {
                let md = format_session_summary_markdown(analysis, summary);
                let stem = format!("session_{}", short_id(&analysis.conversation_id));
                self.save_export(ctx, &stem, "md", &md);
            }
            if ui
                .small_button("JSONコピー")
                .on_hover_text("セッション診断サマリーを JSON 形式でコピー")
                .clicked()
            {
                match format_session_summary_json(analysis, summary) {
                    Ok(json) => {
                        ctx.copy_text(json);
                        self.set_export_notice(
                            ctx,
                            "診断サマリー (JSON) をクリップボードへコピーしました".to_string(),
                            false,
                        );
                    }
                    Err(err) => {
                        self.set_export_notice(ctx, err.to_string(), true);
                    }
                }
            }
            if ui
                .small_button("JSON保存")
                .on_hover_text("セッション診断サマリーを JSON ファイルへ保存")
                .clicked()
            {
                match format_session_summary_json(analysis, summary) {
                    Ok(json) => {
                        let stem = format!("session_{}", short_id(&analysis.conversation_id));
                        self.save_export(ctx, &stem, "json", &json);
                    }
                    Err(err) => {
                        self.set_export_notice(ctx, err.to_string(), true);
                    }
                }
            }

            let badge_text = if analysis.exact { "実測" } else { "推定" };
            let badge_color = if analysis.exact {
                palette.ok
            } else {
                palette.warn
            };
            ui.label(
                egui::RichText::new(format!("[{badge_text}]"))
                    .color(badge_color)
                    .strong(),
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "上限 {} ({})",
                        format_tokens(analysis.context_limit),
                        analysis.model.limit_source
                    ))
                    .color(palette.text_muted),
                );
                if let Some(s) = summary
                    && !s.project_label.is_empty()
                {
                    ui.label(
                        egui::RichText::new(format!("{} |", s.project_label)).color(palette.accent),
                    );
                }
            });
        });

        if let Some(eval) = alert_eval
            && (eval.banner_level != AlertLevel::None || eval.compaction_notice_count.is_some())
        {
            ui.add_space(4.0);
            let banner_color = if eval.banner_level == AlertLevel::Danger {
                palette.danger
            } else {
                palette.warn
            };
            let mut parts: Vec<String> = Vec::new();
            match eval.banner_level {
                AlertLevel::Danger => {
                    if eval.token_limit_exceeded
                        && let Some(lim) = self.alert_config.token_limit_threshold
                    {
                        parts.push(format!(
                            "危険: トークン上限超過 ({} / {})",
                            format_tokens(analysis.used_tokens),
                            format_tokens(lim)
                        ));
                    } else {
                        parts.push(format!(
                            "危険: コンテキスト使用率 {:.1}% (しきい値 {:.0}%)",
                            analysis.used_percent, self.alert_config.danger_percent
                        ));
                    }
                }
                AlertLevel::Warning => {
                    parts.push(format!(
                        "警告: コンテキスト使用率 {:.1}% (しきい値 {:.0}%)",
                        analysis.used_percent, self.alert_config.warn_percent
                    ));
                }
                AlertLevel::None => {}
            }
            if let Some(count) = eval.compaction_notice_count {
                parts.push(format!("Compaction 発生 ({count}回)"));
            }
            egui::Frame::new()
                .fill(palette.bg_card)
                .stroke(egui::Stroke::new(1.5, banner_color))
                .corner_radius(4.0)
                .inner_margin(egui::Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(parts.join("  |  "))
                                .color(banner_color)
                                .strong(),
                        );
                        if eval.compaction_notice_count.is_some() {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("閉じる").clicked()
                                        && let Some(st) =
                                            self.alert_states.get_mut(&analysis.conversation_id)
                                    {
                                        st.compaction_alert_count = None;
                                    }
                                },
                            );
                        }
                    });
                });
        }
    }

    fn render_kpi_cards(
        &self,
        ui: &mut egui::Ui,
        analysis: &ConversationAnalysis,
        palette: &Palette,
    ) {
        let avail = ui.available_width();
        let spacing = 8.0;
        let cols = if avail >= 580.0 { 4 } else { 2 };
        let card_w = ((avail - spacing * (cols as f32 - 1.0)) / cols as f32).max(120.0);

        let render_card_1 = |ui: &mut egui::Ui| {
            kpi_frame(ui, card_w, palette, |ui| {
                ui.label(
                    egui::RichText::new("コンテキスト使用率")
                        .small()
                        .color(palette.text_muted),
                );
                let col = palette.usage_color_with_thresholds(
                    analysis.used_percent,
                    self.alert_config.warn_percent,
                    self.alert_config.danger_percent,
                );
                ui.label(
                    egui::RichText::new(format!("{:.1}%", analysis.used_percent))
                        .size(22.0)
                        .strong()
                        .color(col),
                );
                draw_threshold_bar(
                    ui,
                    analysis.used_percent,
                    self.alert_config.warn_percent,
                    self.alert_config.danger_percent,
                    palette,
                    10.0,
                );
                ui.label(
                    egui::RichText::new(format!(
                        "{} / {}",
                        format_tokens(analysis.used_tokens),
                        format_tokens(analysis.context_limit)
                    ))
                    .small()
                    .color(palette.text_muted),
                );
            });
        };

        let render_card_2 = |ui: &mut egui::Ui| {
            kpi_frame(ui, card_w, palette, |ui| {
                ui.label(
                    egui::RichText::new("直近キャッシュ率")
                        .small()
                        .color(palette.text_muted),
                );
                ui.label(
                    egui::RichText::new(format!("{:.1}%", analysis.cache.cache_hit_ratio))
                        .size(22.0)
                        .strong()
                        .color(palette.cache_line),
                );
                ui.add_space(10.0);
                let elapsed = format_elapsed_since(analysis.last_step_at.as_deref(), Utc::now());
                ui.label(
                    egui::RichText::new(format!(
                        "{} / {} | 最終 {}",
                        format_tokens(analysis.cache.cached_tokens),
                        format_tokens(analysis.cache.last_prompt_tokens),
                        elapsed
                    ))
                    .small()
                    .color(palette.text_muted),
                );
            });
        };

        let render_card_3 = |ui: &mut egui::Ui| {
            kpi_frame(ui, card_w, palette, |ui| {
                ui.label(
                    egui::RichText::new("累計キャッシュ率")
                        .small()
                        .color(palette.text_muted),
                );
                ui.label(
                    egui::RichText::new(format!("{:.1}%", analysis.cache.session_cache_hit_ratio))
                        .size(22.0)
                        .strong()
                        .color(palette.accent),
                );
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new(format!(
                        "{} / {}",
                        format_tokens(analysis.cache.cumulative_cached_tokens),
                        format_tokens(analysis.cache.cumulative_input_tokens)
                    ))
                    .small()
                    .color(palette.text_muted),
                );
            });
        };

        let render_card_4 = |ui: &mut egui::Ui| {
            kpi_frame(ui, card_w, palette, |ui| {
                ui.label(
                    egui::RichText::new("コンパクション")
                        .small()
                        .color(palette.text_muted),
                );
                ui.label(
                    egui::RichText::new(format!("{} 回", analysis.compactions.len()))
                        .size(22.0)
                        .strong()
                        .color(palette.text_primary),
                );
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new(format!(
                        "削減 {}",
                        format_tokens(analysis.total_saved_tokens)
                    ))
                    .small()
                    .color(palette.text_muted),
                );
            });
        };

        if cols == 4 {
            ui.horizontal(|ui| {
                render_card_1(ui);
                render_card_2(ui);
                render_card_3(ui);
                render_card_4(ui);
            });
        } else {
            ui.horizontal(|ui| {
                render_card_1(ui);
                render_card_2(ui);
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                render_card_3(ui);
                render_card_4(ui);
            });
        }
    }

    fn render_buckets_bar(ui: &mut egui::Ui, analysis: &ConversationAnalysis, palette: &Palette) {
        let b = &analysis.buckets;
        let custom_total = b
            .customization_breakdown
            .as_ref()
            .map(|c| {
                c.mcp_tools + c.mcp_instructions + c.rules_files + c.skills_index + c.custom_agents
            })
            .unwrap_or(0);
        let sys_total = b.system_tools + b.system_prompt + b.system_messages;
        let segments: [(&str, u64, egui::Color32); 9] = [
            ("ユーザー", b.user_messages, palette.bucket_user),
            ("応答", b.agent_replies, palette.bucket_reply),
            ("思考", b.agent_thinking, palette.bucket_thinking),
            ("ツール引数", b.tool_call_args, palette.bucket_tool_args),
            ("ツール出力", b.tool_call_outputs, palette.bucket_tool_out),
            ("カスタマイズ", custom_total, palette.accent),
            ("システム", sys_total, palette.bucket_system),
            (
                "圧縮バッファ",
                b.checkpoint_buffer,
                palette.bucket_checkpoint,
            ),
            ("空き", b.free_space, palette.bucket_free),
        ];

        let total = analysis.context_limit.max(analysis.used_tokens).max(1);

        egui::Frame::group(ui.style())
            .fill(palette.bg_card)
            .stroke(egui::Stroke::new(1.0, palette.border))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let bar_w = ui.available_width();
                let bar_h = 16.0;
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(bar_w, bar_h), egui::Sense::hover());
                let painter = ui.painter_at(rect);
                let mut x = rect.left();
                for (idx, (_, val, color)) in segments.iter().enumerate() {
                    if *val == 0 {
                        continue;
                    }
                    let remain = (rect.right() - x).max(0.0);
                    let w = if idx == segments.len() - 1 {
                        remain
                    } else {
                        (((*val as f64 / total as f64) * f64::from(bar_w)) as f32)
                            .max(1.0)
                            .min(remain)
                    };
                    let seg_rect =
                        egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(w, bar_h));
                    painter.rect_filled(seg_rect, 0.0, *color);
                    x += w;
                }

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    for (name, val, color) in segments {
                        if val == 0 && name != "空き" {
                            continue;
                        }
                        let (dot, _) =
                            ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                        ui.painter().rect_filled(dot, 2.0, color);
                        ui.label(
                            egui::RichText::new(format!("{name} {}", format_tokens(val)))
                                .small()
                                .color(palette.text_muted),
                        );
                        ui.add_space(6.0);
                    }
                });
            });
    }

    fn render_plots(
        ui: &mut egui::Ui,
        analysis: &ConversationAnalysis,
        palette: &Palette,
        plot_h: f32,
    ) {
        let avail = ui.available_width();
        let side_by_side = avail >= 540.0;
        let plot_w = if side_by_side {
            ((avail - 10.0) / 2.0).max(240.0)
        } else {
            avail.max(200.0)
        };

        let render_ctx_plot = |ui: &mut egui::Ui| {
            ui.vertical(|ui| {
                ui.set_width(plot_w);
                ui.label(egui::RichText::new("コンテキスト推移").strong());
                let raw_pts: Vec<[f64; 2]> = analysis
                    .turns_history
                    .iter()
                    .enumerate()
                    .map(|(idx, t)| [idx as f64 + 1.0, t.prompt_tokens as f64])
                    .collect();

                Plot::new("ctx_history_plot")
                    .height(plot_h)
                    .width(plot_w)
                    .allow_scroll(false)
                    .allow_zoom(false)
                    .allow_drag(false)
                    .include_y(0.0)
                    .include_y(analysis.context_limit as f64 * 1.05)
                    .legend(Legend::default().position(Corner::LeftTop))
                    .show(ui, |plot_ui| {
                        plot_ui.line(
                            Line::new("コンテキスト量", PlotPoints::from(raw_pts.clone()))
                                .color(palette.accent)
                                .width(2.0),
                        );
                        if !raw_pts.is_empty() {
                            plot_ui.points(
                                Points::new("", PlotPoints::from(raw_pts))
                                    .color(palette.accent)
                                    .radius(3.0),
                            );
                        }
                        plot_ui.hline(
                            HLine::new("上限", analysis.context_limit as f64).color(palette.danger),
                        );
                        let mut legend_emitted = false;
                        for (idx, t) in analysis.turns_history.iter().enumerate() {
                            if t.compacted {
                                let name = if legend_emitted { "" } else { "圧縮" };
                                legend_emitted = true;
                                plot_ui
                                    .vline(VLine::new(name, idx as f64 + 1.0).color(palette.warn));
                            }
                        }
                    });
            });
        };

        let render_cache_plot = |ui: &mut egui::Ui| {
            ui.vertical(|ui| {
                ui.set_width(plot_w);
                ui.label(egui::RichText::new("キャッシュ率推移 (%)").strong());
                let raw_cache_pts: Vec<[f64; 2]> = analysis
                    .turns_history
                    .iter()
                    .enumerate()
                    .map(|(idx, t)| [idx as f64 + 1.0, t.cache_hit_percent()])
                    .collect();

                Plot::new("cache_history_plot")
                    .height(plot_h)
                    .width(plot_w)
                    .allow_scroll(false)
                    .allow_zoom(false)
                    .allow_drag(false)
                    .include_y(0.0)
                    .include_y(100.0)
                    .legend(Legend::default().position(Corner::LeftBottom))
                    .show(ui, |plot_ui| {
                        plot_ui.line(
                            Line::new("キャッシュ率 %", PlotPoints::from(raw_cache_pts.clone()))
                                .color(palette.cache_line)
                                .width(2.0),
                        );
                        if !raw_cache_pts.is_empty() {
                            plot_ui.points(
                                Points::new("", PlotPoints::from(raw_cache_pts))
                                    .color(palette.cache_line)
                                    .radius(3.0),
                            );
                        }
                    });
            });
        };

        if side_by_side {
            ui.horizontal(|ui| {
                render_ctx_plot(ui);
                render_cache_plot(ui);
            });
        } else {
            render_ctx_plot(ui);
            ui.add_space(8.0);
            render_cache_plot(ui);
        }
    }

    fn render_bottom_details(
        &mut self,
        ui: &mut egui::Ui,
        snap: &MonitorSnapshot,
        analysis: &ConversationAnalysis,
        palette: &Palette,
    ) {
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(
                &mut self.detail_tab,
                DetailTab::Steps,
                format!("ステップ明細 ({})", analysis.step_summaries.len()),
            );
            ui.selectable_value(
                &mut self.detail_tab,
                DetailTab::HeavyTools,
                format!("重いツール Top 15 ({})", analysis.total_tool_calls),
            );
            ui.selectable_value(
                &mut self.detail_tab,
                DetailTab::Subagents,
                format!("サブエージェント ({})", analysis.spawned_subagents.len()),
            );
            if self.detail_tab == DetailTab::Steps {
                ui.separator();
                let r1 = ui.selectable_value(&mut self.steps_newest_first, true, "最新順");
                let r2 = ui.selectable_value(&mut self.steps_newest_first, false, "昇順");
                if r1.changed() || r2.changed() {
                    self.mark_config_dirty();
                }
                let total_steps = analysis.step_summaries.len();
                let filter_active = self.step_type_filter != StepTypeFilter::All
                    || !self.step_search_query.trim().is_empty();
                if total_steps > 200 && !filter_active {
                    let cap_note = if self.steps_newest_first {
                        format!("表示: 最新 200 / {total_steps} 件")
                    } else {
                        format!("表示: 先頭 200 / {total_steps} 件")
                    };
                    ui.label(
                        egui::RichText::new(cap_note)
                            .small()
                            .color(palette.text_muted),
                    );
                }
            }
        });
        ui.separator();

        match self.detail_tab {
            DetailTab::Steps => {
                if analysis.step_summaries.is_empty() {
                    ui.label(
                        egui::RichText::new("ステップ記録はありません").color(palette.text_muted),
                    );
                } else {
                    let cache_drops = detect_cache_hit_drops(&analysis.step_summaries);

                    // Step type filter & keyword search bar
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        for opt in StepTypeFilter::ALL_OPTIONS {
                            ui.selectable_value(&mut self.step_type_filter, opt, opt.label());
                        }
                        ui.separator();
                        let search_w = ui.available_width().clamp(90.0, 160.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.step_search_query)
                                .id_salt("step_search_input")
                                .hint_text("ステップ検索...")
                                .desired_width(search_w),
                        );
                        if !self.step_search_query.is_empty() && ui.small_button("×").clicked() {
                            self.step_search_query.clear();
                        }
                    });
                    ui.add_space(4.0);

                    let q_lower = self.step_search_query.trim().to_lowercase();
                    let filtered_rows: Vec<(usize, &StepSummary)> = if self.steps_newest_first {
                        analysis
                            .step_summaries
                            .iter()
                            .enumerate()
                            .rev()
                            .filter(|(_, st)| {
                                self.step_type_filter.matches(st)
                                    && step_matches_query(st, &q_lower)
                            })
                            .collect()
                    } else {
                        analysis
                            .step_summaries
                            .iter()
                            .enumerate()
                            .filter(|(_, st)| {
                                self.step_type_filter.matches(st)
                                    && step_matches_query(st, &q_lower)
                            })
                            .collect()
                    };

                    let filtered_active =
                        self.step_type_filter != StepTypeFilter::All || !q_lower.is_empty();
                    if filtered_active {
                        let filter_note = if filtered_rows.len() > 200 {
                            let cap_kind = if self.steps_newest_first {
                                "最新 200 件表示"
                            } else {
                                "先頭 200 件表示"
                            };
                            format!(
                                "絞り込み結果: {} / {} 件（{cap_kind}）",
                                filtered_rows.len(),
                                analysis.step_summaries.len()
                            )
                        } else {
                            format!(
                                "絞り込み結果: {} / {} 件",
                                filtered_rows.len(),
                                analysis.step_summaries.len()
                            )
                        };
                        ui.label(
                            egui::RichText::new(filter_note)
                                .small()
                                .color(palette.text_muted),
                        );
                    }

                    // Resolve currently selected step (if belonging to this conversation)
                    let selected_entry: Option<(usize, &StepSummary)> = self
                        .selected_step
                        .as_ref()
                        .filter(|(cid, _)| cid == &analysis.conversation_id)
                        .and_then(|(_, sidx)| {
                            analysis
                                .step_summaries
                                .iter()
                                .enumerate()
                                .find(|(_, st)| st.step_index == *sidx)
                        });

                    if filtered_rows.is_empty() {
                        ui.label(
                            egui::RichText::new("条件に一致するステップがありません")
                                .color(palette.text_muted),
                        );
                    } else {
                        let avail_h = ui.available_height();
                        let preview_reserve = if selected_entry.is_some() {
                            if self.step_preview_open {
                                (avail_h * 0.46).clamp(108.0, 160.0)
                            } else {
                                28.0
                            }
                        } else {
                            0.0
                        };
                        let table_max_h = (avail_h - preview_reserve).max(84.0);

                        let mut clicked_step_idx: Option<u64> = None;
                        let mut scroll = egui::ScrollArea::both()
                            .id_salt("steps_table_scroll")
                            .auto_shrink([false, false]);
                        if selected_entry.is_some() {
                            scroll = scroll.max_height(table_max_h);
                        }
                        scroll.show(ui, |ui| {
                            egui::Grid::new("steps_table")
                                .striped(true)
                                .num_columns(10)
                                .spacing([10.0, 4.0])
                                .show(ui, |ui| {
                                    ui.strong("Step#");
                                    ui.strong("種別");
                                    ui.strong("時刻");
                                    ui.strong("Prompt");
                                    ui.strong("Cached");
                                    ui.strong("Uncached");
                                    ui.strong("Hit%");
                                    ui.strong("Output");
                                    ui.strong("Compaction");
                                    ui.strong("概要");
                                    ui.end_row();

                                    for (orig_idx, st) in filtered_rows.into_iter().take(200) {
                                        let is_drop =
                                            cache_drops.get(orig_idx).copied().unwrap_or(false);
                                        let is_selected = selected_entry
                                            .is_some_and(|(_, sel)| sel.step_index == st.step_index);

                                        if ui
                                            .selectable_label(
                                                is_selected,
                                                egui::RichText::new(st.step_index.to_string())
                                                    .monospace(),
                                            )
                                            .clicked()
                                        {
                                            clicked_step_idx = Some(st.step_index);
                                        }
                                        ui.label(&st.step_type);
                                        ui.monospace(format_step_time(st.created_at.as_deref()));
                                        ui.monospace(format_tokens(st.prompt_tokens));
                                        ui.monospace(format_tokens(st.cached_tokens));
                                        ui.monospace(format_tokens(st.uncached_tokens));
                                        if st.prompt_tokens > 0 {
                                            let hit_text = format!("{:.1}%", st.cache_hit_percent());
                                            if is_drop {
                                                ui.label(
                                                    egui::RichText::new(hit_text)
                                                        .monospace()
                                                        .strong()
                                                        .color(palette.warn),
                                                )
                                                .on_hover_text(
                                                    "直前の計測ステップからキャッシュ率が 20 ポイント以上低下しました",
                                                );
                                            } else {
                                                ui.monospace(hit_text);
                                            }
                                        } else {
                                            ui.monospace("-");
                                        }
                                        ui.monospace(format_tokens(st.output_tokens));
                                        if st.compacted {
                                            ui.label(
                                                egui::RichText::new("圧縮")
                                                    .strong()
                                                    .color(palette.warn),
                                            );
                                        } else {
                                            ui.label(
                                                egui::RichText::new("-").color(palette.text_muted),
                                            );
                                        }
                                        if ui
                                            .add(
                                                egui::Label::new(
                                                    egui::RichText::new(truncate_ui(
                                                        &st.summary,
                                                        120,
                                                    ))
                                                    .color(if is_selected {
                                                        palette.text_primary
                                                    } else {
                                                        palette.text_muted
                                                    }),
                                                )
                                                .sense(egui::Sense::click()),
                                            )
                                            .clicked()
                                        {
                                            clicked_step_idx = Some(st.step_index);
                                        }
                                        ui.end_row();
                                    }
                                });
                        });

                        if let Some(sidx) = clicked_step_idx {
                            let key = (analysis.conversation_id.clone(), sidx);
                            if self.selected_step.as_ref() == Some(&key) {
                                self.selected_step = None;
                            } else {
                                self.selected_step = Some(key);
                                self.step_preview_open = true;
                            }
                        }
                    }

                    // Collapsible step detail preview
                    if let Some((orig_idx, st)) = self
                        .selected_step
                        .as_ref()
                        .filter(|(cid, _)| cid == &analysis.conversation_id)
                        .and_then(|(_, sidx)| {
                            analysis
                                .step_summaries
                                .iter()
                                .enumerate()
                                .find(|(_, st)| st.step_index == *sidx)
                        })
                    {
                        let is_drop = cache_drops.get(orig_idx).copied().unwrap_or(false);
                        ui.add_space(4.0);
                        egui::Frame::group(ui.style())
                            .fill(palette.bg_card)
                            .stroke(egui::Stroke::new(1.0, palette.border))
                            .inner_margin(egui::Margin::symmetric(8, 6))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let arrow = if self.step_preview_open { "▼" } else { "▶" };
                                    if ui
                                        .small_button(format!(
                                            "{arrow} Step #{} 詳細プレビュー ({})",
                                            st.step_index, st.step_type
                                        ))
                                        .clicked()
                                    {
                                        self.step_preview_open = !self.step_preview_open;
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.small_button("×").on_hover_text("選択解除").clicked()
                                            {
                                                self.selected_step = None;
                                            }
                                        },
                                    );
                                });

                                if self.step_preview_open {
                                    let preview_body_max_h =
                                        ui.available_height().clamp(64.0, 120.0);
                                    egui::ScrollArea::vertical()
                                        .id_salt("step_preview_scroll")
                                        .auto_shrink([false, true])
                                        .max_height(preview_body_max_h)
                                        .show(ui, |ui| {
                                            let full_text = if st.summary.is_empty() {
                                                "（概要なし）"
                                            } else {
                                                st.summary.as_str()
                                            };
                                            ui.label(
                                                egui::RichText::new(full_text)
                                                    .color(palette.text_primary),
                                            );
                                            ui.add_space(3.0);
                                            ui.horizontal_wrapped(|ui| {
                                                let time_disp =
                                                    format_step_time(st.created_at.as_deref());
                                                let mut time_resp = ui.label(
                                                    egui::RichText::new(format!("時刻: {time_disp}"))
                                                        .small()
                                                        .color(palette.text_muted),
                                                );
                                                if let Some(raw) = st.created_at.as_deref() {
                                                    time_resp = time_resp.on_hover_text(raw);
                                                }
                                                let _ = time_resp;
                                                ui.separator();
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "Prompt: {} / Cached: {} / Uncached: {} / Output: {}",
                                                        format_tokens(st.prompt_tokens),
                                                        format_tokens(st.cached_tokens),
                                                        format_tokens(st.uncached_tokens),
                                                        format_tokens(st.output_tokens),
                                                    ))
                                                    .small()
                                                    .monospace(),
                                                );
                                                ui.separator();
                                                let hit_str = if st.prompt_tokens > 0 {
                                                    format!("Hit%: {:.1}%", st.cache_hit_percent())
                                                } else {
                                                    "Hit%: -".to_string()
                                                };
                                                let mut hit_rt =
                                                    egui::RichText::new(hit_str).small().monospace();
                                                if is_drop {
                                                    hit_rt = hit_rt.strong().color(palette.warn);
                                                }
                                                ui.label(hit_rt);
                                                if st.compacted {
                                                    ui.separator();
                                                    ui.label(
                                                        egui::RichText::new("Compaction: 圧縮")
                                                            .small()
                                                            .strong()
                                                            .color(palette.warn),
                                                    );
                                                }
                                            });
                                        });
                                }
                            });
                    }
                }
            }
            DetailTab::HeavyTools => {
                if analysis.heavy_tool_calls.is_empty() {
                    ui.label(
                        egui::RichText::new("ツール呼び出し記録はありません")
                            .color(palette.text_muted),
                    );
                } else {
                    egui::ScrollArea::both()
                        .id_salt("heavy_tools_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Grid::new("heavy_tools_table")
                                .striped(true)
                                .num_columns(5)
                                .spacing([12.0, 4.0])
                                .show(ui, |ui| {
                                    ui.strong("#");
                                    ui.strong("ステップ");
                                    ui.strong("ツール");
                                    ui.strong("推定トークン");
                                    ui.strong("対象パス");
                                    ui.end_row();

                                    for (idx, tc) in analysis.heavy_tool_calls.iter().enumerate() {
                                        ui.monospace((idx + 1).to_string());
                                        ui.monospace(tc.step_index.to_string());
                                        ui.label(&tc.label);
                                        ui.monospace(format_tokens(tc.tokens));
                                        ui.label(
                                            egui::RichText::new(
                                                tc.target_path.as_deref().unwrap_or("-"),
                                            )
                                            .color(palette.text_muted),
                                        );
                                        ui.end_row();
                                    }
                                });
                        });
                }
            }
            DetailTab::Subagents => {
                if analysis.spawned_subagents.is_empty() {
                    ui.label(
                        egui::RichText::new("サブエージェント起動記録はありません")
                            .color(palette.text_muted),
                    );
                } else {
                    egui::ScrollArea::both()
                        .id_salt("subagents_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Grid::new("subagents_table")
                                .striped(true)
                                .num_columns(5)
                                .spacing([12.0, 4.0])
                                .show(ui, |ui| {
                                    ui.strong("種別");
                                    ui.strong("ロール");
                                    ui.strong("モデル");
                                    ui.strong("起動ステップ");
                                    ui.strong("子セッション ID");
                                    ui.end_row();

                                    for sa in &analysis.spawned_subagents {
                                        ui.label(if sa.type_name.is_empty() {
                                            "-"
                                        } else {
                                            &sa.type_name
                                        });
                                        ui.label(if sa.role.is_empty() { "-" } else { &sa.role });
                                        ui.label(if sa.model.is_empty() { "-" } else { &sa.model });
                                        ui.monospace(sa.step_index.to_string());
                                        match sa.conversation_id.as_deref() {
                                            Some(cid) if snap.index.by_id.contains_key(cid) => {
                                                if ui
                                                    .link(egui::RichText::new(cid).monospace())
                                                    .on_hover_text("クリックして子セッションへ移動")
                                                    .clicked()
                                                {
                                                    self.monitor.send(
                                                        MonitorCommand::SelectConversation(Some(
                                                            cid.to_string(),
                                                        )),
                                                    );
                                                }
                                            }
                                            Some(cid) => {
                                                ui.label(
                                                    egui::RichText::new(cid)
                                                        .monospace()
                                                        .color(palette.text_muted),
                                                );
                                            }
                                            None => {
                                                ui.label(
                                                    egui::RichText::new("-")
                                                        .color(palette.text_muted),
                                                );
                                            }
                                        }
                                        ui.end_row();
                                    }
                                });
                        });
                }
            }
        }
    }

    fn render_compact_hud(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        snap: &MonitorSnapshot,
        palette: &Palette,
        alert_eval: Option<AlertEvaluation>,
    ) {
        let alert_stroke_color = alert_eval.and_then(|eval| match eval.banner_level {
            AlertLevel::Danger => Some(palette.danger),
            AlertLevel::Warning => Some(palette.warn),
            AlertLevel::None if eval.compaction_notice_count.is_some() => Some(palette.warn),
            AlertLevel::None => None,
        });
        let mut frame = egui::Frame::central_panel(ui.style());
        if let Some(stroke_col) = alert_stroke_color {
            frame = frame.stroke(egui::Stroke::new(2.0, stroke_col));
        }
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            let summary = snap
                .selected_id
                .as_ref()
                .and_then(|id| snap.index.by_id.get(id));
            let title = summary
                .map(|s| s.display_title.as_str())
                .or(snap.selected_id.as_deref())
                .unwrap_or("待機中");

            // Row 1: Title / Model / Always on Top / Normal mode
            // Right-side controls are placed via Sides::shrink_left so long titles never push buttons off-screen.
            egui::Sides::new().shrink_left().show(
                ui,
                |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(title).strong()).truncate());
                    if let Some(a) = &snap.analysis {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&a.model.model_label)
                                    .small()
                                    .color(palette.accent),
                            )
                            .truncate(),
                        );
                    }
                },
                |ui| {
                    if ui.small_button("通常").clicked() {
                        self.toggle_compact_mode(ctx);
                    }
                    if ui.selectable_label(self.always_on_top, "最前面").clicked() {
                        self.toggle_always_on_top(ctx);
                    }
                },
            );

            ui.add_space(6.0);

            // Row 2: Context usage bar + token counts + compact alert badge
            if let Some(a) = &snap.analysis {
                draw_threshold_bar(
                    ui,
                    a.used_percent,
                    self.alert_config.warn_percent,
                    self.alert_config.danger_percent,
                    palette,
                    14.0,
                );
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    let col = palette.usage_color_with_thresholds(
                        a.used_percent,
                        self.alert_config.warn_percent,
                        self.alert_config.danger_percent,
                    );
                    ui.label(
                        egui::RichText::new(format!("{:.1}%", a.used_percent))
                            .strong()
                            .color(col),
                    );
                    ui.label(
                        egui::RichText::new(format!(
                            "{} / {}",
                            format_tokens(a.used_tokens),
                            format_tokens(a.context_limit)
                        ))
                        .monospace()
                        .color(palette.text_muted),
                    );
                    if let Some(eval) = alert_eval {
                        let badge = match eval.banner_level {
                            AlertLevel::Danger => Some(("危険", palette.danger)),
                            AlertLevel::Warning => Some(("警告", palette.warn)),
                            AlertLevel::None if eval.compaction_notice_count.is_some() => {
                                Some(("圧縮発生", palette.warn))
                            }
                            AlertLevel::None => None,
                        };
                        if let Some((text, badge_col)) = badge {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new(text).small().strong().color(badge_col),
                                    );
                                },
                            );
                        }
                    }
                });

                ui.add_space(6.0);

                // Row 3: Latest cache / Cumulative cache / Compactions / Updated time
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!("直近 {:.1}%", a.cache.cache_hit_ratio))
                            .small()
                            .color(palette.cache_line),
                    );
                    ui.label(
                        egui::RichText::new(format!(
                            "累計 {:.1}%",
                            a.cache.session_cache_hit_ratio
                        ))
                        .small()
                        .color(palette.accent),
                    );
                    ui.label(
                        egui::RichText::new(format!("圧縮 {}回", a.compactions.len()))
                            .small()
                            .color(palette.text_muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(ts) = snap.last_updated_at {
                            let local_ts: DateTime<Local> = ts.with_timezone(&Local);
                            ui.label(
                                egui::RichText::new(local_ts.format("%H:%M:%S").to_string())
                                    .small()
                                    .monospace()
                                    .color(palette.text_muted),
                            );
                        }
                        if snap.db_busy {
                            ui.label(egui::RichText::new("ロック").small().color(palette.warn));
                        }
                    });
                });
            } else {
                ui.label(egui::RichText::new("セッションなし").color(palette.text_muted));
            }
        });
    }
}

fn kpi_frame(
    ui: &mut egui::Ui,
    width: f32,
    palette: &Palette,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    egui::Frame::group(ui.style())
        .fill(palette.bg_card)
        .stroke(egui::Stroke::new(1.0, palette.border))
        .show(ui, |ui| {
            ui.set_width(width - 14.0);
            ui.vertical(add_contents);
        });
}

fn draw_threshold_bar(
    ui: &mut egui::Ui,
    used_percent: f64,
    warn_percent: f64,
    danger_percent: f64,
    palette: &Palette,
    height: f32,
) {
    let w = ui.available_width().max(40.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, height), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 3.0, palette.bg_subtle);

    let frac = (used_percent / 100.0).clamp(0.0, 1.0) as f32;
    let fill_rect = egui::Rect::from_min_size(rect.min, egui::vec2(w * frac, height));
    painter.rect_filled(
        fill_rect,
        3.0,
        palette.usage_color_with_thresholds(used_percent, warn_percent, danger_percent),
    );

    // Configured warn and danger threshold tick lines
    for pct in [
        (warn_percent / 100.0).clamp(0.0, 1.0) as f32,
        (danger_percent / 100.0).clamp(0.0, 1.0) as f32,
    ] {
        let tx = rect.left() + w * pct;
        painter.line_segment(
            [egui::pos2(tx, rect.top()), egui::pos2(tx, rect.bottom())],
            egui::Stroke::new(1.0, palette.text_muted),
        );
    }
}

fn session_matches_query(s: &SessionSummary, q: &str) -> bool {
    contains_ignore_case(&s.display_title, q)
        || contains_ignore_case(&s.conversation_id, q)
        || contains_ignore_case(&s.project_label, q)
        || contains_ignore_case(&s.agent_name, q)
        || contains_ignore_case(&s.model_label, q)
        || contains_ignore_case(&format_model_short_label(&s.model_label), q)
}

fn truncate_ui(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut s: String = text.chars().take(max_chars).collect();
        s.push('…');
        s
    }
}

fn format_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn format_mtime_short(ms: i64) -> String {
    if ms <= 0 {
        return "-".to_string();
    }
    let Some(dt_utc) = Utc.timestamp_millis_opt(ms).single() else {
        return "-".to_string();
    };
    let local: DateTime<Local> = dt_utc.with_timezone(&Local);
    local.format("%m/%d %H:%M").to_string()
}

fn format_step_time(raw: Option<&str>) -> String {
    let Some(s) = raw else {
        return "-".to_string();
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        let local: DateTime<Local> = dt.with_timezone(&Local);
        return local.format("%H:%M:%S").to_string();
    }
    "-".to_string()
}

fn format_elapsed_since(raw_rfc3339: Option<&str>, now: DateTime<Utc>) -> String {
    let Some(raw) = raw_rfc3339 else {
        return "-".to_string();
    };
    let Ok(dt) = DateTime::parse_from_rfc3339(raw) else {
        return "-".to_string();
    };
    let secs = now
        .signed_duration_since(dt.with_timezone(&Utc))
        .num_seconds();
    if secs < 0 {
        return "-".to_string();
    }
    if secs < 60 {
        format!("{secs}秒前")
    } else if secs < 3600 {
        format!("{}分前", secs / 60)
    } else if secs < 86_400 {
        let hours = secs / 3600;
        let mins = (secs % 3600) / 60;
        format!("{hours}時間{mins}分前")
    } else {
        format!("{}日前", secs / 86_400)
    }
}

#[cfg(test)]
#[cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
mod tests {
    use super::*;
    use agy_core::analyzer::{
        CacheStats, CompactionEvent, ContextBuckets, HeavyToolCall, StepSummary, TurnPoint,
    };
    use agy_core::models::ModelInfo;
    use agy_core::paths::Surface;
    use agy_core::sessions::{ProjectInfo, SessionIndex, SessionTreeNode};
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn sample_snapshot() -> MonitorSnapshot {
        let conv_id = "11111111-2222-3333-4444-555555555555".to_string();
        let sub_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string();
        let root_sum = SessionSummary {
            conversation_id: conv_id.clone(),
            surface: Surface::App,
            app_data_dir: PathBuf::from("."),
            title: "非常に長い日本語の会話タイトルでコンパクト表示時の見切れを検証するテスト"
                .to_string(),
            preview: String::new(),
            display_title:
                "非常に長い日本語の会話タイトルでコンパクト表示時の見切れを検証するテスト"
                    .to_string(),
            agent_name: String::new(),
            parent_conversation_id: String::new(),
            root_session_id: conv_id.clone(),
            root_title: "非常に長い日本語の会話タイトルでコンパクト表示時の見切れを検証するテスト"
                .to_string(),
            is_subagent: false,
            nesting_depth: 0,
            project_id: "p1".to_string(),
            project_key: "p1".to_string(),
            project_label: "agy-monitor".to_string(),
            workspace_keys: vec![],
            last_modified_ms: 1_700_000_000_000,
            effective_mtime_ms: 1_700_000_000_000,
            has_transcript: true,
            has_db: true,
            model_label: "Claude Opus 4.6 (High)".to_string(),
        };
        let sub_sum = SessionSummary {
            conversation_id: sub_id.clone(),
            display_title: "research".to_string(),
            agent_name: "research".to_string(),
            parent_conversation_id: conv_id.clone(),
            is_subagent: true,
            nesting_depth: 1,
            model_label: "Gemini Flash Worker".to_string(),
            ..root_sum.clone()
        };

        let mut by_id = std::collections::HashMap::new();
        by_id.insert(conv_id.clone(), root_sum.clone());
        by_id.insert(sub_id.clone(), sub_sum.clone());

        let index = SessionIndex {
            projects: vec![ProjectInfo {
                key: "p1".to_string(),
                label: "agy-monitor".to_string(),
            }],
            roots: vec![SessionTreeNode {
                summary: root_sum,
                children: vec![sub_sum],
            }],
            by_id,
            db_busy: false,
        };

        let analysis = ConversationAnalysis {
            conversation_id: conv_id.clone(),
            found: true,
            exact: true,
            model: ModelInfo {
                model_id: "claude-opus-4-6".to_string(),
                model_label: "Claude Opus 4.6 (High)".to_string(),
                context_limit: 256_000,
                model_max_tokens: 1_000_000,
                limit_source: "antigravity-default".to_string(),
                raw_model_id: None,
                raw_model_slug: None,
            },
            context_limit: 256_000,
            used_tokens: 192_000,
            free_tokens: 64_000,
            used_percent: 75.0,
            step_count: 4,
            planner_turn_count: 3,
            last_step_at: Some("2026-11-22T15:00:00Z".to_string()),
            cache: CacheStats {
                last_prompt_tokens: 190_000,
                since_last_cache_tokens: 10_000,
                cached_tokens: 180_000,
                cache_hit_ratio: 94.7,
                last_output_tokens: 2_000,
                cumulative_input_tokens: 400_000,
                cumulative_cached_tokens: 360_000,
                session_cache_hit_ratio: 90.0,
                cumulative_output_tokens: 5_000,
            },
            compactions: vec![
                CompactionEvent {
                    step_index: 2,
                    before_tokens: 120_000,
                    after_tokens: Some(40_000),
                    saved_tokens: 80_000,
                    summary_tokens: 1_200,
                    created_at: None,
                    is_explicit: true,
                },
                CompactionEvent {
                    step_index: 5,
                    before_tokens: 150_000,
                    after_tokens: Some(50_000),
                    saved_tokens: 100_000,
                    summary_tokens: 0,
                    created_at: None,
                    is_explicit: false,
                },
            ],
            total_saved_tokens: 180_000,
            buckets: ContextBuckets {
                user_messages: 10_000,
                agent_replies: 20_000,
                agent_thinking: 15_000,
                tool_call_args: 5_000,
                tool_call_outputs: 100_000,
                system_tools: 4_800,
                system_prompt: 30_000,
                system_messages: 2_200,
                checkpoint_buffer: 5_000,
                free_space: 64_000,
                customization_breakdown: None,
            },
            turns_history: vec![
                TurnPoint {
                    step_index: 1,
                    prompt_tokens: 120_000,
                    uncached_tokens: 20_000,
                    cached_tokens: 100_000,
                    output_tokens: 1_000,
                    created_at: None,
                    compacted: false,
                },
                TurnPoint {
                    step_index: 3,
                    prompt_tokens: 40_000,
                    uncached_tokens: 5_000,
                    cached_tokens: 35_000,
                    output_tokens: 1_000,
                    created_at: None,
                    compacted: true,
                },
                TurnPoint {
                    step_index: 6,
                    prompt_tokens: 190_000,
                    uncached_tokens: 10_000,
                    cached_tokens: 180_000,
                    output_tokens: 2_000,
                    created_at: None,
                    compacted: true,
                },
            ],
            heavy_tool_calls: vec![HeavyToolCall {
                step_index: 1,
                tool_name: "read_file".to_string(),
                label: "read_file (app.rs)".to_string(),
                target_path: Some("C:\\repo\\app.rs".to_string()),
                tokens: 50_000,
            }],
            total_tool_calls: 1,
            step_summaries: vec![
                StepSummary {
                    step_index: 0,
                    step_type: "USER_INPUT".to_string(),
                    source: "USER".to_string(),
                    status: "DONE".to_string(),
                    created_at: Some("2026-11-22T15:00:00Z".to_string()),
                    prompt_tokens: 0,
                    uncached_tokens: 0,
                    cached_tokens: 0,
                    output_tokens: 0,
                    est_tokens: 100,
                    compacted: false,
                    summary: "init-step-0".to_string(),
                },
                StepSummary {
                    step_index: 1,
                    step_type: "PLANNER_RESPONSE".to_string(),
                    source: "MODEL".to_string(),
                    status: "DONE".to_string(),
                    created_at: Some("2026-11-22T15:01:00Z".to_string()),
                    prompt_tokens: 120_000,
                    uncached_tokens: 20_000,
                    cached_tokens: 100_000,
                    output_tokens: 1_000,
                    est_tokens: 120_000,
                    compacted: false,
                    summary: "plan-step-1".to_string(),
                },
                StepSummary {
                    step_index: 2,
                    step_type: "CHECKPOINT".to_string(),
                    source: "SYSTEM".to_string(),
                    status: "DONE".to_string(),
                    created_at: Some("2026-11-22T15:02:00Z".to_string()),
                    prompt_tokens: 121_000,
                    uncached_tokens: 121_000,
                    cached_tokens: 0,
                    output_tokens: 1_200,
                    est_tokens: 1_200,
                    compacted: true,
                    summary: "checkpoint-step-2".to_string(),
                },
                StepSummary {
                    step_index: 3,
                    step_type: "PLANNER_RESPONSE".to_string(),
                    source: "MODEL".to_string(),
                    status: "DONE".to_string(),
                    created_at: Some("2026-11-22T15:03:00Z".to_string()),
                    prompt_tokens: 190_000,
                    uncached_tokens: 10_000,
                    cached_tokens: 180_000,
                    output_tokens: 2_000,
                    est_tokens: 190_000,
                    compacted: false,
                    summary: "done-step-3".to_string(),
                },
            ],
            spawned_subagents: vec![],
            db_busy: false,
        };

        MonitorSnapshot {
            index: Arc::new(index),
            selected_id: Some(conv_id),
            selected_project_root: None,
            analysis: Some(Arc::new(analysis)),
            follow_latest: true,
            paused: false,
            poll_interval: Duration::from_secs(2),
            last_updated_at: Some(Utc::now()),
            last_error: None,
            db_busy: false,
            analysis_count: 1,
            usage_report: None,
            usage_loading: false,
            customizations: None,
            customizations_loading: false,
            project_customizations: None,
            project_customizations_root: None,
            project_customizations_loading: false,
        }
    }

    fn make_test_app() -> (TempDir, AgyMonitorApp) {
        let tmp = TempDir::new().unwrap();
        let paths = GeminiPaths::from_gemini_dir(tmp.path());
        let gemini_root = paths.gemini_dir.clone();
        let mut config = MonitorConfig::new(paths);
        config.poll_interval = Duration::from_secs(60);
        let monitor = MonitorHandle::try_start(config).expect("failed to start monitor handle");
        let app = AgyMonitorApp {
            monitor,
            main_tab: MainTab::Realtime,
            detail_tab: DetailTab::Steps,
            steps_newest_first: true,
            step_type_filter: StepTypeFilter::All,
            step_search_query: String::new(),
            selected_step: None,
            step_preview_open: true,
            theme_mode: ThemeMode::Dark,
            always_on_top: false,
            compact_mode: false,
            persisted_always_on_top: false,
            persisted_compact_mode: false,
            cli_always_on_top_override: false,
            cli_compact_override: false,
            saved_normal_size: egui::vec2(
                crate::config::DEFAULT_NORMAL_SIZE[0],
                crate::config::DEFAULT_NORMAL_SIZE[1],
            ),
            saved_normal_pos: None,
            sidebar_width: crate::config::DEFAULT_SIDEBAR_WIDTH,
            poll_interval_secs: crate::config::DEFAULT_POLL_INTERVAL_SECS,
            alert_config: AlertConfig::default(),
            pinned_session_ids: Vec::new(),
            alert_states: HashMap::new(),
            settings_open: false,
            config_path: None,
            gemini_root,
            autosave_suppressed: false,
            config_status_message: None,
            config_dirty_since: None,
            project_filter: String::new(),
            surface_filter: [true; 4],
            search_query: String::new(),
            focus_sidebar_search: false,
            expanded_roots: HashSet::new(),
            copied_until: None,
            export_dir_override: None,
            export_notice: None,
            usage_view_state: UsageViewState::default(),
            phase2_initialized: false,
            frame_snapshot: None,
        };
        (tmp, app)
    }

    #[test]
    fn gui_02_compact_hud_keeps_controls_within_380px() {
        let (_tmp, mut app) = make_test_app();
        app.compact_mode = true;
        let snap = sample_snapshot();
        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);

        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, COMPACT_SIZE)),
            ..Default::default()
        };

        let mut used_rect = egui::Rect::NOTHING;
        let mut output = ctx.run_ui(raw_input, |ui| {
            app.render_ui(ui, &snap);
            used_rect = ui.min_rect();
        });
        let shapes_len = output.shapes.len();
        output.textures_delta.clear();

        assert!(
            used_rect.right() <= COMPACT_SIZE.x + 1.0,
            "compact HUD overflowed horizontally: right={} > {}",
            used_rect.right(),
            COMPACT_SIZE.x
        );
        assert!(
            used_rect.bottom() <= COMPACT_SIZE.y + 1.0,
            "compact HUD overflowed vertically: bottom={} > {}",
            used_rect.bottom(),
            COMPACT_SIZE.y
        );
        assert!(shapes_len > 0);
    }

    #[test]
    fn gui_03_normal_narrow_and_tabs_render_cleanly() {
        let (_tmp, mut app) = make_test_app();
        let snap = sample_snapshot();
        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);

        // Render at minimum window size (760x520) across tabs, sort orders & themes
        for (tab, detail, newest_first, theme) in [
            (MainTab::Realtime, DetailTab::Steps, true, ThemeMode::Dark),
            (MainTab::Realtime, DetailTab::Steps, false, ThemeMode::Light),
            (
                MainTab::Realtime,
                DetailTab::HeavyTools,
                true,
                ThemeMode::Light,
            ),
            (
                MainTab::UsagePhase2,
                DetailTab::Steps,
                true,
                ThemeMode::Dark,
            ),
        ] {
            app.main_tab = tab;
            app.detail_tab = detail;
            app.steps_newest_first = newest_first;
            app.theme_mode = theme;
            apply_theme(&ctx, theme);

            for _ in 0..2 {
                let raw_input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(760.0, 520.0),
                    )),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(raw_input, |ui| {
                    app.render_ui(ui, &snap);
                });
                let shapes_len = output.shapes.len();
                assert!(
                    output
                        .shapes
                        .iter()
                        .all(|s| s.clip_rect.right() <= 760.5 && s.clip_rect.bottom() <= 520.5),
                    "narrow layout emitted shapes clipped beyond viewport"
                );
                output.textures_delta.clear();
                assert!(shapes_len > 0);
            }
        }
    }

    fn collect_rendered_texts(
        shapes: &[egui::epaint::ClippedShape],
    ) -> Vec<(String, egui::Rect, egui::Rect)> {
        fn walk_shape(
            shape: &egui::epaint::Shape,
            clip_rect: egui::Rect,
            out: &mut Vec<(String, egui::Rect, egui::Rect)>,
        ) {
            match shape {
                egui::epaint::Shape::Text(ts) => {
                    let rect = egui::Rect::from_min_size(ts.pos, ts.galley.size());
                    out.push((ts.galley.text().to_string(), rect, clip_rect));
                }
                egui::epaint::Shape::Vec(children) => {
                    for child in children {
                        walk_shape(child, clip_rect, out);
                    }
                }
                _ => {}
            }
        }

        let mut out = Vec::new();
        for clipped in shapes {
            walk_shape(&clipped.shape, clipped.clip_rect, &mut out);
        }
        out
    }

    #[test]
    fn gui_04_steps_table_sort_toggle_and_columns() {
        let (_tmp, mut app) = make_test_app();
        let snap = sample_snapshot();
        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);

        let viewport = egui::vec2(1400.0, 1400.0);
        let run_frame = |app: &mut AgyMonitorApp, s: &MonitorSnapshot, events: Vec<egui::Event>| {
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(raw_input, |ui| {
                app.render_ui(ui, s);
            });
            let texts = collect_rendered_texts(&output.shapes);
            let asc_pos = texts
                .iter()
                .find(|(txt, _, _)| txt == "昇順")
                .map(|(_, rect, _)| rect.center());
            let desc_pos = texts
                .iter()
                .find(|(txt, _, _)| txt == "最新順")
                .map(|(_, rect, _)| rect.center());
            let mut output = output;
            output.textures_delta.clear();
            (texts, asc_pos, desc_pos)
        };

        // Frame 1 & 2 (allow layout to settle): default newest-first ("最新順")
        let _ = run_frame(&mut app, &snap, vec![]);
        let (texts_desc, asc_pos, _desc_pos) = run_frame(&mut app, &snap, vec![]);
        assert!(app.steps_newest_first);

        // Verify all 10 column headers, sort toggles, and new cell values rendered completely unclipped
        for required in [
            "最新順",
            "昇順",
            "Step#",
            "種別",
            "時刻",
            "Prompt",
            "Cached",
            "Uncached",
            "Hit%",
            "Output",
            "Compaction",
            "概要",
            "20.0k", // Uncached on step 1
            "83.3%", // Hit% on step 1 (100k / 120k)
            "圧縮",  // Compaction badge on step 2
        ] {
            let found = texts_desc.iter().find(|(t, rect, clip)| {
                t == required
                    && rect.left() >= clip.left() - 0.5
                    && rect.right() <= clip.right() + 0.5
                    && rect.top() >= clip.top() - 0.5
                    && rect.bottom() <= clip.bottom() + 0.5
            });
            assert!(
                found.is_some(),
                "expected '{required}' to be rendered fully unclipped in Steps table; texts={:?}",
                texts_desc.iter().map(|(t, _, _)| t).collect::<Vec<_>>()
            );
        }

        let y_step0_desc = texts_desc
            .iter()
            .find(|(t, _, _)| t == "init-step-0")
            .expect("init-step-0 rendered")
            .1
            .top();
        let y_step3_desc = texts_desc
            .iter()
            .find(|(t, _, _)| t == "done-step-3")
            .expect("done-step-3 rendered")
            .1
            .top();
        assert!(
            y_step3_desc < y_step0_desc,
            "newest-first must place step 3 ({y_step3_desc}) above step 0 ({y_step0_desc})"
        );

        // Click the "昇順" toggle button via pointer events
        let click_pos = asc_pos.expect("昇順 button position");
        let _ = run_frame(
            &mut app,
            &snap,
            vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert!(
            !app.steps_newest_first,
            "clicking '昇順' must switch steps_newest_first to false"
        );

        let (texts_asc, _, desc_pos) = run_frame(&mut app, &snap, vec![]);
        let y_step0_asc = texts_asc
            .iter()
            .find(|(t, _, _)| t == "init-step-0")
            .expect("init-step-0 rendered in asc")
            .1
            .top();
        let y_step3_asc = texts_asc
            .iter()
            .find(|(t, _, _)| t == "done-step-3")
            .expect("done-step-3 rendered in asc")
            .1
            .top();
        assert!(
            y_step0_asc < y_step3_asc,
            "ascending sort must place step 0 ({y_step0_asc}) above step 3 ({y_step3_asc})"
        );

        // Click "最新順" back to true and verify order flips back
        let click_desc = desc_pos.expect("最新順 button position");
        let _ = run_frame(
            &mut app,
            &snap,
            vec![
                egui::Event::PointerMoved(click_desc),
                egui::Event::PointerButton {
                    pos: click_desc,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: click_desc,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert!(
            app.steps_newest_first,
            "clicking '最新順' must switch steps_newest_first back to true"
        );
        let (texts_back, _, _) = run_frame(&mut app, &snap, vec![]);
        let y_step0_back = texts_back
            .iter()
            .find(|(t, _, _)| t == "init-step-0")
            .unwrap()
            .1
            .top();
        let y_step3_back = texts_back
            .iter()
            .find(|(t, _, _)| t == "done-step-3")
            .unwrap()
            .1
            .top();
        assert!(y_step3_back < y_step0_back);

        // >200 steps cap notice & slice boundaries in both sort orders
        let mut snap_many = sample_snapshot();
        if let Some(a) = snap_many.analysis.as_mut().map(Arc::make_mut) {
            a.step_summaries = (0..205)
                .map(|i| StepSummary {
                    step_index: i,
                    step_type: "PLANNER_RESPONSE".to_string(),
                    source: "MODEL".to_string(),
                    status: "DONE".to_string(),
                    created_at: None,
                    prompt_tokens: 1000,
                    uncached_tokens: 100,
                    cached_tokens: 900,
                    output_tokens: 50,
                    est_tokens: 1000,
                    compacted: false,
                    summary: format!("bulk-step-{i}"),
                })
                .collect();
            a.step_count = 205;
        }
        app.steps_newest_first = true;
        let (texts_many_desc, _, _) = run_frame(&mut app, &snap_many, vec![]);
        assert!(
            texts_many_desc
                .iter()
                .any(|(t, _, _)| t == "表示: 最新 200 / 205 件")
        );
        assert!(texts_many_desc.iter().any(|(t, _, _)| t == "bulk-step-204"));
        assert!(!texts_many_desc.iter().any(|(t, _, _)| t == "bulk-step-0"));

        app.steps_newest_first = false;
        let (texts_many_asc, _, _) = run_frame(&mut app, &snap_many, vec![]);
        assert!(
            texts_many_asc
                .iter()
                .any(|(t, _, _)| t == "表示: 先頭 200 / 205 件")
        );
        assert!(texts_many_asc.iter().any(|(t, _, _)| t == "bulk-step-0"));
        assert!(!texts_many_asc.iter().any(|(t, _, _)| t == "bulk-step-204"));

        // Empty step_summaries renders empty-state label without panic
        let mut snap_empty = sample_snapshot();
        if let Some(a) = snap_empty.analysis.as_mut().map(Arc::make_mut) {
            a.step_summaries.clear();
            a.step_count = 0;
        }
        let (texts_empty, _, _) = run_frame(&mut app, &snap_empty, vec![]);
        assert!(
            texts_empty
                .iter()
                .any(|(t, _, _)| t == "ステップ記録はありません")
        );
    }

    fn sample_snapshot_with_60_steps() -> MonitorSnapshot {
        let mut snap = sample_snapshot();
        if let Some(a) = snap.analysis.as_mut().map(Arc::make_mut) {
            a.step_summaries = (0..60)
                .map(|i| StepSummary {
                    step_index: i,
                    step_type: "PLANNER_RESPONSE".to_string(),
                    source: "MODEL".to_string(),
                    status: "DONE".to_string(),
                    created_at: Some("2026-11-22T15:01:00Z".to_string()),
                    prompt_tokens: 1000,
                    uncached_tokens: 100,
                    cached_tokens: 900,
                    output_tokens: 50,
                    est_tokens: 1000,
                    compacted: false,
                    summary: format!("scroll-step-{i}"),
                })
                .collect();
            a.step_count = 60;
        }
        snap
    }

    #[test]
    fn gui_06_step_scroll_keeps_monitor_and_plots_fixed() {
        let (_tmp, mut app) = make_test_app();
        let snap = sample_snapshot_with_60_steps();

        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);

        let viewport = egui::vec2(1240.0, 820.0);
        let run_frame = |app: &mut AgyMonitorApp, events: Vec<egui::Event>| {
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw_input, |ui| {
                app.render_ui(ui, &snap);
            });
            let texts = collect_rendered_texts(&output.shapes);
            output.textures_delta.clear();
            texts
        };

        let _ = run_frame(&mut app, vec![]);
        let before = run_frame(&mut app, vec![]);

        let find_y = |texts: &[(String, egui::Rect, egui::Rect)], needle: &str| {
            texts
                .iter()
                .find(|(t, _, _)| t == needle)
                .unwrap_or_else(|| panic!("missing text '{needle}'"))
                .1
                .top()
        };

        let title = snap.index.by_id[snap.selected_id.as_ref().unwrap()]
            .display_title
            .as_str();
        let header_y_before = find_y(&before, title);
        let kpi_y_before = find_y(&before, "コンテキスト使用率");
        let plot_y_before = find_y(&before, "コンテキスト推移");
        let step59_rect = before
            .iter()
            .find(|(t, _, _)| t == "scroll-step-59")
            .expect("scroll-step-59 visible initially")
            .1;
        let step59_y_before = step59_rect.top();

        // Scroll downward with pointer positioned inside the STEP table
        let hover_pos = step59_rect.center();
        let _ = run_frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(hover_pos),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -240.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        let after = run_frame(&mut app, vec![]);

        assert!(
            (find_y(&after, title) - header_y_before).abs() < 0.1,
            "session header moved during STEP scroll"
        );
        assert!(
            (find_y(&after, "コンテキスト使用率") - kpi_y_before).abs() < 0.1,
            "KPI card moved during STEP scroll"
        );
        assert!(
            (find_y(&after, "コンテキスト推移") - plot_y_before).abs() < 0.1,
            "plot heading moved during STEP scroll"
        );

        let step59_y_after = after
            .iter()
            .find(|(t, _, _)| t == "scroll-step-59")
            .map(|(_, r, _)| r.top());
        assert!(
            step59_y_after.is_none_or(|y| y < step59_y_before - 20.0),
            "expected STEP rows to scroll upward (before={step59_y_before}, after={step59_y_after:?})"
        );
    }

    #[test]
    fn gui_07_model_label_right_of_session_titles() {
        let (_tmp, mut app) = make_test_app();
        let mut snap = sample_snapshot();
        let root_id = snap.selected_id.clone().unwrap();
        let short_title = "セッションタイトル検証";
        let idx = Arc::make_mut(&mut snap.index);
        if let Some(s) = idx.by_id.get_mut(&root_id) {
            s.display_title = short_title.to_string();
        }
        if let Some(node) = idx.roots.first_mut() {
            node.summary.display_title = short_title.to_string();
        }
        app.expanded_roots.insert(root_id);

        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);

        let viewport = egui::vec2(1240.0, 820.0);
        let run_frame = |app: &mut AgyMonitorApp, s: &MonitorSnapshot| {
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw_input, |ui| {
                app.render_ui(ui, s);
            });
            let texts = collect_rendered_texts(&output.shapes);
            output.textures_delta.clear();
            texts
        };

        let _ = run_frame(&mut app, &snap);
        let texts = run_frame(&mut app, &snap);

        // 1. Right pane header: single-line model label immediately right of title and before IDコピー
        let header_title = texts
            .iter()
            .find(|(t, r, _)| t == short_title && r.left() > 280.0)
            .expect("header title in main pane")
            .1;
        let header_model = texts
            .iter()
            .find(|(t, r, _)| t == "Claude Opus 4.6 (High)" && r.left() > 280.0)
            .expect("model label badge in header")
            .1;
        let id_copy = texts
            .iter()
            .find(|(t, r, _)| t == "IDコピー" && r.left() > 280.0)
            .expect("IDコピー button in header")
            .1;
        assert!(
            header_model.left() >= header_title.right() - 1.0,
            "model badge ({header_model:?}) must be right of title ({header_title:?})"
        );
        assert!(
            (header_model.center().y - header_title.center().y).abs() < 4.0,
            "model badge ({header_model:?}) must sit on same line as title ({header_title:?})"
        );
        assert!(
            header_model.right() <= id_copy.left() + 1.0,
            "model badge ({header_model:?}) must precede IDコピー ({id_copy:?})"
        );

        // 2. Sidebar root & subagent rows include short model label in their rendered LayoutJob text
        let sidebar_root = texts
            .iter()
            .find(|(t, r, _)| r.left() < 280.0 && t.contains("Claude Opus 4.6 (H)"))
            .expect("root sidebar entry should contain short model label");
        assert!(sidebar_root.0.contains(short_title));

        let sidebar_sub = texts
            .iter()
            .find(|(t, r, _)| {
                r.left() < 280.0 && t.contains("↳ research") && t.contains("Flash Worker")
            })
            .expect("subagent sidebar entry should contain short model label");
        assert!(sidebar_sub.0.find("↳ research") < sidebar_sub.0.find("Flash Worker"));

        // 3. Even with a long title, the model badge stays single-line (never breaks mid-badge)
        let long_snap = sample_snapshot();
        let _ = run_frame(&mut app, &long_snap);
        let long_texts = run_frame(&mut app, &long_snap);
        let long_badge = long_texts
            .iter()
            .find(|(t, r, _)| t == "Claude Opus 4.6 (High)" && r.left() > 280.0)
            .expect("long-title header must still render unbroken single-line model badge")
            .1;
        assert!(
            long_badge.height() <= 22.0,
            "model badge must stay single-line, got height={}",
            long_badge.height()
        );
    }

    #[test]
    fn gui_08_narrow_pane_reserves_detail_tabs_and_step_scroll() {
        let mut snap = sample_snapshot_with_60_steps();
        let root_id = snap.selected_id.clone().unwrap();
        let short_title = "狭幅ペイン検証";
        let idx = Arc::make_mut(&mut snap.index);
        if let Some(s) = idx.by_id.get_mut(&root_id) {
            s.display_title = short_title.to_string();
        }
        if let Some(node) = idx.roots.first_mut() {
            node.summary.display_title = short_title.to_string();
        }

        for viewport in [egui::vec2(580.0, 620.0), egui::vec2(620.0, 660.0)] {
            let (_tmp, mut app) = make_test_app();
            let ctx = egui::Context::default();
            install_japanese_fonts(&ctx);
            apply_theme(&ctx, ThemeMode::Dark);

            let run_frame = |app: &mut AgyMonitorApp, events: Vec<egui::Event>| {
                let raw_input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                    events,
                    ..Default::default()
                };
                let mut output = ctx.run_ui(raw_input, |ui| {
                    app.render_ui(ui, &snap);
                });
                let texts = collect_rendered_texts(&output.shapes);
                output.textures_delta.clear();
                texts
            };

            let _ = run_frame(&mut app, vec![]);
            let texts = run_frame(&mut app, vec![]);

            // Sidebar must be visible alongside the narrow right pane
            assert!(
                texts
                    .iter()
                    .any(|(t, r, _)| r.left() < 280.0 && t.contains("agy-monitor")),
                "expected sidebar visible at viewport {viewport:?}"
            );

            // All 3 detail tabs must fit within their clip rect (not pushed off the bottom)
            for tab_label in [
                "ステップ明細 (60)",
                "重いツール Top 15 (1)",
                "サブエージェント (0)",
            ] {
                let (_, rect, clip) = texts
                    .iter()
                    .find(|(t, _, _)| t == tab_label)
                    .unwrap_or_else(|| {
                        let rendered: Vec<&str> = texts.iter().map(|(t, _, _)| t.as_str()).collect();
                        panic!(
                            "missing detail tab '{tab_label}' at viewport {viewport:?}; rendered={rendered:?}"
                        )
                    });
                assert!(
                    rect.top() >= clip.top() - 0.5 && rect.bottom() <= clip.bottom() + 0.5,
                    "tab '{tab_label}' clipped at {viewport:?}: rect={rect:?}, clip={clip:?}"
                );
            }

            // On Steps tab, step rows must have >= 80.0pt visible area and scroll on MouseWheel
            let (_, step59_rect, step59_clip) = texts
                .iter()
                .find(|(t, r, _)| t == "59" && r.left() >= 280.0)
                .unwrap_or_else(|| panic!("expected Step# 59 visible at {viewport:?}"));
            assert!(
                step59_clip.height() >= 80.0,
                "steps area height too small at {viewport:?}: {}",
                step59_clip.height()
            );
            assert!(
                step59_rect.top() >= step59_clip.top() - 0.5
                    && step59_rect.bottom() <= step59_clip.bottom() + 0.5,
                "Step# 59 clipped at {viewport:?}: rect={step59_rect:?}, clip={step59_clip:?}"
            );
            let step59_y_before = step59_rect.top();

            let hover_pos = step59_rect.center();
            let _ = run_frame(
                &mut app,
                vec![
                    egui::Event::PointerMoved(hover_pos),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, -240.0),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            let after_scroll = run_frame(&mut app, vec![]);
            let step59_y_after = after_scroll
                .iter()
                .find(|(t, r, _)| t == "59" && r.left() >= 280.0)
                .map(|(_, r, _)| r.top());
            assert!(
                step59_y_after.is_none_or(|y| y < step59_y_before - 20.0),
                "expected step rows to scroll at {viewport:?} (before={step59_y_before}, after={step59_y_after:?})"
            );

            // Click "重いツール Top 15 (1)" and verify detail_tab switches
            let heavy_pos = after_scroll
                .iter()
                .find(|(t, _, _)| t == "重いツール Top 15 (1)")
                .expect("重いツール Top 15 (1) tab position")
                .1
                .center();
            let _ = run_frame(
                &mut app,
                vec![
                    egui::Event::PointerMoved(heavy_pos),
                    egui::Event::PointerButton {
                        pos: heavy_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: heavy_pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            assert_eq!(
                app.detail_tab,
                DetailTab::HeavyTools,
                "clicking '重いツール Top 15 (1)' must switch detail_tab at {viewport:?}"
            );
        }
    }

    #[test]
    fn gui_09_sidebar_search_matches_short_model_labels() {
        let base_snap = sample_snapshot();
        let template = base_snap.index.roots[0].summary.clone();

        let make_summary =
            |id: &str, title: &str, project: &str, model_label: &str| SessionSummary {
                conversation_id: id.to_string(),
                title: title.to_string(),
                display_title: title.to_string(),
                root_session_id: id.to_string(),
                root_title: title.to_string(),
                project_id: project.to_string(),
                project_key: project.to_string(),
                project_label: project.to_string(),
                model_label: model_label.to_string(),
                ..template.clone()
            };

        let orch = make_summary(
            "conv-orch-111",
            "Alpha Architecture",
            "proj-alpha",
            "Orchestrator (Carbon)",
        );
        let flash = make_summary(
            "conv-flash-222",
            "Beta Subtask",
            "proj-beta",
            "Gemini Flash Worker",
        );
        let opus = make_summary(
            "conv-opus-333",
            "Gamma Deep Review",
            "proj-gamma",
            "Claude Opus 4.6 (High)",
        );

        // Unit checks on session_matches_query
        assert!(session_matches_query(&orch, "orch (carbon)"));
        assert!(!session_matches_query(&flash, "orch (carbon)"));
        assert!(!session_matches_query(&opus, "orch (carbon)"));

        assert!(session_matches_query(&flash, "flash worker"));
        assert!(!session_matches_query(&orch, "flash worker"));

        assert!(session_matches_query(&opus, "opus 4.6 (h)"));
        assert!(!session_matches_query(&orch, "opus 4.6 (h)"));

        assert!(session_matches_query(&orch, "orchestrator (carbon)"));
        assert!(session_matches_query(&orch, "alpha architecture"));
        assert!(session_matches_query(&flash, "conv-flash-222"));
        assert!(session_matches_query(&opus, "proj-gamma"));

        for s in [&orch, &flash, &opus] {
            assert!(!session_matches_query(s, "nonexistent-model"));
        }

        // UI sidebar search checks with mixed case & substrings
        let mut by_id = std::collections::HashMap::new();
        for s in [&orch, &flash, &opus] {
            by_id.insert(s.conversation_id.clone(), s.clone());
        }
        let mut snap = base_snap;
        snap.index = Arc::new(SessionIndex {
            projects: vec![],
            roots: vec![
                SessionTreeNode {
                    summary: orch,
                    children: vec![],
                },
                SessionTreeNode {
                    summary: flash,
                    children: vec![],
                },
                SessionTreeNode {
                    summary: opus,
                    children: vec![],
                },
            ],
            by_id,
            db_busy: false,
        });
        snap.selected_id = Some("conv-orch-111".to_string());
        if let Some(a) = snap.analysis.as_mut().map(Arc::make_mut) {
            a.conversation_id = "conv-orch-111".to_string();
        }

        let (_tmp, mut app) = make_test_app();
        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);

        let run_search = |app: &mut AgyMonitorApp, query: &str| {
            app.search_query = query.to_string();
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1240.0, 820.0),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw_input, |ui| {
                app.render_ui(ui, &snap);
            });
            let texts = collect_rendered_texts(&output.shapes);
            output.textures_delta.clear();
            texts
        };

        let sidebar_has = |texts: &[(String, egui::Rect, egui::Rect)], needle: &str| {
            texts
                .iter()
                .any(|(t, r, _)| r.left() < 280.0 && t.contains(needle))
        };

        for (query, expected_title, hidden_titles) in [
            (
                "Orch (Carbon)",
                "Alpha Architecture",
                &["Beta Subtask", "Gamma Deep Review"][..],
            ),
            (
                "cArBoN",
                "Alpha Architecture",
                &["Beta Subtask", "Gamma Deep Review"][..],
            ),
            (
                "Flash Worker",
                "Beta Subtask",
                &["Alpha Architecture", "Gamma Deep Review"][..],
            ),
            (
                "Opus 4.6 (H)",
                "Gamma Deep Review",
                &["Alpha Architecture", "Beta Subtask"][..],
            ),
            (
                "4.6 (h)",
                "Gamma Deep Review",
                &["Alpha Architecture", "Beta Subtask"][..],
            ),
            (
                "Orchestrator (Carbon)",
                "Alpha Architecture",
                &["Beta Subtask", "Gamma Deep Review"][..],
            ),
            (
                "conv-flash-222",
                "Beta Subtask",
                &["Alpha Architecture", "Gamma Deep Review"][..],
            ),
            (
                "proj-gamma",
                "Gamma Deep Review",
                &["Alpha Architecture", "Beta Subtask"][..],
            ),
        ] {
            let texts = run_search(&mut app, query);
            assert!(
                sidebar_has(&texts, expected_title),
                "query {query:?} should match {expected_title:?}"
            );
            for hidden in hidden_titles {
                assert!(
                    !sidebar_has(&texts, hidden),
                    "query {query:?} should not match {hidden:?}"
                );
            }
        }

        let none_texts = run_search(&mut app, "nonexistent-model");
        assert!(sidebar_has(&none_texts, "一致するセッションがありません"));
        for title in ["Alpha Architecture", "Beta Subtask", "Gamma Deep Review"] {
            assert!(!sidebar_has(&none_texts, title));
        }
    }

    #[test]
    fn gui_16_subagents_tab_renders_and_clicks_child_session() {
        use agy_core::analyzer::SpawnedSubagent;

        let existing_child_id = "22222222-3333-4444-5555-666666666666".to_string();
        let missing_child_id = "99999999-8888-7777-6666-555555555555".to_string();

        // Populate a real child session on disk so MonitorHandle accepts SelectConversation(Some(child_id))
        let tmp = TempDir::new().unwrap();
        let child_logs = tmp
            .path()
            .join("antigravity")
            .join("brain")
            .join(&existing_child_id)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&child_logs).unwrap();
        std::fs::write(
            child_logs.join("transcript.jsonl"),
            "{\"step_index\":0,\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-02T10:00:00Z\",\"content\":\"subagent\"}\n",
        )
        .unwrap();

        let paths = GeminiPaths::from_gemini_dir(tmp.path());
        let gemini_root = paths.gemini_dir.clone();
        let mut config = MonitorConfig::new(paths);
        config.poll_interval = Duration::from_secs(60);
        let monitor = MonitorHandle::try_start(config).expect("failed to start monitor handle");
        let mut app = AgyMonitorApp {
            monitor,
            main_tab: MainTab::Realtime,
            detail_tab: DetailTab::Steps,
            steps_newest_first: true,
            step_type_filter: StepTypeFilter::All,
            step_search_query: String::new(),
            selected_step: None,
            step_preview_open: true,
            theme_mode: ThemeMode::Dark,
            always_on_top: false,
            compact_mode: false,
            persisted_always_on_top: false,
            persisted_compact_mode: false,
            cli_always_on_top_override: false,
            cli_compact_override: false,
            saved_normal_size: egui::vec2(
                crate::config::DEFAULT_NORMAL_SIZE[0],
                crate::config::DEFAULT_NORMAL_SIZE[1],
            ),
            saved_normal_pos: None,
            sidebar_width: crate::config::DEFAULT_SIDEBAR_WIDTH,
            poll_interval_secs: crate::config::DEFAULT_POLL_INTERVAL_SECS,
            alert_config: AlertConfig::default(),
            pinned_session_ids: Vec::new(),
            alert_states: HashMap::new(),
            settings_open: false,
            config_path: None,
            gemini_root,
            autosave_suppressed: false,
            config_status_message: None,
            config_dirty_since: None,
            project_filter: String::new(),
            surface_filter: [true; 4],
            search_query: String::new(),
            focus_sidebar_search: false,
            expanded_roots: HashSet::new(),
            copied_until: None,
            export_dir_override: None,
            export_notice: None,
            usage_view_state: UsageViewState::default(),
            phase2_initialized: false,
            frame_snapshot: None,
        };

        let mut snap = sample_snapshot();
        if let Some(sub_template) = snap.index.by_id.values().next().cloned() {
            let mut child_sum = sub_template;
            child_sum.conversation_id = existing_child_id.clone();
            child_sum.display_title = "Child Subagent Session".to_string();
            Arc::make_mut(&mut snap.index)
                .by_id
                .insert(existing_child_id.clone(), child_sum);
        }

        if let Some(analysis) = snap.analysis.as_mut().map(Arc::make_mut) {
            analysis.spawned_subagents = vec![
                SpawnedSubagent {
                    type_name: "research".to_string(),
                    role: "Codebase Researcher".to_string(),
                    model: "gemini-4-neon-medium".to_string(),
                    conversation_id: Some(existing_child_id.clone()),
                    step_index: 4,
                },
                SpawnedSubagent {
                    type_name: "browser".to_string(),
                    role: "UI Verifier".to_string(),
                    model: "flash".to_string(),
                    conversation_id: Some(missing_child_id.clone()),
                    step_index: 7,
                },
                SpawnedSubagent {
                    type_name: "self".to_string(),
                    role: "Helper".to_string(),
                    model: String::new(),
                    conversation_id: None,
                    step_index: 9,
                },
            ];
        }

        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);
        let viewport = egui::vec2(1280.0, 900.0);

        let run_frame = |app: &mut AgyMonitorApp, s: &MonitorSnapshot, events: Vec<egui::Event>| {
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw_input, |ui| {
                app.render_ui(ui, s);
            });
            let texts = collect_rendered_texts(&output.shapes);
            output.textures_delta.clear();
            texts
        };

        // Initial frames and click "サブエージェント (3)" tab
        let _ = run_frame(&mut app, &snap, vec![]);
        let texts = run_frame(&mut app, &snap, vec![]);
        let tab_pos = texts
            .iter()
            .find(|(t, _, _)| t == "サブエージェント (3)")
            .expect("サブエージェント (3) tab rendered")
            .1
            .center();
        let _ = run_frame(
            &mut app,
            &snap,
            vec![
                egui::Event::PointerMoved(tab_pos),
                egui::Event::PointerButton {
                    pos: tab_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: tab_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_eq!(app.detail_tab, DetailTab::Subagents);

        let sub_texts = run_frame(&mut app, &snap, vec![]);
        for expected in [
            "種別",
            "ロール",
            "モデル",
            "起動ステップ",
            "子セッション ID",
            "research",
            "Codebase Researcher",
            "gemini-4-neon-medium",
            existing_child_id.as_str(),
            missing_child_id.as_str(),
        ] {
            assert!(
                sub_texts.iter().any(|(t, _, _)| t == expected),
                "expected '{expected}' in Subagents tab"
            );
        }

        // Click the existing child session ID link and verify MonitorCommand::SelectConversation(Some(child_id))
        let link_pos = sub_texts
            .iter()
            .find(|(t, _, _)| t == &existing_child_id)
            .expect("existing child session ID rendered")
            .1
            .center();
        let _ = run_frame(
            &mut app,
            &snap,
            vec![
                egui::Event::PointerMoved(link_pos),
                egui::Event::PointerButton {
                    pos: link_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: link_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let cur = app.monitor.snapshot();
            if cur.selected_id.as_deref() == Some(existing_child_id.as_str()) && !cur.follow_latest
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let after_click = app.monitor.snapshot();
        assert_eq!(
            after_click.selected_id.as_deref(),
            Some(existing_child_id.as_str()),
            "clicking existing child session ID must select it"
        );
        assert!(
            !after_click.follow_latest,
            "selecting child session must disable follow_latest"
        );
    }

    #[test]
    fn gui_17_unregistered_model_badge_elapsed_time_and_cache_drop_highlight() {
        // 1. format_elapsed_since boundary checks
        let now = DateTime::parse_from_rfc3339("2026-12-02T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(format_elapsed_since(None, now), "-");
        assert_eq!(format_elapsed_since(Some("not-a-timestamp"), now), "-");
        assert_eq!(
            format_elapsed_since(Some("2026-12-02T12:00:05Z"), now),
            "-",
            "future timestamp must return '-'"
        );
        assert_eq!(
            format_elapsed_since(Some("2026-12-02T12:00:00Z"), now),
            "0秒前"
        );
        assert_eq!(
            format_elapsed_since(Some("2026-12-02T11:59:01Z"), now),
            "59秒前"
        );
        assert_eq!(
            format_elapsed_since(Some("2026-12-02T11:59:00Z"), now),
            "1分前"
        );
        assert_eq!(
            format_elapsed_since(Some("2026-12-02T11:00:01Z"), now),
            "59分前"
        );
        assert_eq!(
            format_elapsed_since(Some("2026-12-02T11:00:00Z"), now),
            "1時間0分前"
        );
        assert_eq!(
            format_elapsed_since(Some("2026-12-02T09:57:00Z"), now),
            "2時間3分前"
        );
        assert_eq!(
            format_elapsed_since(Some("2026-12-01T12:00:00Z"), now),
            "1日前"
        );
        assert_eq!(
            format_elapsed_since(Some("2026-11-30T11:00:00Z"), now),
            "2日前"
        );

        // 2. Unregistered model badge & cache drop highlight rendering
        let (_tmp, mut app) = make_test_app();
        let mut snap = sample_snapshot();
        if let Some(a) = snap.analysis.as_mut().map(Arc::make_mut) {
            a.model.model_id = String::new();
            a.model.model_label = "Default model".to_string();
            a.model.raw_model_id = Some(99999);
            a.model.raw_model_slug = Some("MODEL_PLACEHOLDER_M999".to_string());
            a.step_summaries = vec![
                StepSummary {
                    step_index: 1,
                    step_type: "PLANNER".to_string(),
                    source: "full".to_string(),
                    status: "DONE".to_string(),
                    created_at: Some("2026-12-02T11:00:00Z".to_string()),
                    prompt_tokens: 1000,
                    uncached_tokens: 100,
                    cached_tokens: 900, // 90.0%
                    output_tokens: 10,
                    est_tokens: 0,
                    compacted: false,
                    summary: "step-1-baseline".to_string(),
                },
                StepSummary {
                    step_index: 2,
                    step_type: "PLANNER".to_string(),
                    source: "full".to_string(),
                    status: "DONE".to_string(),
                    created_at: Some("2026-12-02T11:01:00Z".to_string()),
                    prompt_tokens: 1000,
                    uncached_tokens: 450,
                    cached_tokens: 550, // 55.0% -> 35.0pt drop, compacted=false
                    output_tokens: 10,
                    est_tokens: 0,
                    compacted: false,
                    summary: "step-2-cache-drop".to_string(),
                },
            ];
        }

        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);
        let palette = Palette::for_mode(ThemeMode::Dark);
        let viewport = egui::vec2(1280.0, 900.0);

        let run_shapes = |app: &mut AgyMonitorApp, s: &MonitorSnapshot| {
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw_input, |ui| {
                app.render_ui(ui, s);
            });
            let shapes = std::mem::take(&mut output.shapes);
            output.textures_delta.clear();
            shapes
        };

        let _ = run_shapes(&mut app, &snap);
        let shapes = run_shapes(&mut app, &snap);
        let texts = collect_rendered_texts(&shapes);

        // Unregistered model ID badge rendered unclipped
        let badge = texts
            .iter()
            .find(|(t, _, _)| t == "未登録 ID: 99999")
            .expect("unregistered model ID badge rendered");
        assert!(
            badge.1.left() >= badge.2.left() - 0.5 && badge.1.right() <= badge.2.right() + 0.5,
            "unregistered model badge clipped: rect={:?}, clip={:?}",
            badge.1,
            badge.2
        );

        // Cache KPI card includes elapsed time label ("| 最終 ")
        assert!(
            texts.iter().any(|(t, _, _)| t.contains("| 最終 ")),
            "expected elapsed time label in cache KPI card"
        );

        // Verify 55.0% (drop) is rendered with palette.warn while 90.0% (baseline) is not
        {
            fn find_text_color(
                shapes: &[egui::epaint::ClippedShape],
                target: &str,
            ) -> Option<egui::Color32> {
                fn walk(shape: &egui::Shape, target: &str) -> Option<egui::Color32> {
                    match shape {
                        egui::Shape::Text(ts) => {
                            if ts.galley.job.text == target {
                                return ts
                                    .galley
                                    .job
                                    .sections
                                    .first()
                                    .map(|sec| sec.format.color)
                                    .filter(|c| *c != egui::Color32::PLACEHOLDER)
                                    .or(Some(ts.fallback_color));
                            }
                            None
                        }
                        egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, target)),
                        _ => None,
                    }
                }
                shapes.iter().find_map(|cs| walk(&cs.shape, target))
            }

            assert_eq!(
                find_text_color(&shapes, "55.0%"),
                Some(palette.warn),
                "cache drop step Hit% must be highlighted in palette.warn"
            );
            assert_ne!(
                find_text_color(&shapes, "90.0%"),
                Some(palette.warn),
                "baseline step Hit% must not be highlighted in palette.warn"
            );
        }

        // Registered model should NOT render the unregistered ID badge
        let normal_snap = sample_snapshot();
        let _ = run_shapes(&mut app, &normal_snap);
        let normal_shapes = run_shapes(&mut app, &normal_snap);
        let normal_texts = collect_rendered_texts(&normal_shapes);
        assert!(
            !normal_texts
                .iter()
                .any(|(t, _, _)| t.starts_with("未登録 ID:")),
            "registered model must not show unregistered ID badge"
        );

        // Fallback model from pbtxt coexisting with unregistered DB ID must still show the badge
        let mut fallback_snap = sample_snapshot();
        if let Some(a) = fallback_snap.analysis.as_mut().map(Arc::make_mut) {
            a.model.model_id = "claude-opus-4-6".to_string();
            a.model.model_label = "Claude Opus 4.6".to_string();
            a.model.raw_model_id = Some(99999);
            a.model.raw_model_slug = None;
        }
        let _ = run_shapes(&mut app, &fallback_snap);
        let fallback_shapes = run_shapes(&mut app, &fallback_snap);
        let fallback_texts = collect_rendered_texts(&fallback_shapes);
        assert!(
            fallback_texts
                .iter()
                .any(|(t, _, _)| t == "Claude Opus 4.6"),
            "fallback model label should still render"
        );
        assert!(
            fallback_texts
                .iter()
                .any(|(t, _, _)| t == "未登録 ID: 99999"),
            "unregistered ID badge must still render when pbtxt fallback model_id is present"
        );
    }

    /// CFG-06: Compact HUD geometry does not overwrite normal_window_size, and autosave_suppressed protects future schema files.
    #[test]
    fn gui_11_compact_hud_protects_normal_window_size_and_future_schema() {
        let (_tmp, mut app) = make_test_app();
        app.saved_normal_size = egui::vec2(1100.0, 760.0);
        app.compact_mode = true;

        // Simulate viewport reporting 380x170 while in compact mode.
        app.record_window_geometry(
            Some(egui::Rect::from_min_size(egui::Pos2::ZERO, COMPACT_SIZE)),
            Some(egui::Rect::from_min_size(
                egui::pos2(50.0, 50.0),
                COMPACT_SIZE,
            )),
            false,
            false,
        );
        assert_eq!(app.saved_normal_size, egui::vec2(1100.0, 760.0));
        assert_eq!(app.to_app_config().normal_window_size, [1100.0, 760.0]);

        // When returning to normal mode, valid normal size updates saved_normal_size.
        app.compact_mode = false;
        app.record_window_geometry(
            Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 840.0),
            )),
            Some(egui::Rect::from_min_size(
                egui::pos2(100.0, 60.0),
                egui::vec2(1280.0, 840.0),
            )),
            false,
            false,
        );
        assert_eq!(app.saved_normal_size, egui::vec2(1280.0, 840.0));
        assert_eq!(app.saved_normal_pos, Some(egui::pos2(100.0, 60.0)));

        // Maximized and minimized viewports must NOT overwrite saved normal size or position.
        app.record_window_geometry(
            Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1920.0, 1040.0),
            )),
            Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1920.0, 1040.0),
            )),
            true,
            false,
        );
        app.record_window_geometry(
            Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            Some(egui::Rect::from_min_size(
                egui::pos2(-32000.0, -32000.0),
                egui::vec2(800.0, 600.0),
            )),
            false,
            true,
        );
        assert_eq!(app.saved_normal_size, egui::vec2(1280.0, 840.0));
        assert_eq!(app.saved_normal_pos, Some(egui::pos2(100.0, 60.0)));

        // When autosave_suppressed is true, flush_config_save must NOT overwrite a v2 file on disk.
        let cfg_dir = TempDir::new().unwrap();
        let cfg_path = cfg_dir.path().join("config.json");
        let future_json = r#"{"schema_version": 2, "future": true}"#;
        std::fs::write(&cfg_path, future_json).unwrap();
        app.config_path = Some(cfg_path.clone());
        app.autosave_suppressed = true;
        app.flush_config_save();
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), future_json);
    }

    /// ALT-01: Alert level transitions, 5pt hysteresis recovery, escalation, and token limit threshold.
    #[test]
    fn gui_12_alert_transitions_hysteresis_and_escalation() {
        let cfg = AlertConfig {
            warn_percent: 70.0,
            danger_percent: 85.0,
            token_limit_threshold: None,
            compaction_alert: true,
            taskbar_flash: true,
        };
        let mut st = AlertState::default();

        // Below warn -> no alert.
        let e = evaluate_session_alert(&mut st, 60.0, 60_000, 0, &cfg, false);
        assert_eq!(e.banner_level, AlertLevel::None);
        assert_eq!(e.attention, None);

        // Normal -> Warning fires Informational.
        let e = evaluate_session_alert(&mut st, 70.0, 70_000, 0, &cfg, false);
        assert_eq!(e.banner_level, AlertLevel::Warning);
        assert_eq!(e.attention, Some(egui::UserAttentionType::Informational));

        // Consecutive frame in Warning -> no re-flash.
        let e = evaluate_session_alert(&mut st, 72.0, 72_000, 0, &cfg, false);
        assert_eq!(e.banner_level, AlertLevel::Warning);
        assert_eq!(e.attention, None);

        // Escalation Warning -> Danger fires Critical.
        let e = evaluate_session_alert(&mut st, 85.0, 85_000, 0, &cfg, false);
        assert_eq!(e.banner_level, AlertLevel::Danger);
        assert_eq!(e.attention, Some(egui::UserAttentionType::Critical));

        // Consecutive frame in Danger -> no re-flash.
        let e = evaluate_session_alert(&mut st, 90.0, 90_000, 0, &cfg, false);
        assert_eq!(e.banner_level, AlertLevel::Danger);
        assert_eq!(e.attention, None);

        // Drop only 3pt below Danger (82%) -> stays armed at Danger, so rising to 86% does NOT re-flash.
        let _ = evaluate_session_alert(&mut st, 82.0, 82_000, 0, &cfg, false);
        let e = evaluate_session_alert(&mut st, 86.0, 86_000, 0, &cfg, false);
        assert_eq!(e.attention, None);

        // Drop 5pt below Danger (80%) -> disarms Danger to Warning; rising back to 85% fires Critical.
        let e = evaluate_session_alert(&mut st, 80.0, 80_000, 0, &cfg, false);
        assert_eq!(e.attention, None);
        let e = evaluate_session_alert(&mut st, 85.0, 85_000, 0, &cfg, false);
        assert_eq!(e.attention, Some(egui::UserAttentionType::Critical));

        // Drop 5pt below Warning (65%) -> disarms to None; rising back to 70% fires Informational.
        let e = evaluate_session_alert(&mut st, 65.0, 65_000, 0, &cfg, false);
        assert_eq!(e.attention, None);
        let e = evaluate_session_alert(&mut st, 70.0, 70_000, 0, &cfg, false);
        assert_eq!(e.attention, Some(egui::UserAttentionType::Informational));

        // Optional token limit threshold exceedance fires Critical even when percent < warn.
        let mut cfg_tok = cfg.clone();
        cfg_tok.token_limit_threshold = Some(100_000);
        let mut st_tok = AlertState::default();
        let e = evaluate_session_alert(&mut st_tok, 40.0, 100_000, 0, &cfg_tok, false);
        assert_eq!(e.banner_level, AlertLevel::Danger);
        assert!(e.token_limit_exceeded);
        assert_eq!(e.attention, Some(egui::UserAttentionType::Critical));
    }

    /// ALT-02: Compaction alert, focused-window flash suppression, and per-session state isolation.
    #[test]
    fn gui_13_alert_compaction_focus_suppression_and_session_isolation() {
        let cfg = AlertConfig::default();
        let mut states: HashMap<String, AlertState> = HashMap::new();

        // Session A initial observation with 1 historical compaction must NOT fire stale alert.
        let e = evaluate_session_alert(
            states.entry("sess-a".to_string()).or_default(),
            40.0,
            40_000,
            1,
            &cfg,
            false,
        );
        assert_eq!(e.attention, None);
        assert_eq!(e.compaction_notice_count, None);

        // Session A compaction count increases 1 -> 2 while unfocused -> Informational.
        let e = evaluate_session_alert(
            states.entry("sess-a".to_string()).or_default(),
            40.0,
            40_000,
            2,
            &cfg,
            false,
        );
        assert_eq!(e.attention, Some(egui::UserAttentionType::Informational));
        assert_eq!(e.compaction_notice_count, Some(2));

        // Same compaction count on next frame -> no attention.
        let e = evaluate_session_alert(
            states.entry("sess-a".to_string()).or_default(),
            40.0,
            40_000,
            2,
            &cfg,
            false,
        );
        assert_eq!(e.attention, None);

        // While window is focused, Danger escalation and new Compaction suppress taskbar attention
        // while still updating banner state.
        let e = evaluate_session_alert(
            states.entry("sess-a".to_string()).or_default(),
            90.0,
            90_000,
            3,
            &cfg,
            true,
        );
        assert_eq!(e.banner_level, AlertLevel::Danger);
        assert_eq!(e.compaction_notice_count, Some(3));
        assert_eq!(e.attention, None);

        // Switch to Session B (independent state) -> triggers Warning while unfocused.
        let e_b = evaluate_session_alert(
            states.entry("sess-b".to_string()).or_default(),
            75.0,
            75_000,
            0,
            &cfg,
            false,
        );
        assert_eq!(e_b.banner_level, AlertLevel::Warning);
        assert_eq!(e_b.attention, Some(egui::UserAttentionType::Informational));

        // Switch back to Session A (still at 90%) -> state was preserved, no duplicate flash.
        let e_a_back = evaluate_session_alert(
            states.entry("sess-a".to_string()).or_default(),
            90.0,
            90_000,
            3,
            &cfg,
            false,
        );
        assert_eq!(e_a_back.banner_level, AlertLevel::Danger);
        assert_eq!(e_a_back.attention, None);
    }

    /// ALT-03: Compact HUD with Danger alert badge and border stays within 380x170.
    #[test]
    fn gui_14_compact_hud_with_danger_alert_stays_within_380x170() {
        let (_tmp, mut app) = make_test_app();
        app.compact_mode = true;
        let mut snap = sample_snapshot();
        if let Some(a) = snap.analysis.as_mut().map(Arc::make_mut) {
            a.used_percent = 92.0;
            a.used_tokens = 184_000;
        }

        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, COMPACT_SIZE)),
            ..Default::default()
        };
        let mut first = ctx.run_ui(raw.clone(), |ui| app.render_ui(ui, &snap));
        first.textures_delta.clear();
        let mut used = egui::Rect::NOTHING;
        let mut out = ctx.run_ui(raw, |ui| {
            app.render_ui(ui, &snap);
            used = ui.min_rect();
        });
        out.textures_delta.clear();
        assert!(used.right() <= COMPACT_SIZE.x + 1.0);
        assert!(used.bottom() <= COMPACT_SIZE.y + 1.0);
        let texts = collect_rendered_texts(&out.shapes);
        assert!(
            texts.iter().any(|(t, _, _)| t == "危険"),
            "compact HUD must display danger alert badge"
        );
    }

    /// ALT-04: Minimized logic-only pass emits RequestUserAttention without UI rendering,
    /// and low warn threshold (5% / <5%) remains recoverable at 0%.
    #[test]
    fn gui_15_minimized_logic_pass_emits_user_attention_and_low_warn_recovers() {
        let (_tmp, mut app) = make_test_app();
        let mut snap = sample_snapshot();
        if let Some(a) = snap.analysis.as_mut().map(Arc::make_mut) {
            a.used_percent = 90.0;
            a.used_tokens = 180_000;
        }

        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        if let Some(vp) = raw.viewports.get_mut(&egui::ViewportId::ROOT) {
            vp.minimized = Some(true);
            vp.focused = Some(false);
        }

        let logic_out = ctx.run_logic(&raw, |ctx| {
            let _ = app.run_logic_pass(ctx, &snap);
        });
        let cmds = logic_out
            .viewport_commands
            .get(&egui::ViewportId::ROOT)
            .cloned()
            .unwrap_or_default();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Critical)
            )),
            "minimized logic pass must emit RequestUserAttention(Critical)"
        );

        // Low warn threshold (5%) recovers at 0% and re-triggers on next exceedance.
        let cfg = AlertConfig {
            warn_percent: 5.0,
            danger_percent: 10.0,
            token_limit_threshold: None,
            compaction_alert: true,
            taskbar_flash: true,
        };
        let mut st = AlertState::default();
        let e1 = evaluate_session_alert(&mut st, 5.5, 5_500, 0, &cfg, false);
        assert_eq!(e1.attention, Some(egui::UserAttentionType::Informational));
        let e_recover = evaluate_session_alert(&mut st, 0.0, 0, 0, &cfg, false);
        assert_eq!(e_recover.attention, None);
        let e2 = evaluate_session_alert(&mut st, 5.2, 5_200, 0, &cfg, false);
        assert_eq!(e2.attention, Some(egui::UserAttentionType::Informational));
    }

    #[test]
    fn gui_22_cli_override_does_not_write_back_to_config() {
        let (_tmp, mut app) = make_test_app();
        let cfg_dir = tempfile::TempDir::new().unwrap();
        let cfg_path = cfg_dir.path().join("config.json");
        app.config_path = Some(cfg_path.clone());

        // Simulate launching with `--compact --always-on-top` when saved config had both false.
        app.persisted_compact_mode = false;
        app.persisted_always_on_top = false;
        app.compact_mode = true;
        app.always_on_top = true;
        app.cli_compact_override = true;
        app.cli_always_on_top_override = true;

        // Changing another setting and flushing config save must NOT write back CLI overrides.
        app.theme_mode = ThemeMode::Light;
        app.flush_config_save();

        let reloaded = crate::config::load_config_from_path(&cfg_path);
        assert_eq!(reloaded.config.theme_mode, ThemeMode::Light);
        assert!(
            !reloaded.config.compact_mode,
            "CLI --compact override must not be written back to config.json"
        );
        assert!(
            !reloaded.config.always_on_top,
            "CLI --always-on-top override must not be written back to config.json"
        );

        // Explicit user toggle clears the override and persists the new user choice.
        let ctx = egui::Context::default();
        app.toggle_always_on_top(&ctx);
        assert!(!app.always_on_top);
        assert!(!app.cli_always_on_top_override);
        app.toggle_always_on_top(&ctx);
        assert!(app.always_on_top);
        app.flush_config_save();

        let reloaded2 = crate::config::load_config_from_path(&cfg_path);
        assert!(reloaded2.config.always_on_top);
        assert!(!reloaded2.config.compact_mode);
    }

    #[test]
    fn gui_23_export_save_writes_file_and_blocks_gemini_dir() {
        let (tmp_gemini, mut app) = make_test_app();
        let ctx = egui::Context::default();

        // 1. Reject saving inside gemini_root.
        app.export_dir_override = Some(tmp_gemini.path().join("exports"));
        app.save_export(&ctx, "session_test", "md", "# test");
        let (msg, is_error, _) = app.export_notice.as_ref().expect("error notice expected");
        assert!(*is_error);
        assert!(msg.contains("禁止"));

        // 2. Succeed saving outside gemini_root and display path in notice.
        let out_dir = tempfile::TempDir::new().unwrap();
        app.export_dir_override = Some(out_dir.path().to_path_buf());
        app.save_export(&ctx, "session_test", "md", "# exported");
        let (msg, is_error, _) = app.export_notice.as_ref().expect("success notice expected");
        assert!(!*is_error);
        assert!(msg.starts_with("保存しました: "));
        let saved_path = PathBuf::from(msg.trim_start_matches("保存しました: "));
        assert!(saved_path.is_file());
        assert_eq!(std::fs::read_to_string(&saved_path).unwrap(), "# exported");
    }

    fn wait_for_monitor_state<F>(handle: &MonitorHandle, mut pred: F) -> MonitorSnapshot
    where
        F: FnMut(&MonitorSnapshot) -> bool,
    {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let snap = handle.snapshot();
            if pred(&snap) {
                return snap;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for MonitorHandle snapshot state"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn click_events(pos: egui::Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    fn key_press_event(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    /// GUI-18: Step type filter + keyword search composite filtering, row selection,
    /// collapsible detail preview (full summary, timestamp, token breakdown, Hit%), and clear.
    #[test]
    fn gui_18_steps_filter_search_and_collapsible_preview() {
        let (_tmp, mut app) = make_test_app();
        let mut snap = sample_snapshot();
        let long_summary = format!("LONG_PREVIEW_HEAD_{}_LONG_PREVIEW_TAIL", "x".repeat(140));
        if let Some(a) = snap.analysis.as_mut().map(Arc::make_mut) {
            a.step_summaries = vec![
                StepSummary {
                    step_index: 0,
                    step_type: "USER_INPUT".to_string(),
                    source: "USER".to_string(),
                    status: "DONE".to_string(),
                    created_at: Some("2026-11-22T14:55:00Z".to_string()),
                    prompt_tokens: 0,
                    uncached_tokens: 0,
                    cached_tokens: 0,
                    output_tokens: 0,
                    est_tokens: 100,
                    compacted: false,
                    summary: "alpha user prompt".to_string(),
                },
                StepSummary {
                    step_index: 1,
                    step_type: "PLANNER_RESPONSE".to_string(),
                    source: "MODEL".to_string(),
                    status: "DONE".to_string(),
                    created_at: Some("2026-11-22T14:56:00Z".to_string()),
                    prompt_tokens: 120_000,
                    uncached_tokens: 20_000,
                    cached_tokens: 100_000,
                    output_tokens: 1_200,
                    est_tokens: 1_200,
                    compacted: false,
                    summary: long_summary.clone(),
                },
                StepSummary {
                    step_index: 2,
                    step_type: "GENERIC".to_string(),
                    source: "TOOL".to_string(),
                    status: "DONE".to_string(),
                    created_at: Some("2026-11-22T14:57:00Z".to_string()),
                    prompt_tokens: 0,
                    uncached_tokens: 0,
                    cached_tokens: 0,
                    output_tokens: 0,
                    est_tokens: 500,
                    compacted: false,
                    summary: "alpha tool output".to_string(),
                },
                StepSummary {
                    step_index: 3,
                    step_type: "CHECKPOINT".to_string(),
                    source: "SYSTEM".to_string(),
                    status: "DONE".to_string(),
                    created_at: Some("2026-11-22T14:58:00Z".to_string()),
                    prompt_tokens: 0,
                    uncached_tokens: 0,
                    cached_tokens: 0,
                    output_tokens: 0,
                    est_tokens: 200,
                    compacted: true,
                    summary: "compaction summary".to_string(),
                },
            ];
        }

        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);
        let viewport = egui::vec2(1400.0, 1200.0);

        let run_frame = |app: &mut AgyMonitorApp, events: Vec<egui::Event>| {
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw_input, |ui| {
                app.render_ui(ui, &snap);
            });
            let texts = collect_rendered_texts(&output.shapes);
            output.textures_delta.clear();
            texts
        };

        // Initial settle: all 4 rows present
        let _ = run_frame(&mut app, vec![]);
        let texts_all = run_frame(&mut app, vec![]);
        assert!(texts_all.iter().any(|(t, _, _)| t == "alpha user prompt"));
        assert!(texts_all.iter().any(|(t, _, _)| t == "alpha tool output"));
        assert!(texts_all.iter().any(|(t, _, _)| t == "compaction summary"));

        // Composite filter: Tool + keyword "alpha" -> only step 2 ("alpha tool output") matches
        app.step_type_filter = StepTypeFilter::Tool;
        app.step_search_query = "alpha".to_string();
        let texts_tool = run_frame(&mut app, vec![]);
        assert!(texts_tool.iter().any(|(t, _, _)| t == "alpha tool output"));
        assert!(!texts_tool.iter().any(|(t, _, _)| t == "alpha user prompt"));
        assert!(!texts_tool.iter().any(|(t, _, _)| t == "compaction summary"));
        assert!(
            texts_tool
                .iter()
                .any(|(t, _, _)| t == "絞り込み結果: 1 / 4 件")
        );

        // Compaction-only filter without keyword -> only step 3
        app.step_type_filter = StepTypeFilter::CompactionOnly;
        app.step_search_query.clear();
        let texts_comp = run_frame(&mut app, vec![]);
        assert!(texts_comp.iter().any(|(t, _, _)| t == "compaction summary"));
        assert!(!texts_comp.iter().any(|(t, _, _)| t == "alpha tool output"));

        // Switch to Planner filter and click Step# 1 to open full detail preview
        app.step_type_filter = StepTypeFilter::Planner;
        let texts_planner = run_frame(&mut app, vec![]);
        let header_y = texts_planner
            .iter()
            .find(|(t, _, _)| t == "Step#")
            .expect("Step# header")
            .1
            .bottom();
        let step1_pos = texts_planner
            .iter()
            .find(|(t, r, _)| t == "1" && r.left() >= 280.0 && r.top() > header_y)
            .expect("Step# 1 button below header")
            .1
            .center();
        let _ = run_frame(&mut app, click_events(step1_pos));
        let texts_preview = run_frame(&mut app, vec![]);
        assert_eq!(
            app.selected_step,
            Some((snap.selected_id.clone().unwrap(), 1))
        );
        assert!(
            texts_preview
                .iter()
                .any(|(t, _, _)| t.contains("Step #1 詳細プレビュー (PLANNER_RESPONSE)")),
            "preview header must render"
        );
        assert!(
            texts_preview
                .iter()
                .any(|(t, _, _)| t.contains("LONG_PREVIEW_TAIL")),
            "preview must show untruncated full summary"
        );
        assert!(
            texts_preview
                .iter()
                .any(|(t, _, _)| t.contains("Prompt: 120.0k") && t.contains("Cached: 100.0k")),
            "preview must show token breakdown"
        );
        assert!(
            texts_preview
                .iter()
                .any(|(t, _, _)| t.contains("Hit%: 83.3%")),
            "preview must show Hit%"
        );

        // Collapse preview by clicking its toggle header
        let toggle_pos = texts_preview
            .iter()
            .find(|(t, _, _)| t.contains("Step #1 詳細プレビュー"))
            .expect("preview toggle button")
            .1
            .center();
        let _ = run_frame(&mut app, click_events(toggle_pos));
        let texts_collapsed = run_frame(&mut app, vec![]);
        assert!(!app.step_preview_open);
        assert!(
            !texts_collapsed
                .iter()
                .any(|(t, _, _)| t.contains("LONG_PREVIEW_TAIL")),
            "collapsed preview must hide body"
        );
    }

    /// GUI-19: Sidebar Surface filter toggles, pinned session group at top,
    /// missing pinned IDs ignored, filters apply to pinned sessions, unpin, and 50-pin cap.
    #[test]
    fn gui_19_sidebar_surface_filter_and_pinned_group() {
        let (_tmp, mut app) = make_test_app();
        let mut snap = sample_snapshot();
        let template = snap.index.roots[0].summary.clone();

        let make_root = |id: &str, title: &str, surface: Surface, mtime: i64| SessionTreeNode {
            summary: SessionSummary {
                conversation_id: id.to_string(),
                display_title: title.to_string(),
                surface,
                effective_mtime_ms: mtime,
                model_label: String::new(),
                ..template.clone()
            },
            children: vec![],
        };

        let n_app = make_root("id-app", "App Session One", Surface::App, 3000);
        let n_cli = make_root("id-cli", "CLI Session Two", Surface::Cli, 2000);
        let n_ide = make_root("id-ide", "IDE Session Three", Surface::Ide, 1000);

        let idx = Arc::make_mut(&mut snap.index);
        idx.by_id.clear();
        idx.by_id
            .insert("id-app".to_string(), n_app.summary.clone());
        idx.by_id
            .insert("id-cli".to_string(), n_cli.summary.clone());
        idx.by_id
            .insert("id-ide".to_string(), n_ide.summary.clone());
        idx.roots = vec![n_app, n_cli, n_ide];
        snap.selected_id = Some("id-app".to_string());

        // Pre-seed a non-existent pinned ID to verify it is ignored cleanly at render time
        app.pinned_session_ids = vec!["non-existent-id".to_string()];

        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);
        let viewport = egui::vec2(1280.0, 820.0);

        let run_frame = |app: &mut AgyMonitorApp, events: Vec<egui::Event>| {
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw_input, |ui| {
                app.render_ui(ui, &snap);
            });
            let texts = collect_rendered_texts(&output.shapes);
            output.textures_delta.clear();
            texts
        };

        let _ = run_frame(&mut app, vec![]);
        let texts_init = run_frame(&mut app, vec![]);
        // Missing pinned ID must not create a "ピン留め" header
        assert!(!texts_init.iter().any(|(t, _, _)| t.starts_with("ピン留め")));
        assert!(
            texts_init
                .iter()
                .any(|(t, _, _)| t.contains("App Session One"))
        );
        assert!(
            texts_init
                .iter()
                .any(|(t, _, _)| t.contains("CLI Session Two"))
        );
        assert!(
            texts_init
                .iter()
                .any(|(t, _, _)| t.contains("IDE Session Three"))
        );

        // Pin "id-ide" (originally 3rd) -> must move above "id-app" under "ピン留め (1)"
        assert_eq!(app.toggle_pin("id-ide"), PinToggleResult::Pinned);
        assert!(app.config_dirty_since.is_some());
        let texts_pinned = run_frame(&mut app, vec![]);
        assert!(texts_pinned.iter().any(|(t, _, _)| t == "ピン留め (1)"));
        let y_ide = texts_pinned
            .iter()
            .find(|(t, r, _)| r.left() < 290.0 && t.contains("IDE Session Three"))
            .expect("pinned IDE session")
            .1
            .top();
        let y_app = texts_pinned
            .iter()
            .find(|(t, r, _)| r.left() < 290.0 && t.contains("App Session One"))
            .expect("normal App session")
            .1
            .top();
        assert!(
            y_ide < y_app,
            "pinned session ({y_ide}) must render above normal list ({y_app})"
        );
        // Pinned root must not be duplicated in normal list
        let ide_count = texts_pinned
            .iter()
            .filter(|(t, r, _)| r.left() < 290.0 && t.contains("IDE Session Three"))
            .count();
        assert_eq!(ide_count, 1, "pinned root must not appear twice");

        // Toggle off IDE surface -> pinned IDE session must also be filtered out
        let ide_btn = texts_pinned
            .iter()
            .find(|(t, r, _)| r.left() < 290.0 && t == "IDE")
            .expect("IDE surface toggle")
            .1
            .center();
        let _ = run_frame(&mut app, click_events(ide_btn));
        let texts_no_ide = run_frame(&mut app, vec![]);
        assert!(!app.surface_enabled(Surface::Ide));
        assert!(
            !texts_no_ide
                .iter()
                .any(|(t, r, _)| r.left() < 290.0 && t.contains("IDE Session Three")),
            "surface filter must also apply to pinned sessions"
        );
        assert!(
            !texts_no_ide
                .iter()
                .any(|(t, r, _)| r.left() < 290.0 && t.starts_with("ピン留め"))
        );

        // Re-enable IDE and apply search query -> search query applies to pinned too
        app.surface_filter[surface_index(Surface::Ide)] = true;
        app.search_query = "CLI".to_string();
        let texts_search = run_frame(&mut app, vec![]);
        assert!(
            texts_search
                .iter()
                .any(|(t, r, _)| r.left() < 290.0 && t.contains("CLI Session Two"))
        );
        assert!(
            !texts_search
                .iter()
                .any(|(t, r, _)| r.left() < 290.0 && t.contains("IDE Session Three"))
        );
        app.search_query.clear();

        // Pinning a subagent child while parent is expanded must not duplicate the child row
        // (neither when only child is pinned nor when both parent and child are pinned).
        let mut snap_with_child = snap.clone();
        let child_sub = SessionSummary {
            conversation_id: "id-app-child".to_string(),
            display_title: "App Subagent Child".to_string(),
            surface: Surface::App,
            effective_mtime_ms: 2500,
            parent_conversation_id: "id-app".to_string(),
            is_subagent: true,
            nesting_depth: 1,
            model_label: String::new(),
            ..template
        };
        let child_idx = Arc::make_mut(&mut snap_with_child.index);
        child_idx
            .by_id
            .insert("id-app-child".to_string(), child_sub.clone());
        child_idx.roots[0].children.push(child_sub);
        app.expanded_roots.insert("id-app".to_string());
        app.pinned_session_ids = vec!["id-app-child".to_string()];

        let run_child_frame = |app: &mut AgyMonitorApp| {
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw_input, |ui| {
                app.render_ui(ui, &snap_with_child);
            });
            let texts = collect_rendered_texts(&output.shapes);
            output.textures_delta.clear();
            texts
        };

        let texts_pinned_child = run_child_frame(&mut app);
        let child_render_count = texts_pinned_child
            .iter()
            .filter(|(t, r, _)| r.left() < 290.0 && t.contains("App Subagent Child"))
            .count();
        assert_eq!(
            child_render_count, 1,
            "pinned child must render once in Pinned group and not duplicate under expanded parent"
        );
        let visible_ids = app.visible_sidebar_session_ids(&snap_with_child);
        assert_eq!(
            visible_ids
                .iter()
                .filter(|id| id.as_str() == "id-app-child")
                .count(),
            1,
            "visible_sidebar_session_ids must not duplicate pinned child"
        );

        // Both parent and child pinned -> still rendered once each without duplication
        app.pinned_session_ids = vec!["id-app".to_string(), "id-app-child".to_string()];
        let texts_both_pinned = run_child_frame(&mut app);
        let child_render_count_both = texts_both_pinned
            .iter()
            .filter(|(t, r, _)| r.left() < 290.0 && t.contains("App Subagent Child"))
            .count();
        assert_eq!(
            child_render_count_both, 1,
            "pinned child must not duplicate inside Pinned group when parent is also pinned"
        );
        assert_eq!(
            app.visible_sidebar_session_ids(&snap_with_child)
                .iter()
                .filter(|id| id.as_str() == "id-app-child")
                .count(),
            1
        );

        // Fill pins to 50 -> further pin attempts rejected
        app.pinned_session_ids = (0..MAX_PINNED_SESSIONS)
            .map(|i| format!("dummy-pin-{i}"))
            .collect();
        assert_eq!(app.toggle_pin("id-app"), PinToggleResult::LimitReached);
        assert_eq!(app.pinned_session_ids.len(), MAX_PINNED_SESSIONS);
    }

    /// GUI-20: Keyboard shortcuts fire normally (Ctrl+F, Ctrl+Shift+M, F5, Ctrl+R, Space, Up/Down)
    /// and Space / Up / Down are suppressed while a text input has keyboard focus.
    #[test]
    fn gui_20_keyboard_shortcuts_fire_and_suppress_during_text_input() {
        let tmp = TempDir::new().unwrap();
        let id1 = "11111111-1111-1111-1111-111111111111".to_string();
        let id2 = "22222222-2222-2222-2222-222222222222".to_string();
        let child1 = "33333333-3333-3333-3333-333333333333".to_string();
        for (id, title) in [
            (&id1, "First Session"),
            (&id2, "Second Session"),
            (&child1, "Pinned Child Session"),
        ] {
            let logs = tmp
                .path()
                .join("antigravity")
                .join("brain")
                .join(id)
                .join(".system_generated")
                .join("logs");
            std::fs::create_dir_all(&logs).unwrap();
            std::fs::write(
                logs.join("transcript.jsonl"),
                format!(
                    "{{\"step_index\":0,\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-02T10:00:00Z\",\"content\":\"{title}\"}}\n"
                ),
            )
            .unwrap();
        }

        let paths = GeminiPaths::from_gemini_dir(tmp.path());
        let gemini_root = paths.gemini_dir.clone();
        let notify_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let notify_clone = Arc::clone(&notify_count);
        let mut config = MonitorConfig::new(paths);
        config.poll_interval = Duration::from_secs(60);
        config.notify = Some(Arc::new(move || {
            notify_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        let monitor = MonitorHandle::try_start(config).expect("failed to start monitor handle");

        let wait_for_notify_above = |threshold: usize| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let current = notify_count.load(std::sync::atomic::Ordering::SeqCst);
                if current > threshold {
                    return current;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for monitor notify count > {threshold}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        // Wait until initial poll completes
        let _ = wait_for_monitor_state(&monitor, |s| s.last_updated_at.is_some());

        let mut app = AgyMonitorApp {
            monitor,
            main_tab: MainTab::Realtime,
            detail_tab: DetailTab::Steps,
            steps_newest_first: true,
            step_type_filter: StepTypeFilter::All,
            step_search_query: String::new(),
            selected_step: None,
            step_preview_open: true,
            theme_mode: ThemeMode::Dark,
            always_on_top: false,
            compact_mode: false,
            persisted_always_on_top: false,
            persisted_compact_mode: false,
            cli_always_on_top_override: false,
            cli_compact_override: false,
            saved_normal_size: egui::vec2(
                crate::config::DEFAULT_NORMAL_SIZE[0],
                crate::config::DEFAULT_NORMAL_SIZE[1],
            ),
            saved_normal_pos: None,
            sidebar_width: crate::config::DEFAULT_SIDEBAR_WIDTH,
            poll_interval_secs: crate::config::DEFAULT_POLL_INTERVAL_SECS,
            alert_config: AlertConfig::default(),
            pinned_session_ids: Vec::new(),
            alert_states: HashMap::new(),
            settings_open: false,
            config_path: None,
            gemini_root,
            autosave_suppressed: false,
            config_status_message: None,
            config_dirty_since: None,
            project_filter: String::new(),
            surface_filter: [true; 4],
            search_query: String::new(),
            focus_sidebar_search: false,
            expanded_roots: HashSet::new(),
            copied_until: None,
            export_dir_override: None,
            export_notice: None,
            usage_view_state: UsageViewState::default(),
            phase2_initialized: false,
            frame_snapshot: None,
        };

        // Construct deterministic snapshot with id1 above id2
        let mut snap = sample_snapshot();
        let template = snap.index.roots[0].summary.clone();
        let s1 = SessionSummary {
            conversation_id: id1.clone(),
            display_title: "First Session".to_string(),
            effective_mtime_ms: 2000,
            ..template.clone()
        };
        let s2 = SessionSummary {
            conversation_id: id2.clone(),
            display_title: "Second Session".to_string(),
            effective_mtime_ms: 1000,
            ..template.clone()
        };
        let c1 = SessionSummary {
            conversation_id: child1.clone(),
            display_title: "Pinned Child Session".to_string(),
            effective_mtime_ms: 1500,
            parent_conversation_id: id1.clone(),
            is_subagent: true,
            nesting_depth: 1,
            ..template
        };
        let idx = Arc::make_mut(&mut snap.index);
        idx.by_id.clear();
        idx.by_id.insert(id1.clone(), s1.clone());
        idx.by_id.insert(id2.clone(), s2.clone());
        idx.by_id.insert(child1.clone(), c1.clone());
        idx.roots = vec![
            SessionTreeNode {
                summary: s1,
                children: vec![c1],
            },
            SessionTreeNode {
                summary: s2,
                children: vec![],
            },
        ];
        snap.selected_id = Some(id1.clone());
        snap.paused = false;

        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);
        let viewport = egui::vec2(1280.0, 820.0);

        let run_frame = |app: &mut AgyMonitorApp, s: &MonitorSnapshot, events: Vec<egui::Event>| {
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw_input, |ui| {
                app.render_ui(ui, s);
            });
            output.textures_delta.clear();
        };

        // Settle frame (no focus)
        run_frame(&mut app, &snap, vec![]);
        assert!(!ctx.egui_wants_keyboard_input());

        // 1. Space toggles paused when no text input is focused
        run_frame(
            &mut app,
            &snap,
            vec![key_press_event(egui::Key::Space, egui::Modifiers::NONE)],
        );
        let live_after_space = wait_for_monitor_state(&app.monitor, |s| s.paused);
        assert!(live_after_space.paused);
        snap.paused = true;

        // 2. Down moves selection from id1 to id2
        run_frame(
            &mut app,
            &snap,
            vec![key_press_event(egui::Key::ArrowDown, egui::Modifiers::NONE)],
        );
        let live_after_down = wait_for_monitor_state(&app.monitor, |s| {
            s.selected_id.as_deref() == Some(id2.as_str())
        });
        assert_eq!(live_after_down.selected_id.as_deref(), Some(id2.as_str()));
        assert!(!live_after_down.follow_latest);
        snap.selected_id = Some(id2.clone());

        // 3. Up moves selection back from id2 to id1
        run_frame(
            &mut app,
            &snap,
            vec![key_press_event(egui::Key::ArrowUp, egui::Modifiers::NONE)],
        );
        let live_after_up = wait_for_monitor_state(&app.monitor, |s| {
            s.selected_id.as_deref() == Some(id1.as_str())
        });
        assert_eq!(live_after_up.selected_id.as_deref(), Some(id1.as_str()));
        snap.selected_id = Some(id1.clone());

        // 3b. With child1 pinned and parent id1 expanded, Down/Up traverses [child1, id1, id2] without oscillation
        app.pinned_session_ids = vec![child1.clone()];
        app.expanded_roots.insert(id1.clone());
        assert_eq!(
            app.visible_sidebar_session_ids(&snap),
            vec![child1.clone(), id1.clone(), id2.clone()]
        );
        snap.selected_id = Some(child1.clone());
        run_frame(
            &mut app,
            &snap,
            vec![key_press_event(egui::Key::ArrowDown, egui::Modifiers::NONE)],
        );
        let live_step1 = wait_for_monitor_state(&app.monitor, |s| {
            s.selected_id.as_deref() == Some(id1.as_str())
        });
        assert_eq!(live_step1.selected_id.as_deref(), Some(id1.as_str()));
        snap.selected_id = Some(id1.clone());

        run_frame(
            &mut app,
            &snap,
            vec![key_press_event(egui::Key::ArrowDown, egui::Modifiers::NONE)],
        );
        let live_step2 = wait_for_monitor_state(&app.monitor, |s| {
            s.selected_id.as_deref() == Some(id2.as_str())
        });
        assert_eq!(live_step2.selected_id.as_deref(), Some(id2.as_str()));
        snap.selected_id = Some(id2.clone());

        run_frame(
            &mut app,
            &snap,
            vec![key_press_event(egui::Key::ArrowUp, egui::Modifiers::NONE)],
        );
        let live_back1 = wait_for_monitor_state(&app.monitor, |s| {
            s.selected_id.as_deref() == Some(id1.as_str())
        });
        assert_eq!(live_back1.selected_id.as_deref(), Some(id1.as_str()));
        snap.selected_id = Some(id1.clone());

        run_frame(
            &mut app,
            &snap,
            vec![key_press_event(egui::Key::ArrowUp, egui::Modifiers::NONE)],
        );
        let live_back2 = wait_for_monitor_state(&app.monitor, |s| {
            s.selected_id.as_deref() == Some(child1.as_str())
        });
        assert_eq!(live_back2.selected_id.as_deref(), Some(child1.as_str()));
        app.pinned_session_ids.clear();
        app.expanded_roots.clear();
        snap.selected_id = Some(id1.clone());

        // 4. Ctrl+Shift+M toggles compact mode on and off
        run_frame(
            &mut app,
            &snap,
            vec![key_press_event(
                egui::Key::M,
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
            )],
        );
        assert!(app.compact_mode);
        run_frame(
            &mut app,
            &snap,
            vec![key_press_event(
                egui::Key::M,
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
            )],
        );
        assert!(!app.compact_mode);

        // 5. F5 and Ctrl+R trigger manual refresh (notify count increments)
        let notifies_before = notify_count.load(std::sync::atomic::Ordering::SeqCst);
        run_frame(
            &mut app,
            &snap,
            vec![key_press_event(egui::Key::F5, egui::Modifiers::NONE)],
        );
        let notifies_after_f5 = wait_for_notify_above(notifies_before);
        run_frame(
            &mut app,
            &snap,
            vec![key_press_event(egui::Key::R, egui::Modifiers::COMMAND)],
        );
        let _ = wait_for_notify_above(notifies_after_f5);

        // 6. Ctrl+F focuses sidebar search input
        run_frame(
            &mut app,
            &snap,
            vec![key_press_event(egui::Key::F, egui::Modifiers::COMMAND)],
        );
        run_frame(&mut app, &snap, vec![]);
        assert!(
            ctx.egui_wants_keyboard_input(),
            "Ctrl+F must focus sidebar search input"
        );

        // 7. While text input is focused, Space and Down must be suppressed
        let paused_before = app.monitor.snapshot().paused;
        let selected_before = app.monitor.snapshot().selected_id.clone();
        run_frame(
            &mut app,
            &snap,
            vec![
                key_press_event(egui::Key::Space, egui::Modifiers::NONE),
                key_press_event(egui::Key::ArrowDown, egui::Modifiers::NONE),
            ],
        );
        // Send a barrier RefreshNow and wait for it to process so any spurious commands would have run
        let barrier_before = notify_count.load(std::sync::atomic::Ordering::SeqCst);
        app.monitor.send(MonitorCommand::RefreshNow);
        let _ = wait_for_notify_above(barrier_before);
        let after_barrier = app.monitor.snapshot();
        assert_eq!(
            after_barrier.paused, paused_before,
            "Space must not toggle pause while text input is focused"
        );
        assert_eq!(
            after_barrier.selected_id, selected_before,
            "Down must not change selection while text input is focused"
        );
    }

    /// GUI-21: Expanding the step detail preview in narrow viewports preserves all 3 detail tabs,
    /// keeps the steps table >= 80pt visible, and renders the preview panel without clipping.
    #[test]
    fn gui_21_narrow_viewport_step_preview_keeps_table_and_tabs_unclipped() {
        let mut snap = sample_snapshot_with_60_steps();
        let root_id = snap.selected_id.clone().unwrap();
        let short_title = "狭幅ペイン検証";
        let idx = Arc::make_mut(&mut snap.index);
        if let Some(s) = idx.by_id.get_mut(&root_id) {
            s.display_title = short_title.to_string();
        }
        if let Some(node) = idx.roots.first_mut() {
            node.summary.display_title = short_title.to_string();
        }
        if let Some(a) = snap.analysis.as_mut().map(Arc::make_mut)
            && let Some(last) = a.step_summaries.last_mut()
        {
            last.summary = "NARROW_PREVIEW_FULL_TEXT_MARKER".to_string();
        }

        for viewport in [egui::vec2(580.0, 620.0), egui::vec2(620.0, 660.0)] {
            let (_tmp, mut app) = make_test_app();
            app.selected_step = Some((root_id.clone(), 59));
            app.step_preview_open = true;

            let ctx = egui::Context::default();
            install_japanese_fonts(&ctx);
            apply_theme(&ctx, ThemeMode::Dark);

            let run_frame = |app: &mut AgyMonitorApp| {
                let raw_input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(raw_input, |ui| {
                    app.render_ui(ui, &snap);
                });
                let texts = collect_rendered_texts(&output.shapes);
                output.textures_delta.clear();
                texts
            };

            let _ = run_frame(&mut app);
            let texts = run_frame(&mut app);

            for tab_label in [
                "ステップ明細 (60)",
                "重いツール Top 15 (1)",
                "サブエージェント (0)",
            ] {
                let (_, rect, clip) = texts
                    .iter()
                    .find(|(t, _, _)| t == tab_label)
                    .unwrap_or_else(|| {
                        let rendered: Vec<&str> = texts.iter().map(|(t, _, _)| t.as_str()).collect();
                        panic!(
                            "missing detail tab '{tab_label}' at viewport {viewport:?}; rendered={rendered:?}"
                        )
                    });
                assert!(
                    rect.top() >= clip.top() - 0.5 && rect.bottom() <= clip.bottom() + 0.5,
                    "tab '{tab_label}' clipped at {viewport:?}: rect={rect:?}, clip={clip:?}"
                );
            }

            let (_, step59_rect, step59_clip) = texts
                .iter()
                .find(|(t, r, _)| t == "59" && r.left() >= 280.0)
                .unwrap_or_else(|| panic!("expected Step# 59 visible at {viewport:?}"));
            assert!(
                step59_clip.height() >= 80.0,
                "steps table height too small with preview open at {viewport:?}: {}",
                step59_clip.height()
            );
            assert!(
                step59_rect.top() >= step59_clip.top() - 0.5
                    && step59_rect.bottom() <= step59_clip.bottom() + 0.5,
                "Step# 59 clipped at {viewport:?}"
            );

            assert!(
                texts
                    .iter()
                    .any(|(t, _, _)| t.contains("Step #59 詳細プレビュー")),
                "preview header must be visible at {viewport:?}"
            );
            assert!(
                texts
                    .iter()
                    .any(|(t, _, _)| t.contains("NARROW_PREVIEW_FULL_TEXT_MARKER")),
                "preview body must be visible at {viewport:?}"
            );
        }
    }

    #[test]
    fn gui_24_frame_snapshot_reuses_within_frame_and_refreshes_next_frame() {
        let (_tmp, mut app) = make_test_app();
        let ctx = egui::Context::default();

        // Frame 1: logic() caches the snapshot (paused = false) and ui() consumes it.
        let _ = wait_for_monitor_state(&app.monitor, |s| !s.paused);
        app.run_frame_logic(&ctx);
        assert!(app.frame_snapshot.is_some());

        // Mutate monitor state (paused = true) AFTER logic() of frame 1.
        app.monitor.send(MonitorCommand::SetPaused(true));
        let _ = wait_for_monitor_state(&app.monitor, |s| s.paused);

        // ui() of frame 1 consumes the cached snapshot (still paused = false) and clears cache.
        let frame1_snap = app.take_frame_snapshot();
        assert!(!frame1_snap.paused);
        assert!(app.frame_snapshot.is_none());

        // Frame 2: next logic() + ui() observes the updated snapshot (paused = true).
        app.run_frame_logic(&ctx);
        let frame2_snap = app.take_frame_snapshot();
        assert!(frame2_snap.paused);
        assert!(app.frame_snapshot.is_none());

        // Fallback when ui() runs without preceding logic() still fetches fresh state.
        app.monitor.send(MonitorCommand::SetPaused(false));
        let _ = wait_for_monitor_state(&app.monitor, |s| !s.paused);
        let fallback_snap = app.take_frame_snapshot();
        assert!(!fallback_snap.paused);

        // contains_ignore_case handles ASCII fast-path and Unicode fallback identically.
        assert!(contains_ignore_case("Claude Opus 4.6 (High)", "opus 4.6"));
        assert!(!contains_ignore_case("short", "longer-needle"));
        assert!(contains_ignore_case("日本語Test文字列", "test文字"));
        assert!(contains_ignore_case("anything", ""));
    }
}
