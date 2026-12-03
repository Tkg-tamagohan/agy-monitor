use std::path::{Path, PathBuf};

use agy_core::analyzer::CustomizationBreakdown;
use agy_core::customizations::{
    CustomizationInventory, CustomizationItem, CustomizationKind, LoadTiming,
};
use agy_core::usage::{
    AggregatedToolUsage, DailyUsagePoint, UsageBreakdownRow, UsagePeriod, UsageReport,
    UsageSessionRow,
};
use chrono::{Days, Local, NaiveDate};
use eframe::egui;
use egui_plot::{Corner, HoverPosition, Legend, Line, Plot, PlotPoints, Points};

use crate::theme::Palette;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase2SubTab {
    UsageStats,
    Customizations,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakdownSortColumn {
    Label,
    Sessions,
    InputTokens,
    CachedTokens,
    OutputTokens,
    Compactions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakdownSortState {
    pub column: BreakdownSortColumn,
    pub ascending: bool,
}

impl Default for BreakdownSortState {
    fn default() -> Self {
        Self {
            column: BreakdownSortColumn::InputTokens,
            ascending: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrilldownTarget {
    Model { key: String, label: String },
    Project { key: String, label: String },
    Surface { key: String, label: String },
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ProjectScanContext<'a> {
    pub selected_project_root: Option<&'a Path>,
    pub project_customizations: Option<&'a CustomizationInventory>,
    pub project_customizations_root: Option<&'a Path>,
    pub project_customizations_loading: bool,
}

#[derive(Debug, Clone)]
pub struct UsageViewState {
    pub sub_tab: Phase2SubTab,
    pub selected_period: UsagePeriod,
    pub custom_range_active: bool,
    pub custom_start_input: String,
    pub custom_end_input: String,
    pub custom_range_error: Option<String>,
    pub project_filter: String,
    pub selected_project_key: Option<String>,
    pub model_sort: BreakdownSortState,
    pub project_sort: BreakdownSortState,
    pub surface_sort: BreakdownSortState,
    pub drilldown: Option<DrilldownTarget>,
    pub customization_search: String,
    pub timing_filter: Option<LoadTiming>,
    pub kind_filter: Option<CustomizationKind>,
}

impl Default for UsageViewState {
    fn default() -> Self {
        Self {
            sub_tab: Phase2SubTab::UsageStats,
            selected_period: UsagePeriod::Last7Days,
            custom_range_active: false,
            custom_start_input: String::new(),
            custom_end_input: String::new(),
            custom_range_error: None,
            project_filter: String::new(),
            selected_project_key: None,
            model_sort: BreakdownSortState::default(),
            project_sort: BreakdownSortState::default(),
            surface_sort: BreakdownSortState::default(),
            drilldown: None,
            customization_search: String::new(),
            timing_filter: None,
            kind_filter: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageExportAction {
    CopyCsv,
    SaveCsv,
    CopyMarkdown,
    SaveMarkdown,
}

#[derive(Debug, Clone, Default)]
pub struct UsageViewActions {
    pub refresh_usage: Option<UsagePeriod>,
    pub refresh_customizations: bool,
    pub export_action: Option<UsageExportAction>,
    pub refresh_project_customizations: Option<PathBuf>,
    pub select_conversation: Option<String>,
}

const ALL_PERIODS: [UsagePeriod; 4] = [
    UsagePeriod::Today,
    UsagePeriod::Last7Days,
    UsagePeriod::Last30Days,
    UsagePeriod::AllTime,
];

const ALL_KINDS: [CustomizationKind; 6] = [
    CustomizationKind::McpTool,
    CustomizationKind::McpInstruction,
    CustomizationKind::RuleFile,
    CustomizationKind::SkillIndex,
    CustomizationKind::CustomAgent,
    CustomizationKind::HookConfig,
];

pub fn validate_custom_date_range(
    start_raw: &str,
    end_raw: &str,
) -> Result<(NaiveDate, NaiveDate), String> {
    let start_trimmed = start_raw.trim();
    let end_trimmed = end_raw.trim();
    let start = NaiveDate::parse_from_str(start_trimmed, "%Y-%m-%d")
        .map_err(|_| "開始日は YYYY-MM-DD 形式で入力してください".to_string())?;
    let end = NaiveDate::parse_from_str(end_trimmed, "%Y-%m-%d")
        .map_err(|_| "終了日は YYYY-MM-DD 形式で入力してください".to_string())?;
    if start > end {
        return Err("開始日は終了日以前の日付を指定してください".to_string());
    }
    Ok((start, end))
}

pub fn toggle_breakdown_sort(state: &mut BreakdownSortState, column: BreakdownSortColumn) {
    if state.column == column {
        state.ascending = !state.ascending;
    } else {
        state.column = column;
        state.ascending = matches!(column, BreakdownSortColumn::Label);
    }
}

pub fn sort_breakdown_rows(
    rows: &[UsageBreakdownRow],
    sort: BreakdownSortState,
) -> Vec<&UsageBreakdownRow> {
    let mut out: Vec<&UsageBreakdownRow> = rows.iter().collect();
    out.sort_by(|a, b| {
        let ord = match sort.column {
            BreakdownSortColumn::Label => {
                let al = if a.label.is_empty() { &a.key } else { &a.label };
                let bl = if b.label.is_empty() { &b.key } else { &b.label };
                al.to_lowercase().cmp(&bl.to_lowercase())
            }
            BreakdownSortColumn::Sessions => a.session_count.cmp(&b.session_count),
            BreakdownSortColumn::InputTokens => a.input_tokens.cmp(&b.input_tokens),
            BreakdownSortColumn::CachedTokens => a.cached_tokens.cmp(&b.cached_tokens),
            BreakdownSortColumn::OutputTokens => a.output_tokens.cmp(&b.output_tokens),
            BreakdownSortColumn::Compactions => a.compaction_count.cmp(&b.compaction_count),
        };
        let directed = if sort.ascending { ord } else { ord.reverse() };
        directed.then_with(|| a.key.cmp(&b.key))
    });
    out
}

pub fn filter_drilldown_sessions<'a>(
    sessions: &'a [UsageSessionRow],
    target: &DrilldownTarget,
) -> Vec<&'a UsageSessionRow> {
    sessions
        .iter()
        .filter(|s| match target {
            DrilldownTarget::Model { key, .. } => s.model_key == *key,
            DrilldownTarget::Project { key, .. } => s.project_key == *key,
            DrilldownTarget::Surface { key, .. } => s.surface_label == *key,
        })
        .collect()
}

#[cfg(test)]
pub fn render_usage_phase2(
    ui: &mut egui::Ui,
    state: &mut UsageViewState,
    usage_report: Option<&UsageReport>,
    usage_loading: bool,
    customizations: Option<&CustomizationInventory>,
    customizations_loading: bool,
    palette: &Palette,
) -> UsageViewActions {
    render_usage_phase2_with_project(
        ui,
        state,
        usage_report,
        usage_loading,
        customizations,
        customizations_loading,
        ProjectScanContext::default(),
        palette,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "GUI 描画ヘルパーの引数構造体化は別 PR で対応する"
)]
pub fn render_usage_phase2_with_project(
    ui: &mut egui::Ui,
    state: &mut UsageViewState,
    usage_report: Option<&UsageReport>,
    usage_loading: bool,
    customizations: Option<&CustomizationInventory>,
    customizations_loading: bool,
    project_ctx: ProjectScanContext<'_>,
    palette: &Palette,
) -> UsageViewActions {
    let mut actions = UsageViewActions::default();

    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(&mut state.sub_tab, Phase2SubTab::UsageStats, "期間統計");
        ui.selectable_value(
            &mut state.sub_tab,
            Phase2SubTab::Customizations,
            "カスタマイズ / MCP 棚卸し",
        );
    });
    ui.separator();

    egui::ScrollArea::vertical()
        .id_salt("usage_phase2_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| match state.sub_tab {
            Phase2SubTab::UsageStats => {
                render_usage_stats_view(
                    ui,
                    state,
                    usage_report,
                    usage_loading,
                    palette,
                    &mut actions,
                );
            }
            Phase2SubTab::Customizations => {
                render_customizations_view(
                    ui,
                    state,
                    customizations,
                    customizations_loading,
                    project_ctx,
                    palette,
                    &mut actions,
                );
            }
        });

    actions
}

fn render_usage_stats_view(
    ui: &mut egui::Ui,
    state: &mut UsageViewState,
    usage_report: Option<&UsageReport>,
    usage_loading: bool,
    palette: &Palette,
    actions: &mut UsageViewActions,
) {
    ui.horizontal_wrapped(|ui| {
        for period in ALL_PERIODS {
            let selected = !state.custom_range_active && state.selected_period == period;
            if ui
                .selectable_label(selected, period_label(period))
                .clicked()
            {
                state.custom_range_active = false;
                state.custom_range_error = None;
                state.selected_period = period;
                state.drilldown = None;
                actions.refresh_usage = Some(period);
            }
        }

        if ui
            .selectable_label(state.custom_range_active, "任意範囲")
            .clicked()
        {
            state.custom_range_active = true;
            if state.custom_start_input.trim().is_empty()
                && state.custom_end_input.trim().is_empty()
            {
                let today = Local::now().date_naive();
                let start = today.checked_sub_days(Days::new(6)).unwrap_or(today);
                state.custom_start_input = start.format("%Y-%m-%d").to_string();
                state.custom_end_input = today.format("%Y-%m-%d").to_string();
            }
        }

        ui.separator();

        if ui
            .add_enabled(!usage_loading, egui::Button::new("再集計"))
            .clicked()
        {
            if state.custom_range_active {
                match validate_custom_date_range(&state.custom_start_input, &state.custom_end_input)
                {
                    Ok((start, end)) => {
                        state.custom_range_error = None;
                        let period = UsagePeriod::CustomRange { start, end };
                        state.selected_period = period;
                        state.drilldown = None;
                        actions.refresh_usage = Some(period);
                    }
                    Err(err) => {
                        state.custom_range_error = Some(err);
                    }
                }
            } else {
                actions.refresh_usage = Some(state.selected_period);
            }
        }

        ui.separator();

        let has_report = usage_report.is_some();
        if ui
            .add_enabled(has_report, egui::Button::new("CSVコピー").small())
            .on_hover_text("期間統計テーブル（日別・モデル別・プロジェクト別・サーフェス別）を CSV 形式でコピー")
            .clicked()
        {
            actions.export_action = Some(UsageExportAction::CopyCsv);
        }
        if ui
            .add_enabled(has_report, egui::Button::new("CSV保存").small())
            .on_hover_text("期間統計テーブルを CSV ファイルへ保存")
            .clicked()
        {
            actions.export_action = Some(UsageExportAction::SaveCsv);
        }
        if ui
            .add_enabled(has_report, egui::Button::new("MDコピー").small())
            .on_hover_text("期間統計レポートを Markdown 形式でコピー")
            .clicked()
        {
            actions.export_action = Some(UsageExportAction::CopyMarkdown);
        }
        if ui
            .add_enabled(has_report, egui::Button::new("MD保存").small())
            .on_hover_text("期間統計レポートを Markdown ファイルへ保存")
            .clicked()
        {
            actions.export_action = Some(UsageExportAction::SaveMarkdown);
        }

        if usage_loading {
            ui.spinner();
            ui.label(
                egui::RichText::new("集計中...")
                    .small()
                    .color(palette.text_muted),
            );
        }
    });

    if state.custom_range_active {
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new("開始日:")
                    .small()
                    .color(palette.text_muted),
            );
            ui.add(
                egui::TextEdit::singleline(&mut state.custom_start_input)
                    .id_salt("usage_custom_start_input")
                    .hint_text("YYYY-MM-DD")
                    .desired_width(96.0),
            );
            ui.label(
                egui::RichText::new("終了日:")
                    .small()
                    .color(palette.text_muted),
            );
            ui.add(
                egui::TextEdit::singleline(&mut state.custom_end_input)
                    .id_salt("usage_custom_end_input")
                    .hint_text("YYYY-MM-DD")
                    .desired_width(96.0),
            );
            if ui
                .add_enabled(!usage_loading, egui::Button::new("適用"))
                .clicked()
            {
                match validate_custom_date_range(&state.custom_start_input, &state.custom_end_input)
                {
                    Ok((start, end)) => {
                        state.custom_range_error = None;
                        let period = UsagePeriod::CustomRange { start, end };
                        state.selected_period = period;
                        state.drilldown = None;
                        actions.refresh_usage = Some(period);
                    }
                    Err(err) => {
                        state.custom_range_error = Some(err);
                    }
                }
            }
        });
        if let Some(err) = &state.custom_range_error {
            ui.label(egui::RichText::new(err).small().color(palette.danger));
        }
    }

    ui.add_space(6.0);

    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new("プロジェクト絞込:").color(palette.text_muted));
        let filter_w = (ui.available_width() - 120.0).clamp(80.0, 200.0);
        let input_resp = ui.add(
            egui::TextEdit::singleline(&mut state.project_filter)
                .id_salt("usage_project_filter_input")
                .hint_text("名称またはキー")
                .desired_width(filter_w),
        );
        if input_resp.changed() {
            state.selected_project_key = None;
        }

        if let Some(report) = usage_report
            && !report.by_project.is_empty()
        {
            let combo_w = (ui.available_width() - 50.0).clamp(80.0, 160.0);
            let selected_text = match state.selected_project_key.as_deref() {
                None => "すべて".to_string(),
                Some(key) => report
                    .by_project
                    .iter()
                    .find(|r| r.key == key)
                    .map(|r| truncate_ui(&r.label, 18))
                    .unwrap_or_else(|| truncate_ui(key, 18)),
            };
            egui::ComboBox::from_id_salt("usage_project_selector")
                .width(combo_w)
                .selected_text(selected_text)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_value(&mut state.selected_project_key, None, "すべて")
                        .clicked()
                    {
                        state.project_filter.clear();
                    }
                    for row in &report.by_project {
                        if ui
                            .selectable_value(
                                &mut state.selected_project_key,
                                Some(row.key.clone()),
                                &row.label,
                            )
                            .clicked()
                        {
                            state.project_filter.clear();
                        }
                    }
                });
        }

        if (state.selected_project_key.is_some() || !state.project_filter.is_empty())
            && ui.small_button("クリア").clicked()
        {
            state.selected_project_key = None;
            state.project_filter.clear();
        }
    });

    let Some(report) = usage_report else {
        ui.add_space(12.0);
        let msg = if usage_loading {
            "利用統計を集計しています..."
        } else {
            "利用統計データがありません（「再集計」で取得できます）"
        };
        ui.label(egui::RichText::new(msg).color(palette.text_muted));
        return;
    };

    if report.truncated {
        ui.add_space(6.0);
        egui::Frame::new()
            .fill(palette.bg_subtle)
            .stroke(egui::Stroke::new(1.0, palette.warn))
            .corner_radius(4.0)
            .inner_margin(egui::Margin::same(6))
            .show(ui, |ui| {
                ui.set_width((ui.available_width()).max(60.0));
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "注意: 対象セッション数が上限を超えたため直近 {} / {} 件のみ集計しました",
                            report.analyzed_sessions, report.total_sessions
                        ))
                        .small()
                        .color(palette.warn),
                    );
                });
            });
    }

    ui.add_space(6.0);
    ui.add(
        egui::Label::new(
            egui::RichText::new(
                "※集計基準: 会話の最終更新日（ローカル日付）ごとにセッション累計を集計",
            )
            .small()
            .color(palette.text_muted),
        )
        .wrap(),
    );

    ui.add_space(8.0);
    render_usage_kpis(ui, report, palette);

    ui.add_space(10.0);
    render_daily_plot(ui, &report.daily, palette);

    ui.add_space(10.0);
    if let Some((key, label)) = render_breakdown_table(
        ui,
        "モデル別内訳",
        "モデル",
        "usage_model_table",
        &report.by_model,
        &mut state.model_sort,
        match &state.drilldown {
            Some(DrilldownTarget::Model { key, .. }) => Some(key.as_str()),
            _ => None,
        },
        None,
        "",
        palette,
    ) {
        let next = DrilldownTarget::Model { key, label };
        if state.drilldown.as_ref() == Some(&next) {
            state.drilldown = None;
        } else {
            state.drilldown = Some(next);
        }
    }

    ui.add_space(8.0);
    if let Some((key, label)) = render_breakdown_table(
        ui,
        "プロジェクト別内訳",
        "プロジェクト",
        "usage_project_table",
        &report.by_project,
        &mut state.project_sort,
        match &state.drilldown {
            Some(DrilldownTarget::Project { key, .. }) => Some(key.as_str()),
            _ => None,
        },
        state.selected_project_key.as_deref(),
        &state.project_filter,
        palette,
    ) {
        let next = DrilldownTarget::Project { key, label };
        if state.drilldown.as_ref() == Some(&next) {
            state.drilldown = None;
        } else {
            state.drilldown = Some(next);
        }
    }

    ui.add_space(8.0);
    if let Some((key, label)) = render_breakdown_table(
        ui,
        "サーフェス別内訳",
        "サーフェス",
        "usage_surface_table",
        &report.by_surface,
        &mut state.surface_sort,
        match &state.drilldown {
            Some(DrilldownTarget::Surface { key, .. }) => Some(key.as_str()),
            _ => None,
        },
        None,
        "",
        palette,
    ) {
        let next = DrilldownTarget::Surface { key, label };
        if state.drilldown.as_ref() == Some(&next) {
            state.drilldown = None;
        } else {
            state.drilldown = Some(next);
        }
    }

    if let Some(target) = state.drilldown.clone() {
        ui.add_space(10.0);
        let mut close_drilldown = false;
        render_drilldown_sessions(
            ui,
            &target,
            &report.sessions,
            palette,
            actions,
            &mut close_drilldown,
        );
        if close_drilldown {
            state.drilldown = None;
        }
    }

    ui.add_space(10.0);
    render_heavy_tools_table(ui, &report.heavy_tools, palette);
}

