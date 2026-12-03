use std::fmt::{self, Write as _};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use chrono::Local;
use serde::Serialize;

use crate::analyzer::ConversationAnalysis;
use crate::sessions::SessionSummary;
use crate::usage::{DailyUsagePoint, UsageBreakdownRow, UsageReport};

pub const EXPORT_SCHEMA_VERSION: u32 = 1;
const MAX_COLLISION_ATTEMPTS: u32 = 10_000;
const MAX_EXPORT_HEAVY_TOOLS: usize = 15;

#[derive(Debug)]
pub enum ExportError {
    ForbiddenGeminiPath(PathBuf),
    InvalidPath(PathBuf),
    Serialize(serde_json::Error),
    CollisionExhausted(PathBuf),
    Io { path: PathBuf, source: io::Error },
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForbiddenGeminiPath(p) => {
                write!(
                    f,
                    "~/.gemini 配下へのエクスポート保存は禁止されています: {}",
                    p.display()
                )
            }
            Self::InvalidPath(p) => {
                write!(f, "エクスポート保存先パスが不正です: {}", p.display())
            }
            Self::Serialize(err) => {
                write!(f, "エクスポートデータのシリアライズに失敗しました: {err}")
            }
            Self::CollisionExhausted(p) => {
                write!(f, "保存先ファイル名の連番上限を超えました: {}", p.display())
            }
            Self::Io { path, source } => {
                write!(
                    f,
                    "エクスポートファイルの保存に失敗しました ({}): {source}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for ExportError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageTableKind {
    Daily,
    ByModel,
    ByProject,
    BySurface,
}

impl UsageTableKind {
    pub fn section_key(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::ByModel => "model",
            Self::ByProject => "project",
            Self::BySurface => "surface",
        }
    }

    pub fn title_ja(self) -> &'static str {
        match self {
            Self::Daily => "日別",
            Self::ByModel => "モデル別",
            Self::ByProject => "プロジェクト別",
            Self::BySurface => "サーフェス別",
        }
    }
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

fn resolve_best_effort_with_base(path: &Path, base_dir: Option<&Path>) -> PathBuf {
    let abs = if path.is_relative() {
        match base_dir {
            Some(base) => base.join(path),
            None => path.to_path_buf(),
        }
    } else {
        path.to_path_buf()
    };
    let normalized = normalize_lexical(&abs);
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

fn canonical_compare_key_with_base(path: &Path, base_dir: Option<&Path>) -> String {
    let s = resolve_best_effort_with_base(path, base_dir)
        .to_string_lossy()
        .into_owned();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    if cfg!(windows) {
        stripped.replace('/', "\\").to_ascii_lowercase()
    } else {
        stripped.to_string()
    }
}

fn path_starts_with_dir_with_base(target: &Path, dir: &Path, base_dir: Option<&Path>) -> bool {
    let t = canonical_compare_key_with_base(target, base_dir);
    let d = canonical_compare_key_with_base(dir, base_dir);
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

fn is_path_inside_gemini_with_base(
    path: &Path,
    gemini_root: Option<&Path>,
    base_dir: Option<&Path>,
) -> bool {
    if let Some(root) = gemini_root
        && path_starts_with_dir_with_base(path, root, base_dir)
    {
        return true;
    }
    if let Some(home) = dirs::home_dir() {
        let default_gemini = home.join(".gemini");
        if path_starts_with_dir_with_base(path, &default_gemini, base_dir) {
            return true;
        }
    }
    let resolved = resolve_best_effort_with_base(path, base_dir);
    resolved.components().any(|c| match c {
        Component::Normal(seg) => seg
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(".gemini")),
        _ => false,
    })
}

/// Returns `true` if `path` resides inside `~/.gemini/` or the supplied `gemini_root`.
pub fn is_path_inside_gemini(path: &Path, gemini_root: Option<&Path>) -> bool {
    let cwd = std::env::current_dir().ok();
    is_path_inside_gemini_with_base(path, gemini_root, cwd.as_deref())
}

/// Ensures `path` is non-empty and not inside `~/.gemini/` (or `gemini_root`).
pub fn validate_export_path(path: &Path, gemini_root: Option<&Path>) -> Result<(), ExportError> {
    if path.as_os_str().is_empty() {
        return Err(ExportError::InvalidPath(path.to_path_buf()));
    }
    if is_path_inside_gemini(path, gemini_root) {
        return Err(ExportError::ForbiddenGeminiPath(path.to_path_buf()));
    }
    Ok(())
}

/// Returns the default export directory: `<Documents>/agy-monitor-exports`,
/// falling back to `<cwd>/agy-monitor-exports` if Documents cannot be resolved.
pub fn default_export_dir() -> PathBuf {
    dirs::document_dir()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
        .join("agy-monitor-exports")
}

fn sanitize_filename_part(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else if ch.is_whitespace() || ch == '.' {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

/// Writes `content` to a timestamped file inside `dir`, avoiding overwrites with `_1`, `_2`, ...
pub fn write_export_file(
    dir: &Path,
    stem: &str,
    ext: &str,
    content: &str,
    gemini_root: Option<&Path>,
) -> Result<PathBuf, ExportError> {
    let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
    write_export_file_with_timestamp(dir, stem, &stamp, ext, content, gemini_root)
}

/// Deterministic variant of [`write_export_file`] that accepts an explicit timestamp string.
pub fn write_export_file_with_timestamp(
    dir: &Path,
    stem: &str,
    timestamp: &str,
    ext: &str,
    content: &str,
    gemini_root: Option<&Path>,
) -> Result<PathBuf, ExportError> {
    validate_export_path(dir, gemini_root)?;

    let safe_stem = sanitize_filename_part(stem, "export");
    let safe_stamp = sanitize_filename_part(timestamp, "00000000-000000");
    let safe_ext = sanitize_filename_part(ext.trim_start_matches('.'), "txt");

    fs::create_dir_all(dir).map_err(|source| ExportError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    for idx in 0..MAX_COLLISION_ATTEMPTS {
        let filename = if idx == 0 {
            format!("{safe_stem}_{safe_stamp}.{safe_ext}")
        } else {
            format!("{safe_stem}_{safe_stamp}_{idx}.{safe_ext}")
        };
        let candidate = dir.join(filename);
        validate_export_path(&candidate, gemini_root)?;

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                file.write_all(content.as_bytes())
                    .and_then(|()| file.sync_all())
                    .map_err(|source| ExportError::Io {
                        path: candidate.clone(),
                        source,
                    })?;
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(ExportError::Io {
                    path: candidate,
                    source,
                });
            }
        }
    }

    Err(ExportError::CollisionExhausted(dir.to_path_buf()))
}

/// Escapes a single CSV field per RFC 4180 and neutralizes spreadsheet formula injection
/// when the cell starts with `=`, `+`, `-`, `@` (including after leading whitespace/tabs).
pub fn escape_csv_field(raw: &str) -> String {
    let trimmed_start = raw.trim_start_matches([' ', '\t', '\r', '\n']);
    let needs_formula_guard = raw.starts_with(['=', '+', '-', '@', '\t', '\r'])
        || trimmed_start.starts_with(['=', '+', '-', '@']);

    let guarded: std::borrow::Cow<'_, str> = if needs_formula_guard {
        std::borrow::Cow::Owned(format!("'{raw}"))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };

    if guarded.contains([',', '"', '\r', '\n']) {
        let doubled = guarded.replace('"', "\"\"");
        format!("\"{doubled}\"")
    } else {
        guarded.into_owned()
    }
}

/// Escapes a Markdown table cell so pipes and newlines do not break table formatting.
pub fn escape_markdown_cell(raw: &str) -> String {
    raw.replace("\r\n", " ")
        .replace(['\r', '\n'], " ")
        .replace('|', "\\|")
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionDiagnosticExport {
    pub schema_version: u32,
    pub conversation_id: String,
    pub title: String,
    pub surface: Option<String>,
    pub project_label: Option<String>,
    pub model_label: String,
    pub model_id: String,
    pub raw_model_id: Option<u64>,
    pub exact: bool,
    pub context_limit: u64,
    pub limit_source: String,
    pub used_tokens: u64,
    pub free_tokens: u64,
    pub used_percent: f64,
    pub step_count: usize,
    pub planner_turn_count: usize,
    pub total_tool_calls: usize,
    pub last_step_at: Option<String>,
    pub cache: SessionCacheExport,
    pub compaction_count: usize,
    pub total_saved_tokens: u64,
    pub buckets: SessionBucketsExport,
    pub heavy_tool_calls: Vec<HeavyToolExport>,
    pub spawned_subagents: Vec<SubagentExport>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionCacheExport {
    pub last_prompt_tokens: u64,
    pub cached_tokens: u64,
    pub since_last_cache_tokens: u64,
    pub cache_hit_ratio: f64,
    pub last_output_tokens: u64,
    pub cumulative_input_tokens: u64,
    pub cumulative_cached_tokens: u64,
    pub session_cache_hit_ratio: f64,
    pub cumulative_output_tokens: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionBucketsExport {
    pub user_messages: u64,
    pub agent_replies: u64,
    pub agent_thinking: u64,
    pub tool_call_args: u64,
    pub tool_call_outputs: u64,
    pub system_tools: u64,
    pub system_prompt: u64,
    pub system_messages: u64,
    pub checkpoint_buffer: u64,
    pub free_space: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct HeavyToolExport {
    pub step_index: u64,
    pub tool_name: String,
    pub label: String,
    pub tokens: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubagentExport {
    pub step_index: u64,
    pub type_name: String,
    pub role: String,
    pub model: String,
    pub conversation_id: Option<String>,
}

/// Builds a secret-free diagnostic summary payload from `ConversationAnalysis` and optional `SessionSummary`.
pub fn build_session_diagnostic_export(
    analysis: &ConversationAnalysis,
    summary: Option<&SessionSummary>,
) -> SessionDiagnosticExport {
    let title = summary
        .map(|s| s.display_title.clone())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| analysis.conversation_id.clone());

    let surface = summary.map(|s| s.surface.label().to_string());
    let project_label = summary
        .map(|s| s.project_label.clone())
        .filter(|p| !p.is_empty());

    let heavy_tool_calls = analysis
        .heavy_tool_calls
        .iter()
        .take(MAX_EXPORT_HEAVY_TOOLS)
        .map(|h| HeavyToolExport {
            step_index: h.step_index,
            tool_name: h.tool_name.clone(),
            label: h.label.clone(),
            tokens: h.tokens,
        })
        .collect();

    let spawned_subagents = analysis
        .spawned_subagents
        .iter()
        .map(|s| SubagentExport {
            step_index: s.step_index,
            type_name: s.type_name.clone(),
            role: s.role.clone(),
            model: s.model.clone(),
            conversation_id: s.conversation_id.clone(),
        })
        .collect();

    SessionDiagnosticExport {
        schema_version: EXPORT_SCHEMA_VERSION,
        conversation_id: analysis.conversation_id.clone(),
        title,
        surface,
        project_label,
        model_label: analysis.model.model_label.clone(),
        model_id: analysis.model.model_id.clone(),
        raw_model_id: analysis.model.raw_model_id,
        exact: analysis.exact,
        context_limit: analysis.context_limit,
        limit_source: analysis.model.limit_source.clone(),
        used_tokens: analysis.used_tokens,
        free_tokens: analysis.free_tokens,
        used_percent: analysis.used_percent,
        step_count: analysis.step_count,
        planner_turn_count: analysis.planner_turn_count,
        total_tool_calls: analysis.total_tool_calls,
        last_step_at: analysis.last_step_at.clone(),
        cache: SessionCacheExport {
            last_prompt_tokens: analysis.cache.last_prompt_tokens,
            cached_tokens: analysis.cache.cached_tokens,
            since_last_cache_tokens: analysis.cache.since_last_cache_tokens,
            cache_hit_ratio: analysis.cache.cache_hit_ratio,
            last_output_tokens: analysis.cache.last_output_tokens,
            cumulative_input_tokens: analysis.cache.cumulative_input_tokens,
            cumulative_cached_tokens: analysis.cache.cumulative_cached_tokens,
            session_cache_hit_ratio: analysis.cache.session_cache_hit_ratio,
            cumulative_output_tokens: analysis.cache.cumulative_output_tokens,
        },
        compaction_count: analysis.compactions.len(),
        total_saved_tokens: analysis.total_saved_tokens,
        buckets: SessionBucketsExport {
            user_messages: analysis.buckets.user_messages,
            agent_replies: analysis.buckets.agent_replies,
            agent_thinking: analysis.buckets.agent_thinking,
            tool_call_args: analysis.buckets.tool_call_args,
            tool_call_outputs: analysis.buckets.tool_call_outputs,
            system_tools: analysis.buckets.system_tools,
            system_prompt: analysis.buckets.system_prompt,
            system_messages: analysis.buckets.system_messages,
            checkpoint_buffer: analysis.buckets.checkpoint_buffer,
            free_space: analysis.buckets.free_space,
        },
        heavy_tool_calls,
        spawned_subagents,
    }
}

/// Formats a session diagnostic summary as pretty-printed JSON.
pub fn format_session_summary_json(
    analysis: &ConversationAnalysis,
    summary: Option<&SessionSummary>,
) -> Result<String, ExportError> {
    let payload = build_session_diagnostic_export(analysis, summary);
    serde_json::to_string_pretty(&payload).map_err(ExportError::Serialize)
}

/// Formats a session diagnostic summary as Markdown.
pub fn format_session_summary_markdown(
    analysis: &ConversationAnalysis,
    summary: Option<&SessionSummary>,
) -> String {
    let payload = build_session_diagnostic_export(analysis, summary);
    let mut out = String::with_capacity(
        2048 + payload.heavy_tool_calls.len() * 96 + payload.spawned_subagents.len() * 96,
    );

    out.push_str("# セッション診断サマリー\n\n");
    let _ = writeln!(
        &mut out,
        "- **タイトル**: {}",
        escape_markdown_cell(&payload.title)
    );
    let _ = writeln!(
        &mut out,
        "- **セッション ID**: `{}`",
        payload.conversation_id
    );
    if let Some(surface) = &payload.surface {
        let _ = writeln!(&mut out, "- **Surface**: {}", escape_markdown_cell(surface));
    }
    if let Some(project) = &payload.project_label {
        let _ = writeln!(
            &mut out,
            "- **プロジェクト**: {}",
            escape_markdown_cell(project)
        );
    }
    let _ = writeln!(
        &mut out,
        "- **モデル**: {} ({})",
        escape_markdown_cell(&payload.model_label),
        if payload.exact { "実測" } else { "推定" }
    );
    if let Some(raw_id) = payload.raw_model_id {
        let _ = writeln!(&mut out, "- **未登録モデル ID**: `{raw_id}`");
    }
    if let Some(last_step_at) = &payload.last_step_at {
        let _ = writeln!(&mut out, "- **最終ステップ時刻**: `{last_step_at}`");
    }

    out.push_str("\n## コンテキスト・キャッシュ指標\n\n");
    out.push_str("| 項目 | 値 |\n");
    out.push_str("| --- | ---: |\n");
    let _ = writeln!(
        &mut out,
        "| コンテキスト使用量 | {} / {} ({:.1}%) |",
        payload.used_tokens, payload.context_limit, payload.used_percent
    );
    let _ = writeln!(&mut out, "| 残り空き容量 | {} |", payload.free_tokens);
    let _ = writeln!(
        &mut out,
        "| 上限ソース | {} |",
        escape_markdown_cell(&payload.limit_source)
    );
    let _ = writeln!(
        &mut out,
        "| 直近キャッシュヒット率 | {:.1}% ({} / {}) |",
        payload.cache.cache_hit_ratio * 100.0,
        payload.cache.cached_tokens,
        payload.cache.last_prompt_tokens
    );
    let _ = writeln!(
        &mut out,
        "| 累計キャッシュヒット率 | {:.1}% ({} / {}) |",
        payload.cache.session_cache_hit_ratio * 100.0,
        payload.cache.cumulative_cached_tokens,
        payload.cache.cumulative_input_tokens
    );
    let _ = writeln!(
        &mut out,
        "| 累計出力トークン | {} |",
        payload.cache.cumulative_output_tokens
    );
    let _ = writeln!(
        &mut out,
        "| ステップ数 / プランナーターン | {} / {} |",
        payload.step_count, payload.planner_turn_count
    );
    let _ = writeln!(
        &mut out,
        "| ツール呼び出し総数 | {} |",
        payload.total_tool_calls
    );
    let _ = writeln!(
        &mut out,
        "| Compaction 回数 / 削減トークン | {} / {} |",
        payload.compaction_count, payload.total_saved_tokens
    );

    out.push_str("\n## コンテキスト内訳 (tokens)\n\n");
    out.push_str("| バケット | トークン数 |\n");
    out.push_str("| --- | ---: |\n");
    let _ = writeln!(
        &mut out,
        "| ユーザー発言 | {} |",
        payload.buckets.user_messages
    );
    let _ = writeln!(
        &mut out,
        "| エージェント応答 | {} |",
        payload.buckets.agent_replies
    );
    let _ = writeln!(
        &mut out,
        "| 思考 (Thinking) | {} |",
        payload.buckets.agent_thinking
    );
    let _ = writeln!(
        &mut out,
        "| ツール引数 | {} |",
        payload.buckets.tool_call_args
    );
    let _ = writeln!(
        &mut out,
        "| ツール出力 | {} |",
        payload.buckets.tool_call_outputs
    );
    let _ = writeln!(
        &mut out,
        "| システムツール定義 | {} |",
        payload.buckets.system_tools
    );
    let _ = writeln!(
        &mut out,
        "| システムプロンプト | {} |",
        payload.buckets.system_prompt
    );
    let _ = writeln!(
        &mut out,
        "| システムメッセージ | {} |",
        payload.buckets.system_messages
    );
    let _ = writeln!(
        &mut out,
        "| チェックポイントバッファ | {} |",
        payload.buckets.checkpoint_buffer
    );
    let _ = writeln!(&mut out, "| 空き領域 | {} |", payload.buckets.free_space);

    if !payload.heavy_tool_calls.is_empty() {
        out.push_str("\n## 重いツール呼び出し Top 15\n\n");
        out.push_str("| Step | ツール | 概要 | 推定トークン |\n");
        out.push_str("| ---: | --- | --- | ---: |\n");
        for item in &payload.heavy_tool_calls {
            let _ = writeln!(
                &mut out,
                "| {} | {} | {} | {} |",
                item.step_index,
                escape_markdown_cell(&item.tool_name),
                escape_markdown_cell(&item.label),
                item.tokens
            );
        }
    }

    if !payload.spawned_subagents.is_empty() {
        out.push_str("\n## サブエージェント\n\n");
        out.push_str("| Step | 種別 | ロール | モデル | 子セッション ID |\n");
        out.push_str("| ---: | --- | --- | --- | --- |\n");
        for sub in &payload.spawned_subagents {
            let cid = sub.conversation_id.as_deref().unwrap_or("-");
            let _ = writeln!(
                &mut out,
                "| {} | {} | {} | {} | {} |",
                sub.step_index,
                escape_markdown_cell(&sub.type_name),
                escape_markdown_cell(&sub.role),
                escape_markdown_cell(&sub.model),
                escape_markdown_cell(cid)
            );
        }
    }

    out
}

fn calc_hit_percent(input: u64, cached: u64) -> f64 {
    if input == 0 {
        0.0
    } else {
        (cached as f64 / input as f64) * 100.0
    }
}

fn push_csv_row(out: &mut String, fields: &[String]) {
    for (idx, field) in fields.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&escape_csv_field(field));
    }
    out.push_str("\r\n");
}

fn daily_csv_fields(point: &DailyUsagePoint, section: Option<&str>) -> Vec<String> {
    let hit = format!(
        "{:.1}",
        calc_hit_percent(point.input_tokens, point.cached_tokens)
    );
    let mut fields = Vec::with_capacity(8);
    if let Some(sec) = section {
        fields.push(sec.to_string());
    }
    fields.push(point.date_ymd.clone());
    fields.push(point.session_count.to_string());
    fields.push(point.input_tokens.to_string());
    fields.push(point.cached_tokens.to_string());
    fields.push(hit);
    fields.push(point.output_tokens.to_string());
    fields.push(point.compaction_count.to_string());
    fields
}

fn breakdown_csv_fields(row: &UsageBreakdownRow, section: Option<&str>) -> Vec<String> {
    let hit = format!(
        "{:.1}",
        calc_hit_percent(row.input_tokens, row.cached_tokens)
    );
    let mut fields = Vec::with_capacity(8);
    if let Some(sec) = section {
        fields.push(sec.to_string());
    }
    fields.push(row.label.clone());
    fields.push(row.session_count.to_string());
    fields.push(row.input_tokens.to_string());
    fields.push(row.cached_tokens.to_string());
    fields.push(hit);
    fields.push(row.output_tokens.to_string());
    fields.push(row.compaction_count.to_string());
    fields
}

/// Formats a single usage breakdown table as RFC 4180 CSV with formula-injection protection.
pub fn format_usage_table_csv(report: &UsageReport, kind: UsageTableKind) -> String {
    let mut out = String::new();
    let key_header = match kind {
        UsageTableKind::Daily => "date",
        UsageTableKind::ByModel => "model",
        UsageTableKind::ByProject => "project",
        UsageTableKind::BySurface => "surface",
    };
    push_csv_row(
        &mut out,
        &[
            key_header.to_string(),
            "sessions".to_string(),
            "input_tokens".to_string(),
            "cached_tokens".to_string(),
            "cache_hit_percent".to_string(),
            "output_tokens".to_string(),
            "compactions".to_string(),
        ],
    );

    match kind {
        UsageTableKind::Daily => {
            for point in &report.daily {
                push_csv_row(&mut out, &daily_csv_fields(point, None));
            }
        }
        UsageTableKind::ByModel => {
            for row in &report.by_model {
                push_csv_row(&mut out, &breakdown_csv_fields(row, None));
            }
        }
        UsageTableKind::ByProject => {
            for row in &report.by_project {
                push_csv_row(&mut out, &breakdown_csv_fields(row, None));
            }
        }
        UsageTableKind::BySurface => {
            for row in &report.by_surface {
                push_csv_row(&mut out, &breakdown_csv_fields(row, None));
            }
        }
    }

    out
}

/// Formats all 4 usage tables (daily, model, project, surface) into a single RFC 4180 CSV.
pub fn format_usage_report_csv(report: &UsageReport) -> String {
    let mut out = String::new();
    push_csv_row(
        &mut out,
        &[
            "section".to_string(),
            "name".to_string(),
            "sessions".to_string(),
            "input_tokens".to_string(),
            "cached_tokens".to_string(),
            "cache_hit_percent".to_string(),
            "output_tokens".to_string(),
            "compactions".to_string(),
        ],
    );

    for point in &report.daily {
        push_csv_row(
            &mut out,
            &daily_csv_fields(point, Some(UsageTableKind::Daily.section_key())),
        );
    }
    for row in &report.by_model {
        push_csv_row(
            &mut out,
            &breakdown_csv_fields(row, Some(UsageTableKind::ByModel.section_key())),
        );
    }
    for row in &report.by_project {
        push_csv_row(
            &mut out,
            &breakdown_csv_fields(row, Some(UsageTableKind::ByProject.section_key())),
        );
    }
    for row in &report.by_surface {
        push_csv_row(
            &mut out,
            &breakdown_csv_fields(row, Some(UsageTableKind::BySurface.section_key())),
        );
    }

    out
}

/// Formats a single usage breakdown table as Markdown.
pub fn format_usage_table_markdown(report: &UsageReport, kind: UsageTableKind) -> String {
    let row_count = match kind {
        UsageTableKind::Daily => report.daily.len(),
        UsageTableKind::ByModel => report.by_model.len(),
        UsageTableKind::ByProject => report.by_project.len(),
        UsageTableKind::BySurface => report.by_surface.len(),
    };
    let mut out = String::with_capacity(256 + row_count * 96);
    append_usage_table_markdown(&mut out, report, kind);
    out
}

fn append_usage_table_markdown(out: &mut String, report: &UsageReport, kind: UsageTableKind) {
    let first_col = match kind {
        UsageTableKind::Daily => "日付",
        UsageTableKind::ByModel => "モデル",
        UsageTableKind::ByProject => "プロジェクト",
        UsageTableKind::BySurface => "サーフェス",
    };

    let _ = writeln!(
        out,
        "| {first_col} | セッション数 | 入力トークン | キャッシュトークン | キャッシュ率 | 出力トークン | Compaction |"
    );
    out.push_str("| --- | ---: | ---: | ---: | ---: | ---: | ---: |\n");

    match kind {
        UsageTableKind::Daily => {
            for point in &report.daily {
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {} | {:.1}% | {} | {} |",
                    escape_markdown_cell(&point.date_ymd),
                    point.session_count,
                    point.input_tokens,
                    point.cached_tokens,
                    calc_hit_percent(point.input_tokens, point.cached_tokens),
                    point.output_tokens,
                    point.compaction_count
                );
            }
        }
        UsageTableKind::ByModel | UsageTableKind::ByProject | UsageTableKind::BySurface => {
            let rows = match kind {
                UsageTableKind::ByModel => &report.by_model,
                UsageTableKind::ByProject => &report.by_project,
                UsageTableKind::BySurface => &report.by_surface,
                UsageTableKind::Daily => unreachable!(),
            };
            for row in rows {
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {} | {:.1}% | {} | {} |",
                    escape_markdown_cell(&row.label),
                    row.session_count,
                    row.input_tokens,
                    row.cached_tokens,
                    calc_hit_percent(row.input_tokens, row.cached_tokens),
                    row.output_tokens,
                    row.compaction_count
                );
            }
        }
    }
}

/// Formats the complete usage report (summary KPIs + daily, model, project, surface tables) as Markdown.
pub fn format_usage_report_markdown(report: &UsageReport) -> String {
    let total_rows = report.daily.len()
        + report.by_model.len()
        + report.by_project.len()
        + report.by_surface.len();
    let mut out = String::with_capacity(1024 + total_rows * 96);
    let _ = writeln!(&mut out, "# 期間統計レポート ({})\n", report.period.label());
    let _ = writeln!(
        &mut out,
        "- **対象セッション数**: {}（解析済み {} / スキップ {}）",
        report.total_sessions, report.analyzed_sessions, report.skipped_sessions
    );
    let _ = writeln!(
        &mut out,
        "- **累計入力トークン**: {}",
        report.total_input_tokens
    );
    let _ = writeln!(
        &mut out,
        "- **累計キャッシュトークン**: {}（キャッシュ率 {:.1}%）",
        report.total_cached_tokens,
        report.cache_hit_ratio * 100.0
    );
    let _ = writeln!(
        &mut out,
        "- **累計出力トークン**: {}",
        report.total_output_tokens
    );
    let _ = writeln!(
        &mut out,
        "- **Compaction 合計**: {}",
        report.total_compactions
    );
    if report.truncated {
        out.push_str("- **注記**: セッション件数上限により一部を切り捨てて集計しています。\n");
    }

    for kind in [
        UsageTableKind::Daily,
        UsageTableKind::ByModel,
        UsageTableKind::ByProject,
        UsageTableKind::BySurface,
    ] {
        let _ = writeln!(&mut out, "\n## {}\n", kind.title_ja());
        append_usage_table_markdown(&mut out, report, kind);
    }

    out
}

#[cfg(test)]
#[cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
mod tests {
    use super::*;
    use crate::analyzer::{
        CacheStats, CompactionEvent, ContextBuckets, HeavyToolCall, SpawnedSubagent,
    };
    use crate::models::ModelInfo;
    use crate::paths::Surface;
    use crate::usage::UsagePeriod;
    use tempfile::TempDir;

    fn sample_analysis() -> ConversationAnalysis {
        ConversationAnalysis {
            conversation_id: "conv-12345678".to_string(),
            found: true,
            exact: true,
            model: ModelInfo {
                model_id: "gemini-3-pro".to_string(),
                model_label: "Gemini 3 Pro".to_string(),
                context_limit: 1_000_000,
                model_max_tokens: 1_000_000,
                limit_source: "catalog".to_string(),
                raw_model_id: None,
                raw_model_slug: None,
            },
            context_limit: 1_000_000,
            used_tokens: 120_000,
            free_tokens: 880_000,
            used_percent: 12.0,
            step_count: 14,
            planner_turn_count: 5,
            last_step_at: Some("2026-12-03T12:00:00Z".to_string()),
            cache: CacheStats {
                last_prompt_tokens: 100_000,
                since_last_cache_tokens: 20_000,
                cached_tokens: 80_000,
                cache_hit_ratio: 0.8,
                last_output_tokens: 2_500,
                cumulative_input_tokens: 300_000,
                cumulative_cached_tokens: 240_000,
                session_cache_hit_ratio: 0.8,
                cumulative_output_tokens: 10_000,
            },
            compactions: vec![CompactionEvent {
                step_index: 9,
                before_tokens: 200_000,
                after_tokens: Some(80_000),
                saved_tokens: 120_000,
                summary_tokens: 4_000,
                created_at: Some("2026-12-03T11:50:00Z".to_string()),
                is_explicit: true,
            }],
            total_saved_tokens: 120_000,
            buckets: ContextBuckets {
                user_messages: 10_000,
                agent_replies: 20_000,
                agent_thinking: 15_000,
                tool_call_args: 5_000,
                tool_call_outputs: 50_000,
                system_tools: 10_000,
                system_prompt: 5_000,
                system_messages: 3_000,
                checkpoint_buffer: 2_000,
                free_space: 880_000,
                customization_breakdown: None,
            },
            turns_history: Vec::new(),
            heavy_tool_calls: vec![HeavyToolCall {
                step_index: 4,
                tool_name: "read_file".to_string(),
                label: "src/main.rs | pipe\nline".to_string(),
                target_path: Some("src/main.rs".to_string()),
                tokens: 12_345,
            }],
            total_tool_calls: 6,
            step_summaries: Vec::new(),
            spawned_subagents: vec![SpawnedSubagent {
                type_name: "research".to_string(),
                role: "Code Researcher".to_string(),
                model: "gemini-3-flash".to_string(),
                conversation_id: Some("sub-999".to_string()),
                step_index: 7,
            }],
            db_busy: false,
        }
    }

    fn sample_summary() -> SessionSummary {
        SessionSummary {
            conversation_id: "conv-12345678".to_string(),
            surface: Surface::App,
            app_data_dir: PathBuf::from("C:/tmp/antigravity"),
            title: "Phase 3E | Test".to_string(),
            preview: String::new(),
            display_title: "Phase 3E | Test".to_string(),
            agent_name: String::new(),
            parent_conversation_id: String::new(),
            root_session_id: "conv-12345678".to_string(),
            root_title: "Phase 3E | Test".to_string(),
            is_subagent: false,
            nesting_depth: 0,
            project_id: "proj-1".to_string(),
            project_key: "proj-1".to_string(),
            project_label: "agy-monitor".to_string(),
            workspace_keys: Vec::new(),
            last_modified_ms: 0,
            effective_mtime_ms: 0,
            has_transcript: true,
            has_db: true,
            model_label: "Gemini 3 Pro".to_string(),
        }
    }

    fn sample_usage_report() -> UsageReport {
        UsageReport {
            period: UsagePeriod::Last7Days,
            total_sessions: 3,
            analyzed_sessions: 3,
            skipped_sessions: 0,
            total_input_tokens: 100_000,
            total_cached_tokens: 75_000,
            total_output_tokens: 5_000,
            cache_hit_ratio: 0.75,
            total_compactions: 1,
            daily: vec![DailyUsagePoint {
                date_ymd: "2026-12-03".to_string(),
                session_count: 3,
                input_tokens: 100_000,
                cached_tokens: 75_000,
                output_tokens: 5_000,
                compaction_count: 1,
            }],
            by_model: vec![UsageBreakdownRow {
                key: "gemini-3-pro".to_string(),
                label: "Gemini 3 Pro".to_string(),
                session_count: 3,
                input_tokens: 100_000,
                cached_tokens: 75_000,
                output_tokens: 5_000,
                compaction_count: 1,
            }],
            by_project: vec![
                UsageBreakdownRow {
                    key: "p1".to_string(),
                    label: "=SUM(A1:A2), \"quoted\"\nnext".to_string(),
                    session_count: 2,
                    input_tokens: 60_000,
                    cached_tokens: 45_000,
                    output_tokens: 3_000,
                    compaction_count: 1,
                },
                UsageBreakdownRow {
                    key: "p2".to_string(),
                    label: "+cmd|calc".to_string(),
                    session_count: 1,
                    input_tokens: 40_000,
                    cached_tokens: 30_000,
                    output_tokens: 2_000,
                    compaction_count: 0,
                },
            ],
            by_surface: vec![UsageBreakdownRow {
                key: "app".to_string(),
                label: "App".to_string(),
                session_count: 3,
                input_tokens: 100_000,
                cached_tokens: 75_000,
                output_tokens: 5_000,
                compaction_count: 1,
            }],
            heavy_tools: Vec::new(),
            sessions: Vec::new(),
            truncated: false,
        }
    }

    #[test]
    fn exp_01_session_summary_markdown_and_json() {
        let analysis = sample_analysis();
        let summary = sample_summary();

        let md = format_session_summary_markdown(&analysis, Some(&summary));
        assert!(md.contains("# セッション診断サマリー"));
        assert!(md.contains("Phase 3E \\| Test"));
        assert!(md.contains("`conv-12345678`"));
        assert!(md.contains("Gemini 3 Pro"));
        assert!(md.contains("src/main.rs \\| pipe line"));
        assert!(md.contains("sub-999"));

        let json_str = format_session_summary_json(&analysis, Some(&summary)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(v["schema_version"], EXPORT_SCHEMA_VERSION);
        assert_eq!(v["conversation_id"], "conv-12345678");
        assert_eq!(v["used_tokens"], 120_000);
        assert_eq!(v["compaction_count"], 1);
        assert_eq!(v["heavy_tool_calls"].as_array().unwrap().len(), 1);
        assert_eq!(v["spawned_subagents"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn exp_02_csv_escaping_and_formula_injection_guard() {
        assert_eq!(escape_csv_field("plain"), "plain");
        assert_eq!(escape_csv_field("a,b"), "\"a,b\"");
        assert_eq!(escape_csv_field("a\"b"), "\"a\"\"b\"");
        assert_eq!(escape_csv_field("line1\nline2"), "\"line1\nline2\"");
        assert_eq!(escape_csv_field("=1+1"), "'=1+1");
        assert_eq!(escape_csv_field("+SUM(A1)"), "'+SUM(A1)");
        assert_eq!(escape_csv_field("-2+3"), "'-2+3");
        assert_eq!(
            escape_csv_field("@HYPERLINK(\"x\")"),
            "\"'@HYPERLINK(\"\"x\"\")\""
        );
        assert_eq!(escape_csv_field("  =CMD()"), "'  =CMD()");
    }

    #[test]
    fn exp_03_usage_report_csv_and_markdown() {
        let report = sample_usage_report();

        let proj_csv = format_usage_table_csv(&report, UsageTableKind::ByProject);
        assert!(proj_csv.starts_with("project,sessions,input_tokens,cached_tokens,cache_hit_percent,output_tokens,compactions\r\n"));
        assert!(
            proj_csv
                .contains("\"'=SUM(A1:A2), \"\"quoted\"\"\nnext\",2,60000,45000,75.0,3000,1\r\n")
        );
        assert!(proj_csv.contains("'+cmd|calc,1,40000,30000,75.0,2000,0\r\n"));

        let all_csv = format_usage_report_csv(&report);
        assert!(all_csv.contains("daily,2026-12-03,3,100000,75000,75.0,5000,1\r\n"));
        assert!(all_csv.contains("model,Gemini 3 Pro,3,100000,75000,75.0,5000,1\r\n"));
        assert!(all_csv.contains("surface,App,3,100000,75000,75.0,5000,1\r\n"));

        let md = format_usage_report_markdown(&report);
        assert!(md.contains("# 期間統計レポート (7日間)"));
        assert!(md.contains("## 日別"));
        assert!(md.contains("## モデル別"));
        assert!(md.contains("## プロジェクト別"));
        assert!(md.contains("## サーフェス別"));
        assert!(md.contains("+cmd\\|calc"));
    }

    #[test]
    fn exp_04_rejects_gemini_dir_and_handles_collisions() {
        let tmp = TempDir::new().unwrap();
        let fake_gemini = tmp.path().join("custom_gemini");
        fs::create_dir_all(&fake_gemini).unwrap();

        let err = write_export_file_with_timestamp(
            &fake_gemini.join("exports"),
            "session",
            "20261203-120000",
            "md",
            "hello",
            Some(&fake_gemini),
        )
        .unwrap_err();
        assert!(matches!(err, ExportError::ForbiddenGeminiPath(_)));

        let dot_gemini = tmp.path().join(".gemini").join("exports");
        let err2 = validate_export_path(&dot_gemini.join("out.csv"), None).unwrap_err();
        assert!(matches!(err2, ExportError::ForbiddenGeminiPath(_)));

        let safe_dir = tmp.path().join("safe_exports");
        let p1 = write_export_file_with_timestamp(
            &safe_dir,
            "usage",
            "20261203-120000",
            "csv",
            "first",
            Some(&fake_gemini),
        )
        .unwrap();
        let p2 = write_export_file_with_timestamp(
            &safe_dir,
            "usage",
            "20261203-120000",
            "csv",
            "second",
            Some(&fake_gemini),
        )
        .unwrap();

        assert_eq!(p1.file_name().unwrap(), "usage_20261203-120000.csv");
        assert_eq!(p2.file_name().unwrap(), "usage_20261203-120000_1.csv");
        assert_eq!(fs::read_to_string(&p1).unwrap(), "first");
        assert_eq!(fs::read_to_string(&p2).unwrap(), "second");
    }

    #[test]
    fn exp_05_relative_paths_and_dot_inside_gemini_are_rejected() {
        let tmp = TempDir::new().unwrap();
        let fake_gemini = tmp.path().join("custom_gemini");
        fs::create_dir_all(&fake_gemini).unwrap();

        // When CWD is inside gemini_root, non-existent relative paths and "." must be rejected.
        assert!(is_path_inside_gemini_with_base(
            Path::new("exports"),
            Some(&fake_gemini),
            Some(&fake_gemini),
        ));
        assert!(is_path_inside_gemini_with_base(
            Path::new("./agy-monitor-exports"),
            Some(&fake_gemini),
            Some(&fake_gemini),
        ));
        assert!(is_path_inside_gemini_with_base(
            Path::new("."),
            Some(&fake_gemini),
            Some(&fake_gemini),
        ));

        // When CWD is inside a `.gemini` directory (even without explicit gemini_root),
        // relative paths and "." must still be rejected.
        let dot_gemini = tmp.path().join(".gemini");
        fs::create_dir_all(&dot_gemini).unwrap();
        assert!(is_path_inside_gemini_with_base(
            Path::new("exports"),
            None,
            Some(&dot_gemini),
        ));
        assert!(is_path_inside_gemini_with_base(
            Path::new("."),
            None,
            Some(&dot_gemini),
        ));

        // Relative non-existent gemini_root and relative target under it must also be caught.
        assert!(is_path_inside_gemini_with_base(
            Path::new("nonexistent_gemini/exports"),
            Some(Path::new("nonexistent_gemini")),
            Some(tmp.path()),
        ));

        // Sibling relative path outside gemini_root remains allowed.
        assert!(!is_path_inside_gemini_with_base(
            Path::new("safe_exports"),
            Some(&fake_gemini),
            Some(tmp.path()),
        ));
    }
}