fn render_usage_kpis(ui: &mut egui::Ui, report: &UsageReport, palette: &Palette) {
    let avail = ui.available_width();
    let spacing = 8.0;
    let cols = if avail >= 580.0 { 4 } else { 2 };
    let card_w = ((avail - spacing * (cols as f32 - 1.0)) / cols as f32).max(90.0);

    let card_sessions = |ui: &mut egui::Ui| {
        kpi_card(ui, card_w, palette, |ui| {
            ui.label(
                egui::RichText::new("セッション数")
                    .small()
                    .color(palette.text_muted),
            );
            ui.label(
                egui::RichText::new(format!("{} 件", report.analyzed_sessions))
                    .size(20.0)
                    .strong()
                    .color(palette.text_primary),
            );
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!(
                        "対象 {} / 除外 {}",
                        report.total_sessions, report.skipped_sessions
                    ))
                    .small()
                    .color(palette.text_muted),
                )
                .truncate(),
            );
        });
    };

    let card_tokens = |ui: &mut egui::Ui| {
        kpi_card(ui, card_w, palette, |ui| {
            ui.label(
                egui::RichText::new("累計入力 / 出力")
                    .small()
                    .color(palette.text_muted),
            );
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!(
                        "{} / {}",
                        format_tokens(report.total_input_tokens),
                        format_tokens(report.total_output_tokens)
                    ))
                    .size(18.0)
                    .strong()
                    .color(palette.accent),
                )
                .truncate(),
            );
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!(
                        "キャッシュ {}",
                        format_tokens(report.total_cached_tokens)
                    ))
                    .small()
                    .color(palette.text_muted),
                )
                .truncate(),
            );
        });
    };

    let card_cache = |ui: &mut egui::Ui| {
        kpi_card(ui, card_w, palette, |ui| {
            ui.label(
                egui::RichText::new("平均キャッシュ率")
                    .small()
                    .color(palette.text_muted),
            );
            let pct = (report.cache_hit_ratio * 100.0).clamp(0.0, 100.0);
            ui.label(
                egui::RichText::new(format!("{pct:.1}%"))
                    .size(20.0)
                    .strong()
                    .color(palette.cache_line),
            );
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!(
                        "{} / {}",
                        format_tokens(report.total_cached_tokens),
                        format_tokens(report.total_input_tokens)
                    ))
                    .small()
                    .color(palette.text_muted),
                )
                .truncate(),
            );
        });
    };

    let card_compactions = |ui: &mut egui::Ui| {
        kpi_card(ui, card_w, palette, |ui| {
            ui.label(
                egui::RichText::new("コンパクション合計")
                    .small()
                    .color(palette.text_muted),
            );
            ui.label(
                egui::RichText::new(format!("{} 回", report.total_compactions))
                    .size(20.0)
                    .strong()
                    .color(palette.ok),
            );
            ui.add(
                egui::Label::new(
                    egui::RichText::new(period_label(report.period))
                        .small()
                        .color(palette.text_muted),
                )
                .truncate(),
            );
        });
    };

    if cols == 4 {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = spacing;
            card_sessions(ui);
            card_tokens(ui);
            card_cache(ui);
            card_compactions(ui);
        });
    } else {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = spacing;
            card_sessions(ui);
            card_tokens(ui);
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = spacing;
            card_cache(ui);
            card_compactions(ui);
        });
    }
}

#[derive(Debug, Clone, PartialEq)]
struct DailyPlotSeries {
    base_date: Option<NaiveDate>,
    input_pts: Vec<[f64; 2]>,
    cached_pts: Vec<[f64; 2]>,
    output_pts: Vec<[f64; 2]>,
    fallback_labels: Vec<String>,
}

fn build_daily_plot_series(daily: &[DailyUsagePoint]) -> DailyPlotSeries {
    let parsed_dates: Vec<Option<NaiveDate>> = daily
        .iter()
        .map(|d| NaiveDate::parse_from_str(&d.date_ymd, "%Y-%m-%d").ok())
        .collect();
    let base_date = parsed_dates.iter().flatten().copied().min();

    let mut input_pts = Vec::with_capacity(daily.len());
    let mut cached_pts = Vec::with_capacity(daily.len());
    let mut output_pts = Vec::with_capacity(daily.len());
    let mut fallback_labels = Vec::with_capacity(daily.len());

    for (idx, (d, parsed)) in daily.iter().zip(parsed_dates.iter()).enumerate() {
        let x = match (base_date, parsed) {
            (Some(base), Some(date)) => (*date - base).num_days() as f64,
            _ => idx as f64,
        };
        input_pts.push([x, d.input_tokens as f64]);
        cached_pts.push([x, d.cached_tokens as f64]);
        output_pts.push([x, d.output_tokens as f64]);
        fallback_labels.push(d.date_ymd.get(5..).unwrap_or(&d.date_ymd).to_string());
    }

    DailyPlotSeries {
        base_date,
        input_pts,
        cached_pts,
        output_pts,
        fallback_labels,
    }
}

fn format_plot_day(
    x: f64,
    base_date: Option<NaiveDate>,
    fallback_labels: &[String],
    date_fmt: &str,
) -> Option<String> {
    let rounded = x.round();
    if rounded < 0.0 || !rounded.is_finite() {
        return None;
    }
    let offset = rounded as u64;
    if let Some(base) = base_date {
        base.checked_add_days(Days::new(offset))
            .map(|date| date.format(date_fmt).to_string())
    } else {
        usize::try_from(offset)
            .ok()
            .and_then(|i| fallback_labels.get(i))
            .cloned()
    }
}

fn render_daily_plot(ui: &mut egui::Ui, daily: &[DailyUsagePoint], palette: &Palette) {
    ui.label(egui::RichText::new("日別トークン推移").strong());
    if daily.is_empty() {
        ui.label(
            egui::RichText::new("日別データはありません")
                .small()
                .color(palette.text_muted),
        );
        return;
    }

    let plot_w = ui.available_width().max(120.0);
    let plot_h = 165.0;

    let series = build_daily_plot_series(daily);
    let max_y = daily
        .iter()
        .map(|d| d.input_tokens.max(d.cached_tokens).max(d.output_tokens))
        .max()
        .unwrap_or(0) as f64;
    let x_axis_base = series.base_date;
    let x_axis_fallback = series.fallback_labels.clone();
    let label_base = series.base_date;
    let label_fallback = series.fallback_labels;
    let input_pts = series.input_pts;
    let cached_pts = series.cached_pts;
    let output_pts = series.output_pts;

    Plot::new("usage_daily_plot")
        .height(plot_h)
        .width(plot_w)
        .allow_scroll(false)
        .allow_zoom(false)
        .allow_drag(false)
        .include_y(0.0)
        .include_y((max_y * 1.1).max(10.0))
        .x_axis_formatter(move |mark, _range| {
            let rounded = mark.value.round();
            if (mark.value - rounded).abs() < 0.01 {
                return format_plot_day(rounded, x_axis_base, &x_axis_fallback, "%m-%d")
                    .unwrap_or_default();
            }
            String::new()
        })
        .label_formatter(move |pos| format_daily_hover_label(pos, label_base, &label_fallback))
        .legend(Legend::default().position(Corner::LeftTop))
        .show(ui, |plot_ui| {
            plot_ui.line(
                Line::new("入力", PlotPoints::from(input_pts.clone()))
                    .color(palette.accent)
                    .width(2.0),
            );
            plot_ui.points(
                Points::new("", PlotPoints::from(input_pts))
                    .color(palette.accent)
                    .radius(3.0),
            );
            plot_ui.line(
                Line::new("キャッシュ", PlotPoints::from(cached_pts.clone()))
                    .color(palette.cache_line)
                    .width(2.0),
            );
            plot_ui.points(
                Points::new("", PlotPoints::from(cached_pts))
                    .color(palette.cache_line)
                    .radius(3.0),
            );
            plot_ui.line(
                Line::new("出力", PlotPoints::from(output_pts.clone()))
                    .color(palette.ok)
                    .width(2.0),
            );
            plot_ui.points(
                Points::new("", PlotPoints::from(output_pts))
                    .color(palette.ok)
                    .radius(3.0),
            );
        });
}

fn render_sort_header(
    ui: &mut egui::Ui,
    label: &str,
    column: BreakdownSortColumn,
    sort: &mut BreakdownSortState,
) {
    let text = if sort.column == column {
        let arrow = if sort.ascending { "▲" } else { "▼" };
        format!("{label} {arrow}")
    } else {
        label.to_string()
    };
    let btn = egui::Button::new(egui::RichText::new(text).strong()).frame(false);
    if ui.add(btn).clicked() {
        toggle_breakdown_sort(sort, column);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "GUI 描画ヘルパーの引数構造体化は別 PR で対応する"
)]
fn render_breakdown_table(
    ui: &mut egui::Ui,
    title: &str,
    key_col_header: &str,
    id_salt: &str,
    rows: &[UsageBreakdownRow],
    sort: &mut BreakdownSortState,
    active_drilldown_key: Option<&str>,
    selected_project_key: Option<&str>,
    project_filter: &str,
    palette: &Palette,
) -> Option<(String, String)> {
    let mut clicked_row: Option<(String, String)> = None;
    let selected_key = selected_project_key
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let query = if selected_key.is_some() {
        String::new()
    } else {
        project_filter.trim().to_lowercase()
    };
    let has_filter = selected_key.is_some() || !query.is_empty();
    let sorted_rows = sort_breakdown_rows(rows, *sort);
    let matched_count = if !has_filter {
        sorted_rows.len()
    } else {
        sorted_rows
            .iter()
            .filter(|r| row_matches_project_filter(r, selected_key, &query))
            .count()
    };

    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new(title).strong());
        if has_filter {
            ui.label(
                egui::RichText::new(format!("(一致 {matched_count} / {} 件)", rows.len()))
                    .small()
                    .color(palette.accent),
            );
        }
        ui.label(
            egui::RichText::new("（ヘッダーでソート・行クリックでドリルダウン）")
                .small()
                .color(palette.text_muted),
        );
    });

    if rows.is_empty() {
        ui.label(
            egui::RichText::new("データはありません")
                .small()
                .color(palette.text_muted),
        );
        return None;
    }

    if has_filter && matched_count == 0 {
        ui.label(
            egui::RichText::new("一致する項目はありません")
                .small()
                .color(palette.text_muted),
        );
        return None;
    }

    egui::ScrollArea::horizontal()
        .id_salt(format!("{id_salt}_hscroll"))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            egui::Grid::new(id_salt)
                .striped(true)
                .num_columns(6)
                .spacing([12.0, 4.0])
                .show(ui, |ui| {
                    render_sort_header(ui, key_col_header, BreakdownSortColumn::Label, sort);
                    render_sort_header(ui, "セッション", BreakdownSortColumn::Sessions, sort);
                    render_sort_header(ui, "入力", BreakdownSortColumn::InputTokens, sort);
                    render_sort_header(ui, "キャッシュ", BreakdownSortColumn::CachedTokens, sort);
                    render_sort_header(ui, "出力", BreakdownSortColumn::OutputTokens, sort);
                    render_sort_header(ui, "圧縮", BreakdownSortColumn::Compactions, sort);
                    ui.end_row();

                    for row in sorted_rows {
                        let is_match =
                            has_filter && row_matches_project_filter(row, selected_key, &query);
                        if has_filter && !is_match {
                            continue;
                        }
                        let is_selected = active_drilldown_key == Some(row.key.as_str());
                        let label_text = if row.label.is_empty() {
                            &row.key
                        } else {
                            &row.label
                        };
                        let label_color = if is_selected || is_match {
                            palette.accent
                        } else {
                            palette.text_primary
                        };
                        let mut rich =
                            egui::RichText::new(truncate_ui(label_text, 40)).color(label_color);
                        if is_selected || is_match {
                            rich = rich.strong();
                        }
                        let resp = ui.selectable_label(is_selected, rich);
                        if resp.clicked() {
                            clicked_row = Some((row.key.clone(), label_text.clone()));
                        }
                        if !row.key.is_empty() && row.key != row.label {
                            resp.on_hover_text(&row.key);
                        }

                        ui.monospace(row.session_count.to_string());
                        ui.monospace(format_tokens(row.input_tokens));
                        ui.monospace(format_tokens(row.cached_tokens));
                        ui.monospace(format_tokens(row.output_tokens));
                        ui.monospace(row.compaction_count.to_string());
                        ui.end_row();
                    }
                });
        });

    clicked_row
}

fn render_drilldown_sessions(
    ui: &mut egui::Ui,
    target: &DrilldownTarget,
    sessions: &[UsageSessionRow],
    palette: &Palette,
    actions: &mut UsageViewActions,
    close_drilldown: &mut bool,
) {
    let matched = filter_drilldown_sessions(sessions, target);
    let (kind_name, label) = match target {
        DrilldownTarget::Model { label, .. } => ("モデル", label.as_str()),
        DrilldownTarget::Project { label, .. } => ("プロジェクト", label.as_str()),
        DrilldownTarget::Surface { label, .. } => ("サーフェス", label.as_str()),
    };

    egui::Frame::group(ui.style())
        .fill(palette.bg_card)
        .stroke(egui::Stroke::new(1.0, palette.accent))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.set_width((ui.available_width()).max(60.0));
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "ドリルダウン: {kind_name}「{}」 ({} 件)",
                        truncate_ui(label, 36),
                        matched.len()
                    ))
                    .strong()
                    .color(palette.accent),
                );
                if ui.small_button("閉じる").clicked() {
                    *close_drilldown = true;
                }
            });

            if matched.is_empty() {
                ui.label(
                    egui::RichText::new("該当するセッションはありません")
                        .small()
                        .color(palette.text_muted),
                );
                return;
            }

            ui.add_space(4.0);
            egui::ScrollArea::horizontal()
                .id_salt("usage_drilldown_hscroll")
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    egui::Grid::new("usage_drilldown_table")
                        .striped(true)
                        .num_columns(7)
                        .spacing([10.0, 4.0])
                        .show(ui, |ui| {
                            ui.strong("日付");
                            ui.strong("セッション");
                            ui.strong("モデル");
                            ui.strong("入力");
                            ui.strong("キャッシュ");
                            ui.strong("出力");
                            ui.strong("圧縮");
                            ui.end_row();

                            for sess in matched {
                                ui.monospace(if sess.date_ymd.is_empty() {
                                    "-"
                                } else {
                                    &sess.date_ymd
                                });
                                let resp = ui
                                    .selectable_label(
                                        false,
                                        egui::RichText::new(truncate_ui(&sess.title, 36))
                                            .color(palette.accent),
                                    )
                                    .on_hover_text(format!(
                                        "{}\nクリックしてリアルタイム監視へ遷移",
                                        sess.conversation_id
                                    ));
                                if resp.clicked() {
                                    actions.select_conversation =
                                        Some(sess.conversation_id.clone());
                                }
                                ui.label(
                                    egui::RichText::new(truncate_ui(&sess.model_label, 24))
                                        .color(palette.text_muted),
                                );
                                ui.monospace(format_tokens(sess.input_tokens));
                                ui.monospace(format_tokens(sess.cached_tokens));
                                ui.monospace(format_tokens(sess.output_tokens));
                                ui.monospace(sess.compaction_count.to_string());
                                ui.end_row();
                            }
                        });
                });
        });
}

fn render_heavy_tools_table(
    ui: &mut egui::Ui,
    heavy_tools: &[AggregatedToolUsage],
    palette: &Palette,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new("期間横断 重いツール Top 15").strong());
        if !heavy_tools.is_empty() {
            ui.label(
                egui::RichText::new(format!(
                    "(上位 {} / {} 種別)",
                    heavy_tools.len().min(15),
                    heavy_tools.len()
                ))
                .small()
                .color(palette.text_muted),
            );
        }
        ui.label(
            egui::RichText::new("※各セッション上位 15 呼び出しを集約")
                .small()
                .color(palette.text_muted),
        );
    });

    if heavy_tools.is_empty() {
        ui.label(
            egui::RichText::new("重いツール呼び出しの記録はありません")
                .small()
                .color(palette.text_muted),
        );
        return;
    }

    egui::ScrollArea::horizontal()
        .id_salt("usage_heavy_tools_hscroll")
        .auto_shrink([false, true])
        .show(ui, |ui| {
            egui::Grid::new("usage_heavy_tools_table")
                .striped(true)
                .num_columns(4)
                .spacing([12.0, 4.0])
                .show(ui, |ui| {
                    ui.strong("ツール名");
                    ui.strong("呼出回数");
                    ui.strong("対象セッション");
                    ui.strong("推定トークン");
                    ui.end_row();

                    for tool in heavy_tools.iter().take(15) {
                        ui.label(truncate_ui(&tool.tool_name, 42));
                        ui.monospace(tool.call_count.to_string());
                        ui.monospace(tool.session_count.to_string());
                        ui.monospace(format_tokens(tool.total_tokens));
                        ui.end_row();
                    }
                });
        });
}

fn render_customizations_view(
    ui: &mut egui::Ui,
    state: &mut UsageViewState,
    customizations: Option<&CustomizationInventory>,
    customizations_loading: bool,
    project_ctx: ProjectScanContext<'_>,
    palette: &Palette,
    actions: &mut UsageViewActions,
) {
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(!customizations_loading, egui::Button::new("再スキャン"))
            .clicked()
        {
            actions.refresh_customizations = true;
        }

        if customizations_loading {
            ui.spinner();
            ui.label(
                egui::RichText::new("スキャン中...")
                    .small()
                    .color(palette.text_muted),
            );
        }

        if let Some(inv) = customizations {
            ui.separator();
            ui.label(
                egui::RichText::new(format!("MCPサーバー: {}", inv.mcp_server_count))
                    .color(palette.accent)
                    .strong(),
            );
            ui.label(
                egui::RichText::new(format!("プラグイン: {}", inv.plugin_count))
                    .color(palette.text_primary)
                    .strong(),
            );
            ui.label(
                egui::RichText::new(format!("総項目: {} 件", inv.items.len()))
                    .small()
                    .color(palette.text_muted),
            );
        }
    });

    let Some(inv) = customizations else {
        ui.add_space(12.0);
        let msg = if customizations_loading {
            "カスタマイズ設定をスキャンしています..."
        } else {
            "棚卸しデータがありません（「再スキャン」で取得できます）"
        };
        ui.label(egui::RichText::new(msg).color(palette.text_muted));
        ui.add_space(12.0);
        ui.separator();
        ui.add_space(6.0);
        render_project_customizations_section(ui, project_ctx, palette, actions);
        return;
    };

    ui.add_space(8.0);
    render_customization_breakdown_summary(ui, &inv.breakdown, palette);

    ui.add_space(8.0);
    render_customization_filters(ui, state, palette);

    let query_lower = state.customization_search.trim().to_lowercase();
    let filtered: Vec<&CustomizationItem> = inv
        .items
        .iter()
        .filter(|item| item_matches_filters(item, state, &query_lower))
        .collect();

    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new("検出項目一覧").strong());
        ui.label(
            egui::RichText::new(format!("({} / {} 件)", filtered.len(), inv.items.len()))
                .small()
                .color(palette.text_muted),
        );
    });

    if filtered.is_empty() {
        ui.label(
            egui::RichText::new("条件に一致する項目はありません")
                .small()
                .color(palette.text_muted),
        );
    } else {
        egui::ScrollArea::horizontal()
            .id_salt("custom_items_hscroll")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                egui::Grid::new("custom_items_table")
                    .striped(true)
                    .num_columns(5)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.strong("名前");
                        ui.strong("種別");
                        ui.strong("タイミング");
                        ui.strong("ソース");
                        ui.strong("推定トークン");
                        ui.end_row();

                        for item in &filtered {
                            let path_text = item.path.display().to_string();
                            ui.label(truncate_ui(&item.name, 36))
                                .on_hover_text(&path_text);

                            let kind_color = match item.kind {
                                CustomizationKind::McpTool => palette.accent,
                                CustomizationKind::McpInstruction => palette.cache_line,
                                CustomizationKind::RuleFile => palette.ok,
                                CustomizationKind::SkillIndex => palette.bucket_thinking,
                                CustomizationKind::CustomAgent => palette.warn,
                                CustomizationKind::HookConfig => palette.danger,
                            };
                            ui.label(egui::RichText::new(kind_label(item.kind)).color(kind_color));

                            let timing_color = match item.timing {
                                LoadTiming::Always => palette.warn,
                                LoadTiming::Deferred => palette.ok,
                            };
                            ui.label(
                                egui::RichText::new(timing_label(item.timing))
                                    .color(timing_color)
                                    .strong(),
                            );

                            ui.label(
                                egui::RichText::new(truncate_ui(&item.source, 28))
                                    .color(palette.text_muted),
                            )
                            .on_hover_text(&path_text);

                            ui.monospace(format_tokens(item.estimated_tokens));
                            ui.end_row();
                        }
                    });
            });
    }

    if !inv.scan_warnings.is_empty() {
        ui.add_space(8.0);
        egui::CollapsingHeader::new(
            egui::RichText::new(format!("スキャン警告 ({} 件)", inv.scan_warnings.len()))
                .color(palette.warn),
        )
        .default_open(false)
        .show(ui, |ui| {
            for warning in &inv.scan_warnings {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(warning)
                            .small()
                            .color(palette.text_muted),
                    )
                    .wrap(),
                );
            }
        });
    }

    ui.add_space(12.0);
    ui.separator();
    ui.add_space(6.0);
    render_project_customizations_section(ui, project_ctx, palette, actions);
}

fn render_project_customizations_section(
    ui: &mut egui::Ui,
    project_ctx: ProjectScanContext<'_>,
    palette: &Palette,
    actions: &mut UsageViewActions,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new("プロジェクト側カスタマイズ（オプトイン）").strong());
        let can_scan = project_ctx.selected_project_root.is_some()
            && !project_ctx.project_customizations_loading;
        if ui
            .add_enabled(can_scan, egui::Button::new("選択プロジェクトを走査"))
            .clicked()
            && let Some(root) = project_ctx.selected_project_root
        {
            actions.refresh_project_customizations = Some(root.to_path_buf());
        }
        if project_ctx.project_customizations_loading {
            ui.spinner();
            ui.label(
                egui::RichText::new("プロジェクト走査中...")
                    .small()
                    .color(palette.text_muted),
            );
        }
    });

    if let Some(root) = project_ctx.selected_project_root {
        ui.label(
            egui::RichText::new(format!("対象ルート: {}", root.display()))
                .small()
                .color(palette.text_muted),
        );
    } else {
        ui.label(
            egui::RichText::new(
                "選択中セッションに実在するプロジェクトルートがありません（リアルタイム監視タブでセッションを選択してください）",
            )
            .small()
            .color(palette.text_muted),
        );
    }

    let Some(proj_inv) = project_ctx.project_customizations else {
        return;
    };

    ui.add_space(4.0);
    let scanned_root_label = project_ctx
        .project_customizations_root
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "-".to_string());
    ui.label(
        egui::RichText::new(format!(
            "最終走査結果 ({}): {} 件",
            scanned_root_label,
            proj_inv.items.len()
        ))
        .small()
        .color(palette.accent),
    );

    if proj_inv.items.is_empty() {
        ui.label(
            egui::RichText::new("プロジェクト固有のカスタマイズ項目は検出されませんでした")
                .small()
                .color(palette.text_muted),
        );
    } else {
        egui::ScrollArea::horizontal()
            .id_salt("project_custom_items_hscroll")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                egui::Grid::new("project_custom_items_table")
                    .striped(true)
                    .num_columns(5)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.strong("名前");
                        ui.strong("種別");
                        ui.strong("タイミング");
                        ui.strong("ソース");
                        ui.strong("推定トークン");
                        ui.end_row();

                        for item in &proj_inv.items {
                            let path_text = item.path.display().to_string();
                            ui.label(truncate_ui(&item.name, 40))
                                .on_hover_text(&path_text);
                            ui.label(kind_label(item.kind));
                            ui.label(timing_label(item.timing));
                            ui.label(
                                egui::RichText::new(truncate_ui(&item.source, 24))
                                    .color(palette.text_muted),
                            );
                            ui.monospace(format_tokens(item.estimated_tokens));
                            ui.end_row();
                        }
                    });
            });
    }

    if !proj_inv.scan_warnings.is_empty() {
        ui.add_space(4.0);
        egui::CollapsingHeader::new(
            egui::RichText::new(format!(
                "プロジェクト走査警告 ({} 件)",
                proj_inv.scan_warnings.len()
            ))
            .color(palette.warn),
        )
        .default_open(false)
        .show(ui, |ui| {
            for warning in &proj_inv.scan_warnings {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(warning)
                            .small()
                            .color(palette.text_muted),
                    )
                    .wrap(),
                );
            }
        });
    }
}

fn render_customization_breakdown_summary(
    ui: &mut egui::Ui,
    breakdown: &CustomizationBreakdown,
    palette: &Palette,
) {
    let always_total = breakdown.mcp_tools
        + breakdown.mcp_instructions
        + breakdown.rules_files
        + breakdown.skills_index
        + breakdown.custom_agents;
    let deferred_total =
        breakdown.mcp_deferred + breakdown.skills_deferred + breakdown.rules_deferred;

    let avail = ui.available_width();
    let spacing = 8.0;
    let side_by_side = avail >= 520.0;
    let card_w = if side_by_side {
        ((avail - spacing) / 2.0).max(120.0)
    } else {
        avail.max(120.0)
    };

    let render_always = |ui: &mut egui::Ui| {
        kpi_card(ui, card_w, palette, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("常時読込 (Always)")
                        .strong()
                        .color(palette.warn),
                );
                ui.monospace(
                    egui::RichText::new(format!("{} tok", format_tokens(always_total)))
                        .strong()
                        .color(palette.text_primary),
                );
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                breakdown_chip(ui, "MCPツール", breakdown.mcp_tools, palette);
                breakdown_chip(ui, "MCP指示", breakdown.mcp_instructions, palette);
                breakdown_chip(ui, "ルール", breakdown.rules_files, palette);
                breakdown_chip(ui, "スキル索引", breakdown.skills_index, palette);
                breakdown_chip(ui, "エージェント", breakdown.custom_agents, palette);
            });
        });
    };

    let render_deferred = |ui: &mut egui::Ui| {
        kpi_card(ui, card_w, palette, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("遅延読込 (Deferred)")
                        .strong()
                        .color(palette.ok),
                );
                ui.monospace(
                    egui::RichText::new(format!("{} tok", format_tokens(deferred_total)))
                        .strong()
                        .color(palette.text_primary),
                );
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                breakdown_chip(ui, "MCP遅延", breakdown.mcp_deferred, palette);
                breakdown_chip(ui, "スキル本体", breakdown.skills_deferred, palette);
                breakdown_chip(ui, "条件ルール", breakdown.rules_deferred, palette);
            });
        });
    };

    if side_by_side {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = spacing;
            render_always(ui);
            render_deferred(ui);
        });
    } else {
        render_always(ui);
        ui.add_space(6.0);
        render_deferred(ui);
    }
}

fn breakdown_chip(ui: &mut egui::Ui, label: &str, tokens: u64, palette: &Palette) {
    ui.label(
        egui::RichText::new(format!("{label}: {}", format_tokens(tokens)))
            .small()
            .color(palette.text_muted),
    );
}

fn render_customization_filters(ui: &mut egui::Ui, state: &mut UsageViewState, palette: &Palette) {
    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new("検索:").color(palette.text_muted));
        let search_w = (ui.available_width() - 80.0).clamp(90.0, 220.0);
        ui.add(
            egui::TextEdit::singleline(&mut state.customization_search)
                .id_salt("custom_search_input")
                .hint_text("名前・ソースで絞込")
                .desired_width(search_w),
        );

        let has_any_filter = !state.customization_search.is_empty()
            || state.timing_filter.is_some()
            || state.kind_filter.is_some();
        if has_any_filter && ui.small_button("フィルタ解除").clicked() {
            state.customization_search.clear();
            state.timing_filter = None;
            state.kind_filter = None;
        }
    });

    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(
            egui::RichText::new("読込:")
                .small()
                .color(palette.text_muted),
        );
        ui.selectable_value(&mut state.timing_filter, None, "すべて");
        ui.selectable_value(&mut state.timing_filter, Some(LoadTiming::Always), "常時");
        ui.selectable_value(&mut state.timing_filter, Some(LoadTiming::Deferred), "遅延");
    });

    ui.horizontal_wrapped(|ui| {
        ui.label(
            egui::RichText::new("種別:")
                .small()
                .color(palette.text_muted),
        );
        ui.selectable_value(&mut state.kind_filter, None, "すべて");
        for kind in ALL_KINDS {
            ui.selectable_value(&mut state.kind_filter, Some(kind), kind_label(kind));
        }
    });
}

fn kpi_card(
    ui: &mut egui::Ui,
    width: f32,
    palette: &Palette,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    let margin = 8_i8;
    let chrome = f32::from(margin) * 2.0 + 2.0;
    egui::Frame::group(ui.style())
        .fill(palette.bg_card)
        .stroke(egui::Stroke::new(1.0, palette.border))
        .inner_margin(egui::Margin::same(margin))
        .show(ui, |ui| {
            ui.set_width((width - chrome).max(60.0));
            ui.vertical(add_contents);
        });
}

fn row_matches_filter(row: &UsageBreakdownRow, query_lower: &str) -> bool {
    crate::app::contains_ignore_case(&row.key, query_lower)
        || crate::app::contains_ignore_case(&row.label, query_lower)
}

fn row_matches_project_filter(
    row: &UsageBreakdownRow,
    selected_key: Option<&str>,
    query_lower: &str,
) -> bool {
    if let Some(key) = selected_key {
        row.key == key
    } else if query_lower.is_empty() {
        true
    } else {
        row_matches_filter(row, query_lower)
    }
}

fn item_matches_filters(
    item: &CustomizationItem,
    state: &UsageViewState,
    query_lower: &str,
) -> bool {
    if let Some(timing) = state.timing_filter
        && item.timing != timing
    {
        return false;
    }
    if let Some(kind) = state.kind_filter
        && item.kind != kind
    {
        return false;
    }
    if query_lower.is_empty() {
        return true;
    }
    crate::app::contains_ignore_case(&item.name, query_lower)
        || crate::app::contains_ignore_case(&item.source, query_lower)
        || crate::app::contains_ignore_case(&item.path.to_string_lossy(), query_lower)
        || crate::app::contains_ignore_case(kind_label(item.kind), query_lower)
        || crate::app::contains_ignore_case(timing_label(item.timing), query_lower)
}

fn period_label(period: UsagePeriod) -> &'static str {
    match period {
        UsagePeriod::Today => "今日",
        UsagePeriod::Last7Days => "7日間",
        UsagePeriod::Last30Days => "30日間",
        UsagePeriod::AllTime => "全期間",
        UsagePeriod::CustomRange { .. } => "任意範囲",
    }
}

fn kind_label(kind: CustomizationKind) -> &'static str {
    match kind {
        CustomizationKind::McpTool => "MCPツール",
        CustomizationKind::McpInstruction => "MCP指示",
        CustomizationKind::RuleFile => "ルール",
        CustomizationKind::SkillIndex => "スキル索引",
        CustomizationKind::CustomAgent => "エージェント",
        CustomizationKind::HookConfig => "フック設定",
    }
}

fn timing_label(timing: LoadTiming) -> &'static str {
    match timing {
        LoadTiming::Always => "常時",
        LoadTiming::Deferred => "遅延",
    }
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

fn format_daily_hover_label(
    pos: &HoverPosition<'_>,
    base_date: Option<NaiveDate>,
    fallback_labels: &[String],
) -> Option<String> {
    match pos {
        HoverPosition::NearDataPoint {
            plot_name,
            position,
            ..
        } => {
            let date_str = format_plot_day(position.x, base_date, fallback_labels, "%Y-%m-%d")
                .unwrap_or_else(|| format!("{:.0}", position.x));
            let tok_str = format_tokens(position.y.round().max(0.0) as u64);
            if plot_name.is_empty() {
                Some(format!("{date_str}: {tok_str}"))
            } else {
                Some(format!("{plot_name}\n{date_str}: {tok_str}"))
            }
        }
        HoverPosition::Elsewhere { .. } => None,
    }
}

#[cfg(test)]
#[cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use crate::fonts::install_japanese_fonts;
    use crate::theme::{ThemeMode, apply_theme};

    fn sample_usage_report(truncated: bool) -> UsageReport {
        UsageReport {
            period: UsagePeriod::Last7Days,
            total_sessions: if truncated { 620 } else { 18 },
            analyzed_sessions: if truncated { 500 } else { 18 },
            skipped_sessions: 1,
            total_input_tokens: 1_250_000,
            total_cached_tokens: 900_000,
            total_output_tokens: 85_000,
            cache_hit_ratio: 0.72,
            total_compactions: 4,
            daily: vec![
                DailyUsagePoint {
                    date_ymd: "2026-11-22".to_string(),
                    session_count: 5,
                    input_tokens: 300_000,
                    cached_tokens: 210_000,
                    output_tokens: 20_000,
                    compaction_count: 1,
                },
                DailyUsagePoint {
                    date_ymd: "2026-11-23".to_string(),
                    session_count: 7,
                    input_tokens: 550_000,
                    cached_tokens: 400_000,
                    output_tokens: 38_000,
                    compaction_count: 2,
                },
                DailyUsagePoint {
                    date_ymd: "2026-11-24".to_string(),
                    session_count: 6,
                    input_tokens: 400_000,
                    cached_tokens: 290_000,
                    output_tokens: 27_000,
                    compaction_count: 1,
                },
            ],
            by_model: vec![UsageBreakdownRow {
                key: "gemini-2.5-pro".to_string(),
                label: "Gemini 2.5 Pro".to_string(),
                session_count: 18,
                input_tokens: 1_250_000,
                cached_tokens: 900_000,
                output_tokens: 85_000,
                compaction_count: 4,
            }],
            by_project: vec![
                UsageBreakdownRow {
                    key: "C:/repo/agy-monitor".to_string(),
                    label: "agy-monitor".to_string(),
                    session_count: 12,
                    input_tokens: 950_000,
                    cached_tokens: 720_000,
                    output_tokens: 65_000,
                    compaction_count: 3,
                },
                UsageBreakdownRow {
                    key: "C:/repo/other-app".to_string(),
                    label: "other-app".to_string(),
                    session_count: 6,
                    input_tokens: 300_000,
                    cached_tokens: 180_000,
                    output_tokens: 20_000,
                    compaction_count: 1,
                },
            ],
            by_surface: vec![UsageBreakdownRow {
                key: "app".to_string(),
                label: "app".to_string(),
                session_count: 18,
                input_tokens: 1_250_000,
                cached_tokens: 900_000,
                output_tokens: 85_000,
                compaction_count: 4,
            }],
            heavy_tools: vec![],
            sessions: vec![],
            truncated,
        }
    }

    fn sample_inventory(item_count: usize) -> CustomizationInventory {
        let kinds = [
            CustomizationKind::McpTool,
            CustomizationKind::McpInstruction,
            CustomizationKind::RuleFile,
            CustomizationKind::SkillIndex,
            CustomizationKind::CustomAgent,
        ];
        let items = (0..item_count)
            .map(|i| {
                let kind = kinds[i % kinds.len()];
                let timing = if i % 2 == 0 {
                    LoadTiming::Always
                } else {
                    LoadTiming::Deferred
                };
                CustomizationItem {
                    kind,
                    timing,
                    name: format!("item-{i:02}"),
                    source: if i % 3 == 0 {
                        "alpha-plugin".to_string()
                    } else {
                        "builtin-mcp".to_string()
                    },
                    path: PathBuf::from(format!("C:/users/dev/.gemini/item-{i:02}.md")),
                    estimated_tokens: 120 + (i as u64) * 35,
                }
            })
            .collect();

        CustomizationInventory {
            items,
            breakdown: CustomizationBreakdown {
                mcp_tools: 4_200,
                mcp_instructions: 1_100,
                rules_files: 900,
                skills_index: 640,
                custom_agents: 480,
                mcp_deferred: 2_300,
                skills_deferred: 5_400,
                rules_deferred: 750,
            },
            mcp_server_count: 3,
            plugin_count: 2,
            scan_warnings: vec!["oversized file skipped: example.json".to_string()],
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

    fn assert_no_cost_currency_text(texts: &[(String, egui::Rect, egui::Rect)]) {
        for (txt, _, _) in texts {
            let lower = txt.to_lowercase();
            for forbidden in ["$", "円", "usd", "jpy", "cost", "料金", "課金"] {
                assert!(
                    !lower.contains(forbidden),
                    "forbidden cost/currency token '{forbidden}' found in rendered text: {txt:?}"
                );
            }
        }
    }

    fn assert_clips_within_viewport(
        shapes: &[egui::epaint::ClippedShape],
        width: f32,
        height: f32,
        context: &str,
    ) {
        for s in shapes {
            assert!(
                s.clip_rect.left() >= -0.5
                    && s.clip_rect.top() >= -0.5
                    && s.clip_rect.right() <= width + 0.5
                    && s.clip_rect.bottom() <= height + 0.5,
                "[{context}] clip_rect {:?} exceeded viewport {width}x{height}",
                s.clip_rect
            );
        }
    }

    #[test]
    fn gui_11_usage_phase2_narrow_viewport_renders_within_bounds() {
        let report = sample_usage_report(true);
        let inventory = sample_inventory(6);
        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);

        for (w, h) in [(520.0_f32, 480.0_f32), (760.0_f32, 520.0_f32)] {
            for mode in [ThemeMode::Dark, ThemeMode::Light] {
                apply_theme(&ctx, mode);
                let palette = Palette::for_mode(mode);

                for sub_tab in [Phase2SubTab::UsageStats, Phase2SubTab::Customizations] {
                    let mut state = UsageViewState {
                        sub_tab,
                        project_filter: "agy-monitor".to_string(),
                        ..Default::default()
                    };

                    for frame_idx in 0..2 {
                        let raw_input = egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                egui::vec2(w, h),
                            )),
                            ..Default::default()
                        };
                        let mut actions = UsageViewActions::default();
                        let mut output = ctx.run_ui(raw_input, |ui| {
                            egui::CentralPanel::default().show(ui, |ui| {
                                actions = render_usage_phase2(
                                    ui,
                                    &mut state,
                                    Some(&report),
                                    false,
                                    Some(&inventory),
                                    false,
                                    &palette,
                                );
                            });
                        });
                        assert_clips_within_viewport(
                            &output.shapes,
                            w,
                            h,
                            &format!("{w}x{h} {mode:?} {sub_tab:?} frame={frame_idx}"),
                        );
                        let texts = collect_rendered_texts(&output.shapes);
                        assert_no_cost_currency_text(&texts);
                        assert!(actions.refresh_usage.is_none());
                        assert!(!actions.refresh_customizations);
                        output.textures_delta.clear();
                    }
                }
            }
        }

        // Verify period switch emits actions.refresh_usage and updates state.selected_period.
        apply_theme(&ctx, ThemeMode::Dark);
        let palette = Palette::for_mode(ThemeMode::Dark);
        let mut state = UsageViewState::default();
        let viewport = egui::vec2(520.0, 480.0);

        let run_frame = |state: &mut UsageViewState, events: Vec<egui::Event>| {
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                events,
                ..Default::default()
            };
            let mut actions = UsageViewActions::default();
            let mut output = ctx.run_ui(raw_input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    actions = render_usage_phase2(
                        ui,
                        state,
                        Some(&report),
                        false,
                        Some(&inventory),
                        false,
                        &palette,
                    );
                });
            });
            assert_clips_within_viewport(&output.shapes, viewport.x, viewport.y, "period_switch");
            let texts = collect_rendered_texts(&output.shapes);
            assert_no_cost_currency_text(&texts);
            output.textures_delta.clear();
            (texts, actions)
        };

        let _ = run_frame(&mut state, vec![]);
        let (texts, _) = run_frame(&mut state, vec![]);
        assert!(
            texts
                .iter()
                .any(|(t, _, _)| t.contains("上限を超えたため直近 500 / 620 件")),
            "expected truncated notice in texts: {:?}",
            texts.iter().map(|(t, _, _)| t).collect::<Vec<_>>()
        );

        let btn_30d_pos = texts
            .iter()
            .find(|(t, _, _)| t == "30日間")
            .expect("30日間 period button")
            .1
            .center();
        let (_, actions_30d) = run_frame(&mut state, click_events(btn_30d_pos));
        assert_eq!(state.selected_period, UsagePeriod::Last30Days);
        assert_eq!(actions_30d.refresh_usage, Some(UsagePeriod::Last30Days));

        let custom_tab_pos = texts
            .iter()
            .find(|(t, _, _)| t == "カスタマイズ / MCP 棚卸し")
            .expect("customizations sub-tab button")
            .1
            .center();
        let (texts_custom, _) = run_frame(&mut state, click_events(custom_tab_pos));
        assert_eq!(state.sub_tab, Phase2SubTab::Customizations);

        let rescan_pos = texts_custom
            .iter()
            .find(|(t, _, _)| t == "再スキャン")
            .expect("再スキャン button")
            .1
            .center();
        let (_, actions_rescan) = run_frame(&mut state, click_events(rescan_pos));
        assert!(actions_rescan.refresh_customizations);
    }

    #[test]
    fn gui_12_customization_search_filter_and_scroll() {
        let mut inventory = sample_inventory(40);
        // Add one distinct item matching search + Deferred + RuleFile so filter precision is verified.
        inventory.items.push(CustomizationItem {
            kind: CustomizationKind::RuleFile,
            timing: LoadTiming::Deferred,
            name: "omega-deferred-rule".to_string(),
            source: "custom-plugin".to_string(),
            path: PathBuf::from("C:/users/dev/.gemini/rules/omega.md"),
            estimated_tokens: 450,
        });
        inventory.items.push(CustomizationItem {
            kind: CustomizationKind::RuleFile,
            timing: LoadTiming::Always,
            name: "omega-always-rule".to_string(),
            source: "custom-plugin".to_string(),
            path: PathBuf::from("C:/users/dev/.gemini/rules/always.md"),
            estimated_tokens: 300,
        });

        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);
        let palette = Palette::for_mode(ThemeMode::Dark);
        let viewport = egui::vec2(520.0, 420.0);

        let mut state = UsageViewState {
            sub_tab: Phase2SubTab::Customizations,
            ..Default::default()
        };

        let mut frame_time = 0.0_f64;
        let mut run_frame = |state: &mut UsageViewState, events: Vec<egui::Event>| {
            frame_time += 0.05;
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                time: Some(frame_time),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw_input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = render_usage_phase2(
                        ui,
                        state,
                        None,
                        false,
                        Some(&inventory),
                        false,
                        &palette,
                    );
                });
            });
            assert_clips_within_viewport(&output.shapes, viewport.x, viewport.y, "gui_12");
            let texts = collect_rendered_texts(&output.shapes);
            assert_no_cost_currency_text(&texts);
            output.textures_delta.clear();
            texts
        };

        // Initial settle frames with 42 items in 520x420 viewport
        let _ = run_frame(&mut state, vec![]);
        let texts_top = run_frame(&mut state, vec![]);
        assert!(
            texts_top.iter().any(|(t, _, _)| t == "(42 / 42 件)"),
            "expected unfiltered count (42 / 42 件)"
        );

        // Scroll down with mouse wheel so bottom items come into view cleanly within viewport bounds
        let scroll_center = egui::pos2(260.0, 260.0);
        let mut reached_item_39 = None;
        for _ in 0..12 {
            let texts = run_frame(
                &mut state,
                vec![
                    egui::Event::PointerMoved(scroll_center),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, -300.0),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            if let Some((_, rect, _)) = texts.iter().find(|(t, _, _)| t == "item-39")
                && rect.top() >= 0.0
                && rect.bottom() <= viewport.y + 0.5
            {
                reached_item_39 = Some(*rect);
                break;
            }
        }
        let item_39_rect =
            reached_item_39.expect("item-39 should be reachable after scrolling in 520x420");
        assert!(
            item_39_rect.top() >= 0.0 && item_39_rect.bottom() <= viewport.y + 0.5,
            "scrolled item-39 rect {:?} should be inside visible viewport 0..{}",
            item_39_rect,
            viewport.y
        );

        // Apply search query + timing filter + kind filter
        state.customization_search = "omega".to_string();
        state.timing_filter = Some(LoadTiming::Deferred);
        state.kind_filter = Some(CustomizationKind::RuleFile);

        let _ = run_frame(&mut state, vec![]);
        let texts_filtered = run_frame(&mut state, vec![]);
        assert!(
            texts_filtered.iter().any(|(t, _, _)| t == "(1 / 42 件)"),
            "expected filtered count (1 / 42 件); got {:?}",
            texts_filtered
                .iter()
                .map(|(t, _, _)| t)
                .filter(|t| t.contains("件"))
                .collect::<Vec<_>>()
        );
        assert!(
            texts_filtered
                .iter()
                .any(|(t, _, _)| t == "omega-deferred-rule"),
            "omega-deferred-rule must appear"
        );
        assert!(
            !texts_filtered
                .iter()
                .any(|(t, _, _)| t == "omega-always-rule"),
            "omega-always-rule must be excluded by timing_filter"
        );
        assert!(
            !texts_filtered.iter().any(|(t, _, _)| t == "item-00"),
            "non-matching items must be excluded"
        );
    }

    #[test]
    fn gui_13_project_filter_hides_non_matching_rows_and_daily_plot_uses_date_spacing() {
        // 1. Verify sparse dates map to calendar day offsets rather than sequential indices.
        let sparse_daily = vec![
            DailyUsagePoint {
                date_ymd: "2026-11-01".to_string(),
                session_count: 2,
                input_tokens: 100_000,
                cached_tokens: 50_000,
                output_tokens: 10_000,
                compaction_count: 0,
            },
            DailyUsagePoint {
                date_ymd: "2026-11-02".to_string(),
                session_count: 3,
                input_tokens: 200_000,
                cached_tokens: 100_000,
                output_tokens: 20_000,
                compaction_count: 1,
            },
            DailyUsagePoint {
                date_ymd: "2026-11-24".to_string(),
                session_count: 4,
                input_tokens: 300_000,
                cached_tokens: 150_000,
                output_tokens: 30_000,
                compaction_count: 2,
            },
        ];
        let series = build_daily_plot_series(&sparse_daily);
        assert_eq!(series.base_date, NaiveDate::from_ymd_opt(2026, 11, 1));
        let xs = |pts: &[[f64; 2]]| pts.iter().map(|p| p[0]).collect::<Vec<_>>();
        assert_eq!(xs(&series.input_pts), vec![0.0, 1.0, 23.0]);
        assert_eq!(xs(&series.cached_pts), vec![0.0, 1.0, 23.0]);
        assert_eq!(xs(&series.output_pts), vec![0.0, 1.0, 23.0]);
        assert_eq!(
            format_plot_day(0.0, series.base_date, &series.fallback_labels, "%m-%d"),
            Some("11-01".to_string())
        );
        assert_eq!(
            format_plot_day(23.0, series.base_date, &series.fallback_labels, "%Y-%m-%d"),
            Some("2026-11-24".to_string())
        );

        // Fallback when date strings cannot be parsed.
        let invalid_daily = vec![
            DailyUsagePoint {
                date_ymd: "invalid-a".to_string(),
                ..sparse_daily[0].clone()
            },
            DailyUsagePoint {
                date_ymd: "invalid-b".to_string(),
                ..sparse_daily[1].clone()
            },
        ];
        let fallback_series = build_daily_plot_series(&invalid_daily);
        assert_eq!(fallback_series.base_date, None);
        assert_eq!(xs(&fallback_series.input_pts), vec![0.0, 1.0]);

        // 2. Verify project filter hides non-matching rows in narrow viewport UI while keeping
        //    model/surface tables intact and displaying the aggregation-basis note.
        let mut report = sample_usage_report(false);
        report.daily = sparse_daily;

        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);
        let palette = Palette::for_mode(ThemeMode::Dark);

        let run_stats_frame = |state: &mut UsageViewState, viewport: egui::Vec2, label: &str| {
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw_input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ =
                        render_usage_phase2(ui, state, Some(&report), false, None, false, &palette);
                });
            });
            assert_clips_within_viewport(&output.shapes, viewport.x, viewport.y, label);
            let texts = collect_rendered_texts(&output.shapes);
            assert_no_cost_currency_text(&texts);
            output.textures_delta.clear();
            texts
        };

        let mut state = UsageViewState {
            sub_tab: Phase2SubTab::UsageStats,
            project_filter: "agy-monitor".to_string(),
            ..Default::default()
        };

        // Short narrow viewport (520x480) checks clipping and top-of-view aggregation note.
        let short_narrow = egui::vec2(520.0, 480.0);
        let _ = run_stats_frame(&mut state, short_narrow, "gui_13_short_warmup");
        let texts_short = run_stats_frame(&mut state, short_narrow, "gui_13_short");
        assert!(
            texts_short.iter().any(|(t, _, _)| t
                .contains("※集計基準: 会話の最終更新日（ローカル日付）ごとにセッション累計を集計")),
            "aggregation basis note must be rendered"
        );

        // Tall narrow viewport (520x1100) keeps all three breakdown tables visible at once.
        let tall_narrow = egui::vec2(520.0, 1100.0);
        let _ = run_stats_frame(&mut state, tall_narrow, "gui_13_match_warmup");
        let texts_match = run_stats_frame(&mut state, tall_narrow, "gui_13_match");

        assert!(
            texts_match.iter().any(|(t, _, _)| t == "(一致 1 / 2 件)"),
            "expected matched count indicator (一致 1 / 2 件)"
        );
        assert!(
            texts_match.iter().any(|(t, _, _)| t == "950.0k"),
            "matching project row (agy-monitor / 950.0k) must be visible"
        );
        assert!(
            !texts_match
                .iter()
                .any(|(t, _, _)| t == "other-app" || t == "300.0k"),
            "non-matching project row (other-app / 300.0k) must be hidden"
        );
        assert!(
            texts_match.iter().any(|(t, _, _)| t == "Gemini 2.5 Pro"),
            "unfiltered model breakdown row must remain visible"
        );
        assert!(
            texts_match.iter().any(|(t, _, _)| t == "app"),
            "unfiltered surface breakdown row must remain visible"
        );

        // Zero-match filter should show empty-match notice without hiding model/surface tables.
        state.project_filter = "no-such-project".to_string();
        let _ = run_stats_frame(&mut state, tall_narrow, "gui_13_empty_warmup");
        let texts_empty = run_stats_frame(&mut state, tall_narrow, "gui_13_empty");

        assert!(
            texts_empty.iter().any(|(t, _, _)| t == "(一致 0 / 2 件)"),
            "expected zero-match count indicator (一致 0 / 2 件)"
        );
        assert!(
            texts_empty
                .iter()
                .any(|(t, _, _)| t == "一致する項目はありません"),
            "expected empty-match notice"
        );
        assert!(
            !texts_empty
                .iter()
                .any(|(t, _, _)| t == "agy-monitor" || t == "other-app" || t == "950.0k"),
            "all project rows must be hidden when no project matches"
        );
        assert!(
            texts_empty.iter().any(|(t, _, _)| t == "Gemini 2.5 Pro"),
            "unfiltered model breakdown row must remain visible even when project match is 0"
        );
        assert!(
            texts_empty.iter().any(|(t, _, _)| t == "app"),
            "unfiltered surface breakdown row must remain visible even when project match is 0"
        );

        let base = NaiveDate::from_ymd_opt(2026, 11, 1);
        let fallback = vec!["2026-11-01".to_string()];
        assert_eq!(
            format_daily_hover_label(
                &HoverPosition::Elsewhere {
                    position: egui_plot::PlotPoint::new(10.0, 1234.0),
                },
                base,
                &fallback,
            ),
            None,
            "hover outside data points must not display synthetic cursor values"
        );
        assert_eq!(
            format_daily_hover_label(
                &HoverPosition::NearDataPoint {
                    plot_name: "入力",
                    position: egui_plot::PlotPoint::new(23.0, 1500.0),
                    index: 0,
                },
                base,
                &fallback,
            ),
            Some("入力\n2026-11-24: 1500".to_string())
        );
    }

    #[test]
    fn gui_14_selected_project_key_uses_exact_match_and_excludes_prefix_siblings() {
        let mut report = sample_usage_report(false);
        report.by_project = vec![
            UsageBreakdownRow {
                key: "path:c:/repo/app".to_string(),
                label: "app".to_string(),
                session_count: 2,
                input_tokens: 100_000,
                cached_tokens: 50_000,
                output_tokens: 10_000,
                compaction_count: 0,
            },
            UsageBreakdownRow {
                key: "path:c:/repo/app-tools".to_string(),
                label: "app-tools".to_string(),
                session_count: 5,
                input_tokens: 250_000,
                cached_tokens: 120_000,
                output_tokens: 25_000,
                compaction_count: 1,
            },
        ];

        // Direct matcher check: exact key match excludes prefix sibling, substring allows both.
        assert!(row_matches_project_filter(
            &report.by_project[0],
            Some("path:c:/repo/app"),
            ""
        ));
        assert!(!row_matches_project_filter(
            &report.by_project[1],
            Some("path:c:/repo/app"),
            ""
        ));
        assert!(row_matches_project_filter(
            &report.by_project[0],
            None,
            "app"
        ));
        assert!(row_matches_project_filter(
            &report.by_project[1],
            None,
            "app"
        ));

        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);
        let palette = Palette::for_mode(ThemeMode::Dark);
        let viewport = egui::vec2(520.0, 1100.0);

        let run_frame = |state: &mut UsageViewState, label: &str| {
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw_input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ =
                        render_usage_phase2(ui, state, Some(&report), false, None, false, &palette);
                });
            });
            assert_clips_within_viewport(&output.shapes, viewport.x, viewport.y, label);
            let texts = collect_rendered_texts(&output.shapes);
            output.textures_delta.clear();
            texts
        };

        // Selected project key from ComboBox must match only exact key.
        let mut state_exact = UsageViewState {
            sub_tab: Phase2SubTab::UsageStats,
            selected_project_key: Some("path:c:/repo/app".to_string()),
            project_filter: String::new(),
            ..Default::default()
        };
        let _ = run_frame(&mut state_exact, "gui_14_exact_warmup");
        let texts_exact = run_frame(&mut state_exact, "gui_14_exact");
        assert!(
            texts_exact.iter().any(|(t, _, _)| t == "(一致 1 / 2 件)"),
            "exact project selection must match only 1 of 2 projects"
        );
        assert!(
            texts_exact.iter().any(|(t, _, _)| t == "100.0k"),
            "selected project (app / 100.0k) must be rendered"
        );
        assert!(
            !texts_exact
                .iter()
                .any(|(t, _, _)| t == "app-tools" || t == "250.0k"),
            "prefix sibling project (app-tools / 250.0k) must be excluded"
        );

        // Free-text query without selected_project_key keeps substring matching.
        let mut state_sub = UsageViewState {
            sub_tab: Phase2SubTab::UsageStats,
            selected_project_key: None,
            project_filter: "app".to_string(),
            ..Default::default()
        };
        let _ = run_frame(&mut state_sub, "gui_14_sub_warmup");
        let texts_sub = run_frame(&mut state_sub, "gui_14_sub");
        assert!(
            texts_sub.iter().any(|(t, _, _)| t == "(一致 2 / 2 件)"),
            "free-text filter 'app' should match both projects"
        );
        assert!(texts_sub.iter().any(|(t, _, _)| t == "100.0k"));
        assert!(texts_sub.iter().any(|(t, _, _)| t == "250.0k"));
    }

    #[test]
    fn gui_15_selecting_all_projects_clears_text_filter() {
        let report = sample_usage_report(false);
        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);
        let palette = Palette::for_mode(ThemeMode::Dark);
        let viewport = egui::vec2(520.0, 1100.0);

        let mut frame_time = 0.0_f64;
        let mut run_frame = |state: &mut UsageViewState, events: Vec<egui::Event>, label: &str| {
            frame_time += 0.05;
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                time: Some(frame_time),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw_input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ =
                        render_usage_phase2(ui, state, Some(&report), false, None, false, &palette);
                });
            });
            assert_clips_within_viewport(&output.shapes, viewport.x, viewport.y, label);
            let texts = collect_rendered_texts(&output.shapes);
            output.textures_delta.clear();
            texts
        };

        // Start with free-text filter active and selected_project_key == None.
        let mut state = UsageViewState {
            sub_tab: Phase2SubTab::UsageStats,
            project_filter: "agy-monitor".to_string(),
            selected_project_key: None,
            ..Default::default()
        };
        let _ = run_frame(&mut state, vec![], "gui_15_warmup");
        let texts_filtered = run_frame(&mut state, vec![], "gui_15_filtered");
        assert!(
            texts_filtered
                .iter()
                .any(|(t, _, _)| t == "(一致 1 / 2 件)")
        );

        // Open ComboBox by clicking its closed button ("すべて"), then advance one frame for popup rendering.
        let combo_btn_pos = texts_filtered
            .iter()
            .find(|(t, _, _)| t == "すべて")
            .expect("project selector ComboBox button")
            .1
            .center();
        let _ = run_frame(
            &mut state,
            click_events(combo_btn_pos),
            "gui_15_click_combo",
        );
        let texts_popup = run_frame(&mut state, vec![], "gui_15_open_popup");

        // Click the "すべて" item inside the opened popup (distinct rect from the closed button).
        let popup_all_pos = texts_popup
            .iter()
            .filter(|(t, rect, _)| t == "すべて" && rect.center().distance(combo_btn_pos) > 4.0)
            .map(|(_, rect, _)| rect.center())
            .next()
            .expect("popup 'すべて' menu item must be visible");
        let _ = run_frame(&mut state, click_events(popup_all_pos), "gui_15_click_all");
        let texts_after = run_frame(&mut state, vec![], "gui_15_after");

        assert!(
            state.project_filter.is_empty(),
            "selecting 'すべて' must clear free-text project_filter even when selected_project_key was already None"
        );
        assert!(state.selected_project_key.is_none());
        assert!(
            texts_after.iter().any(|(t, _, _)| t == "950.0k")
                && texts_after.iter().any(|(t, _, _)| t == "300.0k"),
            "all projects must be visible again after selecting 'すべて'"
        );
    }

    #[test]
    fn gui_16_custom_date_range_validation() {
        let ok = validate_custom_date_range("2026-11-01", "2026-11-15").unwrap();
        assert_eq!(
            ok,
            (
                NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
                NaiveDate::from_ymd_opt(2026, 11, 15).unwrap()
            )
        );
        assert!(validate_custom_date_range("2026-11-20", "2026-11-15").is_err());
        assert!(validate_custom_date_range("bad-date", "2026-11-15").is_err());
        assert!(validate_custom_date_range("2026-11-01", "").is_err());

        // Clicking "適用" with reversed range shows error and does not emit refresh_usage.
        let report = sample_usage_report(false);
        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);
        let palette = Palette::for_mode(ThemeMode::Dark);
        let viewport = egui::vec2(640.0, 900.0);

        let mut state = UsageViewState {
            sub_tab: Phase2SubTab::UsageStats,
            custom_range_active: true,
            custom_start_input: "2026-11-20".to_string(),
            custom_end_input: "2026-11-10".to_string(),
            ..Default::default()
        };

        let mut frame_time = 0.0_f64;
        let mut run_frame = |state: &mut UsageViewState, events: Vec<egui::Event>| {
            frame_time += 0.05;
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                time: Some(frame_time),
                events,
                ..Default::default()
            };
            let mut actions = UsageViewActions::default();
            let mut output = ctx.run_ui(raw_input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    actions =
                        render_usage_phase2(ui, state, Some(&report), false, None, false, &palette);
                });
            });
            let texts = collect_rendered_texts(&output.shapes);
            output.textures_delta.clear();
            (texts, actions)
        };

        let (texts, _) = run_frame(&mut state, vec![]);
        let apply_pos = texts
            .iter()
            .find(|(t, _, _)| t == "適用")
            .expect("apply button must be visible in custom range mode")
            .1
            .center();
        let (_, actions_err) = run_frame(&mut state, click_events(apply_pos));
        assert!(actions_err.refresh_usage.is_none());
        assert!(state.custom_range_error.is_some());

        // Fix dates and click "適用" again -> emits UsagePeriod::CustomRange.
        state.custom_start_input = "2026-11-01".to_string();
        state.custom_end_input = "2026-11-10".to_string();
        let (_, _) = run_frame(&mut state, vec![]);
        let (_, actions_ok) = run_frame(&mut state, click_events(apply_pos));
        assert_eq!(
            actions_ok.refresh_usage,
            Some(UsagePeriod::CustomRange {
                start: NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
                end: NaiveDate::from_ymd_opt(2026, 11, 10).unwrap(),
            })
        );
        assert!(state.custom_range_error.is_none());
    }

    #[test]
    fn gui_17_breakdown_table_column_sort_toggle() {
        let rows = vec![
            UsageBreakdownRow {
                key: "beta".to_string(),
                label: "Beta".to_string(),
                session_count: 5,
                input_tokens: 100,
                cached_tokens: 50,
                output_tokens: 20,
                compaction_count: 2,
            },
            UsageBreakdownRow {
                key: "alpha".to_string(),
                label: "Alpha".to_string(),
                session_count: 2,
                input_tokens: 300,
                cached_tokens: 10,
                output_tokens: 40,
                compaction_count: 0,
            },
        ];

        let mut sort = BreakdownSortState::default();
        // Default: InputTokens desc -> Alpha (300), Beta (100)
        let sorted = sort_breakdown_rows(&rows, sort);
        assert_eq!(sorted[0].key, "alpha");

        // Toggle same column -> InputTokens asc -> Beta (100), Alpha (300)
        toggle_breakdown_sort(&mut sort, BreakdownSortColumn::InputTokens);
        assert!(sort.ascending);
        let sorted_asc = sort_breakdown_rows(&rows, sort);
        assert_eq!(sorted_asc[0].key, "beta");

        // Switch to Label -> starts ascending (Alpha, Beta), then toggles to descending (Beta, Alpha)
        toggle_breakdown_sort(&mut sort, BreakdownSortColumn::Label);
        assert!(sort.ascending);
        assert_eq!(sort_breakdown_rows(&rows, sort)[0].key, "alpha");
        toggle_breakdown_sort(&mut sort, BreakdownSortColumn::Label);
        assert!(!sort.ascending);
        assert_eq!(sort_breakdown_rows(&rows, sort)[0].key, "beta");

        // Switch to Sessions -> starts descending (Beta=5, Alpha=2)
        toggle_breakdown_sort(&mut sort, BreakdownSortColumn::Sessions);
        assert!(!sort.ascending);
        assert_eq!(sort_breakdown_rows(&rows, sort)[0].key, "beta");
    }

    #[test]
    fn gui_18_drilldown_filter_and_session_click_emits_select_conversation() {
        let mut report = sample_usage_report(false);
        report.sessions = vec![
            UsageSessionRow {
                conversation_id: "conv-aaa".to_string(),
                title: "Refactor Parser".to_string(),
                date_ymd: "2026-11-23".to_string(),
                effective_mtime_ms: 2_000,
                model_key: "claude-opus-4-6-thinking".to_string(),
                model_label: "Claude Opus 4.6 (Thinking)".to_string(),
                project_key: "path:e:/documents/code/agy-monitor".to_string(),
                project_label: "agy-monitor".to_string(),
                surface_label: "App".to_string(),
                input_tokens: 500_000,
                cached_tokens: 400_000,
                output_tokens: 20_000,
                compaction_count: 1,
            },
            UsageSessionRow {
                conversation_id: "conv-bbb".to_string(),
                title: "Other CLI Task".to_string(),
                date_ymd: "2026-11-22".to_string(),
                effective_mtime_ms: 1_000,
                model_key: "gemini-2.5-pro".to_string(),
                model_label: "Gemini 2.5 Pro".to_string(),
                project_key: "path:e:/documents/code/other".to_string(),
                project_label: "other".to_string(),
                surface_label: "CLI".to_string(),
                input_tokens: 100_000,
                cached_tokens: 50_000,
                output_tokens: 5_000,
                compaction_count: 0,
            },
        ];

        let filtered = filter_drilldown_sessions(
            &report.sessions,
            &DrilldownTarget::Model {
                key: "claude-opus-4-6-thinking".to_string(),
                label: "Claude Opus 4.6 (Thinking)".to_string(),
            },
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].conversation_id, "conv-aaa");

        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);
        let palette = Palette::for_mode(ThemeMode::Dark);
        let viewport = egui::vec2(720.0, 1400.0);

        let mut state = UsageViewState {
            sub_tab: Phase2SubTab::UsageStats,
            drilldown: Some(DrilldownTarget::Model {
                key: "claude-opus-4-6-thinking".to_string(),
                label: "Claude Opus 4.6 (Thinking)".to_string(),
            }),
            ..Default::default()
        };

        let mut frame_time = 0.0_f64;
        let mut run_frame = |state: &mut UsageViewState, events: Vec<egui::Event>| {
            frame_time += 0.05;
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                time: Some(frame_time),
                events,
                ..Default::default()
            };
            let mut actions = UsageViewActions::default();
            let mut output = ctx.run_ui(raw_input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    actions =
                        render_usage_phase2(ui, state, Some(&report), false, None, false, &palette);
                });
            });
            let texts = collect_rendered_texts(&output.shapes);
            output.textures_delta.clear();
            (texts, actions)
        };

        let (texts, _) = run_frame(&mut state, vec![]);
        assert!(
            texts.iter().any(|(t, _, _)| t == "Refactor Parser"),
            "matching drilldown session must be rendered"
        );
        assert!(
            !texts.iter().any(|(t, _, _)| t == "Other CLI Task"),
            "non-matching session must not appear in drilldown"
        );

        let session_pos = texts
            .iter()
            .find(|(t, _, _)| t == "Refactor Parser")
            .unwrap()
            .1
            .center();
        let (_, actions) = run_frame(&mut state, click_events(session_pos));
        assert_eq!(actions.select_conversation.as_deref(), Some("conv-aaa"));
    }

    #[test]
    fn gui_19_heavy_tools_top15_and_opt_in_project_scan_button() {
        let mut report = sample_usage_report(false);
        report.heavy_tools = (1..=18)
            .map(|i| AggregatedToolUsage {
                tool_name: format!("tool_{i:02}"),
                call_count: i,
                session_count: 1,
                total_tokens: (20 - i) as u64 * 1000,
            })
            .collect();

        let ctx = egui::Context::default();
        install_japanese_fonts(&ctx);
        apply_theme(&ctx, ThemeMode::Dark);
        let palette = Palette::for_mode(ThemeMode::Dark);
        let viewport = egui::vec2(720.0, 1800.0);

        let mut state = UsageViewState {
            sub_tab: Phase2SubTab::UsageStats,
            ..Default::default()
        };
        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw_input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = render_usage_phase2(
                    ui,
                    &mut state,
                    Some(&report),
                    false,
                    None,
                    false,
                    &palette,
                );
            });
        });
        let texts = collect_rendered_texts(&output.shapes);
        output.textures_delta.clear();
        assert!(texts.iter().any(|(t, _, _)| t == "tool_01"));
        assert!(texts.iter().any(|(t, _, _)| t == "tool_15"));
        assert!(!texts.iter().any(|(t, _, _)| t == "tool_16"));

        // Opt-in project scan button on Customizations sub-tab.
        let mut cust_state = UsageViewState {
            sub_tab: Phase2SubTab::Customizations,
            ..Default::default()
        };
        let root_path = PathBuf::from("e:/repo/sample");
        let project_ctx = ProjectScanContext {
            selected_project_root: Some(root_path.as_path()),
            project_customizations: None,
            project_customizations_root: None,
            project_customizations_loading: false,
        };

        let mut frame_time = 0.0_f64;
        let mut run_cust = |events: Vec<egui::Event>| {
            frame_time += 0.05;
            let ri = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                time: Some(frame_time),
                events,
                ..Default::default()
            };
            let mut actions = UsageViewActions::default();
            let mut out = ctx.run_ui(ri, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    actions = render_usage_phase2_with_project(
                        ui,
                        &mut cust_state,
                        None,
                        false,
                        None,
                        false,
                        project_ctx,
                        &palette,
                    );
                });
            });
            let t = collect_rendered_texts(&out.shapes);
            out.textures_delta.clear();
            (t, actions)
        };

        let (cust_texts, _) = run_cust(vec![]);
        let scan_pos = cust_texts
            .iter()
            .find(|(t, _, _)| t == "選択プロジェクトを走査")
            .expect("opt-in project scan button must be rendered")
            .1
            .center();
        let (_, actions) = run_cust(click_events(scan_pos));
        assert_eq!(actions.refresh_project_customizations, Some(root_path));
    }
}
