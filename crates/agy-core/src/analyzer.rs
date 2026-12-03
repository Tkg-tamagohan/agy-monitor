use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::CoreError;
use crate::fingerprint::TranscriptFingerprint;
use crate::models::{ModelInfo, detect_conversation_model};
use crate::sessions::is_valid_conv_id;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ToolCallJson {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub args: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TranscriptStep {
    #[serde(default)]
    pub step_index: Option<u64>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(rename = "type", default)]
    pub step_type: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub media: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub cache_read_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub tool_calls: Option<Vec<ToolCallJson>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnPoint {
    pub step_index: u64,
    pub prompt_tokens: u64,
    pub uncached_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub created_at: Option<String>,
    pub compacted: bool,
}

impl TurnPoint {
    pub fn cache_hit_percent(&self) -> f64 {
        if self.prompt_tokens == 0 {
            0.0
        } else {
            (self.cached_tokens as f64 / self.prompt_tokens as f64) * 100.0
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionEvent {
    pub step_index: u64,
    pub before_tokens: u64,
    pub after_tokens: Option<u64>,
    pub saved_tokens: u64,
    pub summary_tokens: u64,
    pub created_at: Option<String>,
    pub is_explicit: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeavyToolCall {
    pub step_index: u64,
    pub tool_name: String,
    pub label: String,
    pub target_path: Option<String>,
    pub tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepSummary {
    pub step_index: u64,
    pub step_type: String,
    pub source: String,
    pub status: String,
    pub created_at: Option<String>,
    pub prompt_tokens: u64,
    pub uncached_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub est_tokens: u64,
    pub compacted: bool,
    pub summary: String,
}

impl StepSummary {
    pub fn cache_hit_percent(&self) -> f64 {
        if self.prompt_tokens == 0 {
            0.0
        } else {
            (self.cached_tokens as f64 / self.prompt_tokens as f64) * 100.0
        }
    }
}

pub const CACHE_HIT_DROP_THRESHOLD_POINTS: f64 = 20.0;

/// Returns a flag per step indicating whether `Hit%` dropped by at least
/// `CACHE_HIT_DROP_THRESHOLD_POINTS` (20.0 percentage points) compared to the
/// previous step with `prompt_tokens > 0` while `compacted == false`.
/// Explicit `CHECKPOINT` steps reset the comparison baseline so the first
/// measured response after compaction is never falsely flagged.
/// The first turn with `prompt_tokens > 0` and any step with `prompt_tokens == 0`
/// are never flagged.
pub fn detect_cache_hit_drops(steps: &[StepSummary]) -> Vec<bool> {
    let mut drops = Vec::with_capacity(steps.len());
    let mut prev_hit: Option<f64> = None;

    for step in steps {
        if step.step_type == "CHECKPOINT" {
            drops.push(false);
            prev_hit = None;
            continue;
        }
        if step.prompt_tokens == 0 {
            drops.push(false);
            if step.compacted {
                prev_hit = None;
            }
            continue;
        }
        let cur_hit = step.cache_hit_percent();
        let is_drop = match prev_hit {
            Some(prev) if !step.compacted => {
                (prev - cur_hit) >= CACHE_HIT_DROP_THRESHOLD_POINTS - 1e-9
            }
            _ => false,
        };
        drops.push(is_drop);
        prev_hit = Some(cur_hit);
    }

    drops
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnedSubagent {
    pub type_name: String,
    pub role: String,
    pub model: String,
    pub conversation_id: Option<String>,
    pub step_index: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CustomizationBreakdown {
    pub mcp_tools: u64,
    pub mcp_instructions: u64,
    pub rules_files: u64,
    pub skills_index: u64,
    pub custom_agents: u64,
    pub mcp_deferred: u64,
    pub skills_deferred: u64,
    pub rules_deferred: u64,
}

fn custom_always_sum(breakdown: &CustomizationBreakdown) -> u64 {
    breakdown.mcp_tools
        + breakdown.mcp_instructions
        + breakdown.rules_files
        + breakdown.skills_index
        + breakdown.custom_agents
}

/// Proportionally scales the 5 always-loaded fields of `breakdown` so their sum
/// equals `budget` when `custom_always_sum(breakdown) > budget`. Deferred fields
/// are left untouched. Returns the resulting always-loaded sum.
fn scale_customization_always_to_budget(
    breakdown: &mut CustomizationBreakdown,
    budget: u64,
) -> u64 {
    let total = custom_always_sum(breakdown);
    if total <= budget || total == 0 {
        return total;
    }

    let fields: [&mut u64; 5] = [
        &mut breakdown.mcp_tools,
        &mut breakdown.mcp_instructions,
        &mut breakdown.rules_files,
        &mut breakdown.skills_index,
        &mut breakdown.custom_agents,
    ];

    let total_u128 = u128::from(total);
    let budget_u128 = u128::from(budget);
    let mut floored = [0u64; 5];
    let mut remainders = [(0u128, 0usize); 5];
    let mut floored_sum: u64 = 0;

    for (idx, field) in fields.iter().enumerate() {
        let orig = **field;
        if orig == 0 {
            remainders[idx] = (0, idx);
            continue;
        }
        let numerator = u128::from(orig) * budget_u128;
        let q = (numerator / total_u128) as u64;
        let r = numerator % total_u128;
        floored[idx] = q;
        floored_sum += q;
        remainders[idx] = (r, idx);
    }

    let mut leftover = budget.saturating_sub(floored_sum);
    if leftover > 0 {
        remainders.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for (rem, idx) in remainders {
            if leftover == 0 {
                break;
            }
            if *fields[idx] > 0 && rem > 0 {
                floored[idx] += 1;
                leftover -= 1;
            }
        }
    }

    for (idx, field) in fields.into_iter().enumerate() {
        *field = floored[idx];
    }

    custom_always_sum(breakdown)
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ContextBuckets {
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
    /// Phase 2 customization/MCP breakdown (populated when available).
    pub customization_breakdown: Option<CustomizationBreakdown>,
}

impl ContextBuckets {
    pub fn active_total(&self) -> u64 {
        let custom_sum = self
            .customization_breakdown
            .as_ref()
            .map(custom_always_sum)
            .unwrap_or(0);
        self.user_messages
            + self.agent_replies
            + self.agent_thinking
            + self.tool_call_args
            + self.tool_call_outputs
            + self.system_tools
            + self.system_prompt
            + self.system_messages
            + self.checkpoint_buffer
            + custom_sum
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheStats {
    pub last_prompt_tokens: u64,
    pub since_last_cache_tokens: u64,
    pub cached_tokens: u64,
    pub cache_hit_ratio: f64,
    pub last_output_tokens: u64,
    pub cumulative_input_tokens: u64,
    pub cumulative_cached_tokens: u64,
    pub session_cache_hit_ratio: f64,
    pub cumulative_output_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationAnalysis {
    pub conversation_id: String,
    pub found: bool,
    pub exact: bool,
    pub model: ModelInfo,
    pub context_limit: u64,
    pub used_tokens: u64,
    pub free_tokens: u64,
    pub used_percent: f64,
    pub step_count: usize,
    pub planner_turn_count: usize,
    pub last_step_at: Option<String>,
    pub cache: CacheStats,
    pub compactions: Vec<CompactionEvent>,
    pub total_saved_tokens: u64,
    pub buckets: ContextBuckets,
    pub turns_history: Vec<TurnPoint>,
    pub heavy_tool_calls: Vec<HeavyToolCall>,
    pub total_tool_calls: usize,
    pub step_summaries: Vec<StepSummary>,
    pub spawned_subagents: Vec<SpawnedSubagent>,
    pub db_busy: bool,
}

/// Estimates token count based on punctuation density (JSON/code vs natural prose).
/// Strictly UTF-8 character-boundary safe.
pub fn est_text_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }

    let (char_len, sample_len, punct) = if text.is_ascii() {
        let bytes = text.as_bytes();
        let sample = &bytes[..bytes.len().min(2000)];
        let mut punct = 0usize;
        for &b in sample {
            if matches!(
                b,
                b'{' | b'}' | b'[' | b']' | b':' | b'"' | b'<' | b'>' | b'\\'
            ) {
                punct += 1;
            }
        }
        (bytes.len(), sample.len(), punct)
    } else {
        let mut char_len = 0usize;
        let mut punct = 0usize;
        let mut chars = text.chars();
        for ch in chars.by_ref().take(2000) {
            char_len += 1;
            if matches!(ch, '{' | '}' | '[' | ']' | ':' | '"' | '<' | '>' | '\\') {
                punct += 1;
            }
        }
        let sample_len = char_len;
        char_len += chars.count();
        (char_len, sample_len, punct)
    };

    let density = if sample_len > 0 {
        punct as f64 / sample_len as f64
    } else {
        0.0
    };
    let chars_per_token = if density > 0.08 { 3.45 } else { 3.85 };
    ((char_len as f64) / chars_per_token).ceil().max(1.0) as u64
}

pub fn est_step_tokens(step: &TranscriptStep) -> u64 {
    let mut tok = 0;
    if let Some(content) = step.content.as_deref()
        && !content.is_empty()
    {
        tok += est_text_tokens(content);
    }
    if let Some(media) = step.media.as_ref() {
        tok += (media.len() as u64) * 258;
    }
    tok + 6
}

pub fn parse_transcript_steps(raw_text: &str) -> Vec<TranscriptStep> {
    let mut steps = Vec::with_capacity(raw_text.len() / 512);
    for line in raw_text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(step) = serde_json::from_str::<TranscriptStep>(line) {
            steps.push(step);
        }
        // Torn trailing or malformed JSONL line is safely skipped.
    }
    steps
}

fn split_planner_output(step: &TranscriptStep, total_out: u64) -> (u64, u64, u64) {
    if total_out == 0 {
        return (0, 0, 0);
    }
    let reply_chars = step
        .content
        .as_deref()
        .map(|s| s.chars().count())
        .unwrap_or(0);
    let think_chars = step
        .thinking
        .as_deref()
        .map(|s| s.chars().count())
        .unwrap_or(0);
    let tc_chars = match step.tool_calls.as_ref() {
        Some(tcs) if !tcs.is_empty() => serde_json::to_string(tcs)
            .map(|s| s.chars().count())
            .unwrap_or(0),
        _ => 0,
    };
    let sum = reply_chars + think_chars + tc_chars;
    if sum == 0 {
        return (total_out, 0, 0);
    }
    let thinking = ((total_out as f64 * think_chars as f64) / sum as f64).round() as u64;
    let tool_args = ((total_out as f64 * tc_chars as f64) / sum as f64).round() as u64;
    let replies = total_out.saturating_sub(thinking + tool_args);
    (replies, thinking, tool_args)
}

pub fn reconcile_active_buckets(buckets: &mut ContextBuckets, target_total: u64) {
    let current = buckets.active_total();
    if target_total == current {
        return;
    }
    if target_total > current {
        buckets.system_prompt += target_total - current;
        return;
    }

    let mut remaining = current - target_total;
    let fields: [&mut u64; 9] = [
        &mut buckets.agent_thinking,
        &mut buckets.tool_call_outputs,
        &mut buckets.agent_replies,
        &mut buckets.system_prompt,
        &mut buckets.user_messages,
        &mut buckets.tool_call_args,
        &mut buckets.system_tools,
        &mut buckets.system_messages,
        &mut buckets.checkpoint_buffer,
    ];

    for slot in fields {
        if remaining == 0 {
            break;
        }
        let take = (*slot).min(remaining);
        *slot -= take;
        remaining -= take;
    }

    if remaining > 0
        && let Some(custom) = buckets.customization_breakdown.as_mut()
    {
        let custom_fields: [&mut u64; 5] = [
            &mut custom.custom_agents,
            &mut custom.skills_index,
            &mut custom.rules_files,
            &mut custom.mcp_instructions,
            &mut custom.mcp_tools,
        ];
        for slot in custom_fields {
            if remaining == 0 {
                break;
            }
            let take = (*slot).min(remaining);
            *slot -= take;
            remaining -= take;
        }
    }
}

pub fn analyze_conversation(
    app_data: &Path,
    conv_id: &str,
    explicit_context_limit: Option<u64>,
    pbtxt_override: Option<&Path>,
) -> std::result::Result<ConversationAnalysis, CoreError> {
    analyze_conversation_with_meta(app_data, conv_id, explicit_context_limit, pbtxt_override)
        .map(|(analysis, _)| analysis)
}

pub(crate) fn analyze_conversation_with_meta(
    app_data: &Path,
    conv_id: &str,
    explicit_context_limit: Option<u64>,
    pbtxt_override: Option<&Path>,
) -> std::result::Result<(ConversationAnalysis, bool), CoreError> {
    analyze_conversation_with_meta_and_customizations(
        app_data,
        conv_id,
        explicit_context_limit,
        pbtxt_override,
        None,
    )
}

pub(crate) fn analyze_conversation_with_meta_and_customizations(
    app_data: &Path,
    conv_id: &str,
    explicit_context_limit: Option<u64>,
    pbtxt_override: Option<&Path>,
    customization_breakdown: Option<CustomizationBreakdown>,
) -> std::result::Result<(ConversationAnalysis, bool), CoreError> {
    if !is_valid_conv_id(conv_id) {
        return Err(CoreError::InvalidConversationId(conv_id.to_string()));
    }

    let model_res = detect_conversation_model(app_data, conv_id, pbtxt_override);
    let model_from_db = model_res.model_from_db;
    let model_info = model_res.info;
    let context_limit = explicit_context_limit
        .filter(|&v| v > 0)
        .unwrap_or(model_info.context_limit);

    let conv_brain_dir = app_data.join("brain").join(conv_id);
    let logs_dir = conv_brain_dir.join(".system_generated").join("logs");
    let full_path = logs_dir.join("transcript_full.jsonl");
    let compact_path = logs_dir.join("transcript.jsonl");
    let tfp = TranscriptFingerprint::from_logs_dir(&logs_dir);

    let steps = load_combined_steps(&full_path, &compact_path, &tfp);

    if !tfp.exists() && !conv_brain_dir.exists() {
        return Ok((
            ConversationAnalysis {
                conversation_id: conv_id.to_string(),
                found: false,
                exact: false,
                model: model_info,
                context_limit,
                used_tokens: 0,
                free_tokens: context_limit,
                used_percent: 0.0,
                step_count: 0,
                planner_turn_count: 0,
                last_step_at: None,
                cache: CacheStats {
                    last_prompt_tokens: 0,
                    since_last_cache_tokens: 0,
                    cached_tokens: 0,
                    cache_hit_ratio: 0.0,
                    last_output_tokens: 0,
                    cumulative_input_tokens: 0,
                    cumulative_cached_tokens: 0,
                    session_cache_hit_ratio: 0.0,
                    cumulative_output_tokens: 0,
                },
                compactions: Vec::new(),
                total_saved_tokens: 0,
                buckets: ContextBuckets {
                    free_space: context_limit,
                    ..Default::default()
                },
                turns_history: Vec::new(),
                heavy_tool_calls: Vec::new(),
                total_tool_calls: 0,
                step_summaries: Vec::new(),
                spawned_subagents: Vec::new(),
                db_busy: model_res.db_busy,
            },
            model_from_db,
        ));
    }

    let mut planner_indices: Vec<usize> = Vec::new();
    let mut compactions: Vec<CompactionEvent> = Vec::new();
    let mut turns_history: Vec<TurnPoint> = Vec::new();
    let mut compacted_step_positions: HashSet<usize> = HashSet::new();
    let mut last_compaction_step_idx: Option<usize> = None;
    let mut last_checkpoint_summary_tokens: u64 = 0;
    let mut saw_explicit_checkpoint_since_last_planner = false;
    let mut last_planner_idx_so_far: Option<usize> = None;

    for (i, s) in steps.iter().enumerate() {
        let stype = s.step_type.as_deref().unwrap_or("");
        if stype == "CHECKPOINT" {
            compacted_step_positions.insert(i);
            let cp_prompt = s.input_tokens.unwrap_or(0) + s.cache_read_tokens.unwrap_or(0);
            let prev_planner_total = last_planner_idx_so_far
                .map(|pi| {
                    let ps = &steps[pi];
                    ps.input_tokens.unwrap_or(0)
                        + ps.cache_read_tokens.unwrap_or(0)
                        + ps.output_tokens.unwrap_or(0)
                })
                .unwrap_or(0);
            let before_tokens = if cp_prompt > 0 {
                cp_prompt
            } else {
                prev_planner_total
            };
            let summary_tokens = match s.output_tokens {
                Some(out) if out > 0 => out,
                _ => est_step_tokens(s),
            };

            let mut after_tokens = None;
            for next_step in steps.iter().skip(i + 1) {
                let ntype = next_step.step_type.as_deref().unwrap_or("");
                if ntype == "CHECKPOINT" {
                    break;
                }
                if ntype == "PLANNER_RESPONSE" {
                    let np = next_step.input_tokens.unwrap_or(0)
                        + next_step.cache_read_tokens.unwrap_or(0);
                    if np > 0 {
                        after_tokens = Some(np);
                        break;
                    }
                }
            }

            let saved_tokens = after_tokens
                .map(|a| before_tokens.saturating_sub(a))
                .unwrap_or(0);

            compactions.push(CompactionEvent {
                step_index: s.step_index.unwrap_or(i as u64),
                before_tokens,
                after_tokens,
                saved_tokens,
                summary_tokens,
                created_at: s.created_at.clone(),
                is_explicit: true,
            });
            last_compaction_step_idx = Some(i);
            last_checkpoint_summary_tokens = summary_tokens;
            saw_explicit_checkpoint_since_last_planner = true;
        } else if stype == "PLANNER_RESPONSE" {
            let inp = s.input_tokens.unwrap_or(0);
            let cache = s.cache_read_tokens.unwrap_or(0);
            let prompt_tokens = inp + cache;
            let output_tokens = s.output_tokens.unwrap_or(0);
            if prompt_tokens > 0 {
                let mut implicit_drop = false;
                if let Some(&prev_idx) = planner_indices.last()
                    && !saw_explicit_checkpoint_since_last_planner
                {
                    let prev_prompt = steps[prev_idx].input_tokens.unwrap_or(0)
                        + steps[prev_idx].cache_read_tokens.unwrap_or(0);
                    if prev_prompt > prompt_tokens {
                        let drop = prev_prompt - prompt_tokens;
                        let threshold = 5000.0_f64.max(prev_prompt as f64 * 0.12);
                        if (drop as f64) > threshold {
                            implicit_drop = true;
                            compacted_step_positions.insert(i);
                            last_compaction_step_idx = Some(i.saturating_sub(1));
                            last_checkpoint_summary_tokens = 0;
                            compactions.push(CompactionEvent {
                                step_index: s.step_index.unwrap_or(i as u64),
                                before_tokens: prev_prompt,
                                after_tokens: Some(prompt_tokens),
                                saved_tokens: drop,
                                summary_tokens: 0,
                                created_at: s.created_at.clone(),
                                is_explicit: false,
                            });
                        }
                    }
                }
                planner_indices.push(i);
                last_planner_idx_so_far = Some(i);
                turns_history.push(TurnPoint {
                    step_index: s.step_index.unwrap_or(i as u64),
                    prompt_tokens,
                    uncached_tokens: inp,
                    cached_tokens: cache,
                    output_tokens,
                    created_at: s.created_at.clone(),
                    compacted: saw_explicit_checkpoint_since_last_planner || implicit_drop,
                });
                saw_explicit_checkpoint_since_last_planner = false;
            }
        }
    }

    // Spawned subagents
    let mut spawned_subagents: Vec<SpawnedSubagent> = Vec::new();
    let mut seen_sub_ids: HashSet<String> = HashSet::new();
    for (i, s) in steps.iter().enumerate() {
        if s.step_type.as_deref() != Some("PLANNER_RESPONSE") {
            continue;
        }
        let Some(tool_calls) = s.tool_calls.as_ref() else {
            continue;
        };
        for (t_idx, tc) in tool_calls.iter().enumerate() {
            if tc.name.as_deref() == Some("invoke_subagent") {
                let result_step = steps.get(i + 1 + t_idx);
                let result_text = result_step
                    .and_then(|st| st.content.as_deref())
                    .unwrap_or("");
                let sub_id = find_first_uuid(result_text);
                let should_push = match &sub_id {
                    Some(id) => seen_sub_ids.insert(id.clone()),
                    None => true,
                };
                if should_push {
                    let args = tc.args.as_ref().and_then(|v| v.as_object());
                    let arg_str = |k: &str, default: &str| -> String {
                        args.and_then(|m| m.get(k))
                            .and_then(json_unquote)
                            .filter(|v| !v.is_empty())
                            .unwrap_or_else(|| default.to_string())
                    };
                    spawned_subagents.push(SpawnedSubagent {
                        type_name: arg_str("TypeName", "subagent"),
                        role: arg_str("Role", ""),
                        model: arg_str("Model", "inherit"),
                        conversation_id: sub_id,
                        step_index: s.step_index.unwrap_or(i as u64),
                    });
                }
            }
        }
    }

    // Baseline customization & system prompt estimation
    let first_prompt = planner_indices
        .first()
        .map(|&idx| {
            steps[idx].input_tokens.unwrap_or(0) + steps[idx].cache_read_tokens.unwrap_or(0)
        })
        .unwrap_or(0);

    let mut pre_first_user_est: u64 = 0;
    let mut pre_first_sys_est: u64 = 0;
    let pre_limit = planner_indices.first().copied().unwrap_or(steps.len());
    for st in steps.iter().take(pre_limit) {
        let tok = est_step_tokens(st);
        if st.step_type.as_deref() == Some("USER_INPUT") {
            pre_first_user_est += tok;
        } else {
            pre_first_sys_est += tok;
        }
    }

    let pre_steps_raw = pre_first_user_est + pre_first_sys_est;
    let pre_steps_clamped = if first_prompt > 0 {
        pre_steps_raw.min((first_prompt as f64 * 0.85).floor() as u64)
    } else {
        pre_steps_raw
    };
    let pre_scale = if pre_steps_raw > 0 {
        pre_steps_clamped as f64 / pre_steps_raw as f64
    } else {
        1.0
    };
    let first_user_tokens = (pre_first_user_est as f64 * pre_scale).round() as u64;
    let first_sys_msg_tokens = pre_steps_clamped.saturating_sub(first_user_tokens);
    let raw_fixed_baseline = first_prompt.saturating_sub(pre_steps_clamped);

    let mut resolved_breakdown = customization_breakdown.unwrap_or_else(|| {
        app_data
            .parent()
            .map(|gemini_dir| {
                crate::customizations::scan_customizations(
                    &crate::paths::GeminiPaths::from_gemini_dir(gemini_dir),
                )
                .breakdown
            })
            .unwrap_or_default()
    });

    let (mut system_tools_base, mut system_prompt_base) = if raw_fixed_baseline > 0 {
        let st = ((raw_fixed_baseline as f64 * 0.42).round() as u64).min(9500);
        let sp = raw_fixed_baseline.saturating_sub(st);
        (st, sp)
    } else {
        (4800, 5200)
    };
    let fixed_baseline_budget = system_tools_base + system_prompt_base;
    let scaled_custom_sum =
        scale_customization_always_to_budget(&mut resolved_breakdown, fixed_baseline_budget);

    let deduct_sp = system_prompt_base.min(scaled_custom_sum);
    system_prompt_base -= deduct_sp;
    let deduct_st = system_tools_base.min(scaled_custom_sum - deduct_sp);
    system_tools_base -= deduct_st;

    let mut buckets = ContextBuckets {
        system_tools: system_tools_base,
        system_prompt: system_prompt_base,
        customization_breakdown: Some(resolved_breakdown),
        ..Default::default()
    };

    let mut cumulative_input_tokens: u64 = 0;
    let mut cumulative_cached_tokens: u64 = 0;
    let mut cumulative_output_tokens: u64 = 0;
    for &idx in &planner_indices {
        cumulative_input_tokens +=
            steps[idx].input_tokens.unwrap_or(0) + steps[idx].cache_read_tokens.unwrap_or(0);
        cumulative_cached_tokens += steps[idx].cache_read_tokens.unwrap_or(0);
        cumulative_output_tokens += steps[idx].output_tokens.unwrap_or(0);
    }

    let fixed_baseline_sum = buckets.system_tools + buckets.system_prompt + scaled_custom_sum;
    for cp in &mut compactions {
        if cp.after_tokens.is_none() {
            let after = fixed_baseline_sum + cp.summary_tokens;
            cp.after_tokens = Some(after);
            cp.saved_tokens = cp.before_tokens.saturating_sub(after);
        }
    }

    let last_planner_idx = planner_indices.last().copied();
    let just_compacted_pending_planner = match (last_compaction_step_idx, last_planner_idx) {
        (Some(cp_idx), Some(lp_idx)) => cp_idx > lp_idx,
        (Some(_), None) => true,
        _ => false,
    };

    let mut heavy_tool_calls: Vec<HeavyToolCall> = Vec::new();
    let mut override_latest_cache: Option<(u64, u64, u64, f64, u64)> = None;

    if just_compacted_pending_planner {
        let cp_idx = last_compaction_step_idx.unwrap_or(0);
        buckets.checkpoint_buffer = last_checkpoint_summary_tokens;
        for st in steps.iter().skip(cp_idx + 1) {
            attribute_raw_step(
                st,
                est_step_tokens(st),
                None,
                &mut buckets,
                &mut heavy_tool_calls,
            );
        }
        let live_post_compact = buckets.active_total();
        let cp_step = &steps[cp_idx];
        turns_history.push(TurnPoint {
            step_index: cp_step.step_index.unwrap_or(cp_idx as u64),
            prompt_tokens: live_post_compact,
            uncached_tokens: live_post_compact,
            cached_tokens: 0,
            output_tokens: 0,
            created_at: cp_step.created_at.clone(),
            compacted: true,
        });
        override_latest_cache = Some((live_post_compact, live_post_compact, 0, 0.0, 0));
    } else if planner_indices.is_empty() {
        buckets.user_messages = pre_first_user_est;
        buckets.system_messages = pre_first_sys_est;
    } else {
        let anchor_pos = if let Some(cp_idx) = last_compaction_step_idx {
            planner_indices
                .iter()
                .position(|&p_idx| p_idx > cp_idx)
                .unwrap_or(0)
        } else {
            0
        };
        let anchor_step_idx = planner_indices[anchor_pos];
        let anchor_prompt = steps[anchor_step_idx].input_tokens.unwrap_or(0)
            + steps[anchor_step_idx].cache_read_tokens.unwrap_or(0);

        if last_compaction_step_idx.is_none() {
            buckets.user_messages = first_user_tokens;
            buckets.system_messages = first_sys_msg_tokens;
        } else {
            let current_custom = buckets
                .customization_breakdown
                .as_ref()
                .map(custom_always_sum)
                .unwrap_or(0);
            let max_fixed = (anchor_prompt as f64 * 0.85) as u64;
            if fixed_baseline_sum > max_fixed && fixed_baseline_sum > 0 {
                let s = (anchor_prompt as f64 * 0.85) / fixed_baseline_sum as f64;
                buckets.system_tools = (buckets.system_tools as f64 * s).round() as u64;
                buckets.system_prompt = (buckets.system_prompt as f64 * s).round() as u64;
                if let Some(custom) = buckets.customization_breakdown.as_mut() {
                    custom.mcp_tools = (custom.mcp_tools as f64 * s).round() as u64;
                    custom.mcp_instructions = (custom.mcp_instructions as f64 * s).round() as u64;
                    custom.rules_files = (custom.rules_files as f64 * s).round() as u64;
                    custom.skills_index = (custom.skills_index as f64 * s).round() as u64;
                    custom.custom_agents = (custom.custom_agents as f64 * s).round() as u64;
                }
            }
            let adjusted_custom = buckets
                .customization_breakdown
                .as_ref()
                .map(custom_always_sum)
                .unwrap_or(current_custom);
            let adjusted_fixed = buckets.system_tools + buckets.system_prompt + adjusted_custom;
            let available_post_fixed = anchor_prompt.saturating_sub(adjusted_fixed);

            let cp_idx = last_compaction_step_idx.unwrap_or(0);
            let mut post_cp_steps = Vec::new();
            let mut post_cp_est_sum: u64 = 0;
            for st in steps.iter().take(anchor_step_idx).skip(cp_idx + 1) {
                let est = est_step_tokens(st);
                post_cp_steps.push((st, est));
                post_cp_est_sum += est;
            }

            let cp_buf_weight = if last_checkpoint_summary_tokens > 0 {
                last_checkpoint_summary_tokens
            } else {
                available_post_fixed.saturating_sub(post_cp_est_sum)
            };
            let total_weight = cp_buf_weight + post_cp_est_sum;
            let mut allocated_post_cp: u64 = 0;

            if !post_cp_steps.is_empty() && available_post_fixed > 0 {
                for (st, est) in post_cp_steps {
                    let raw_tok = if total_weight <= available_post_fixed {
                        est
                    } else if total_weight > 0 {
                        ((available_post_fixed as f64 * est as f64) / total_weight as f64).round()
                            as u64
                    } else {
                        0
                    };
                    let tok = raw_tok.min(available_post_fixed.saturating_sub(allocated_post_cp));
                    allocated_post_cp += tok;
                    attribute_raw_step(st, tok, None, &mut buckets, &mut heavy_tool_calls);
                }
            }
            buckets.checkpoint_buffer = available_post_fixed.saturating_sub(allocated_post_cp);
        }

        // Attribute turn-by-turn deltas
        for k in (anchor_pos + 1)..planner_indices.len() {
            let prev_idx = planner_indices[k - 1];
            let cur_idx = planner_indices[k];
            let prev_step = &steps[prev_idx];
            let cur_step = &steps[cur_idx];
            let prev_prompt =
                prev_step.input_tokens.unwrap_or(0) + prev_step.cache_read_tokens.unwrap_or(0);
            let cur_prompt =
                cur_step.input_tokens.unwrap_or(0) + cur_step.cache_read_tokens.unwrap_or(0);
            let delta: i64 = cur_prompt as i64 - prev_prompt as i64;
            let prev_out = prev_step.output_tokens.unwrap_or(0);

            let mut intervening = Vec::new();
            let mut est_intervening_sum: u64 = 0;
            for st in steps.iter().take(cur_idx).skip(prev_idx + 1) {
                let est = est_step_tokens(st);
                intervening.push((st, est));
                est_intervening_sum += est;
            }

            let (actual_prev_out, actual_intervening) = if delta >= prev_out as i64 {
                (prev_out, (delta - prev_out as i64) as u64)
            } else if delta >= 0 {
                let d = delta as u64;
                let inter = d.min(est_intervening_sum);
                let out = d.saturating_sub(inter);
                (out, inter)
            } else {
                let mut rem_prune = (est_intervening_sum as i64 - delta).max(0) as u64;
                let take_think = buckets.agent_thinking.min(rem_prune);
                buckets.agent_thinking -= take_think;
                rem_prune -= take_think;
                if rem_prune > 0 {
                    let take_replies = buckets.agent_replies.min(rem_prune);
                    buckets.agent_replies -= take_replies;
                }
                (0, est_intervening_sum)
            };

            if actual_prev_out > 0 {
                let (replies, thinking, tool_args) =
                    split_planner_output(prev_step, actual_prev_out);
                buckets.agent_replies += replies;
                buckets.agent_thinking += thinking;
                buckets.tool_call_args += tool_args;
            }

            if actual_intervening > 0 && !intervening.is_empty() {
                let prev_calls = prev_step.tool_calls.as_deref().unwrap_or(&[]);
                let mut offset = 0usize;
                let mut allocated = 0u64;
                let count = intervening.len();
                let step_index = prev_step.step_index.unwrap_or(prev_idx as u64);

                for (m, (st, est)) in intervening.into_iter().enumerate() {
                    let tok = if m == count - 1 {
                        actual_intervening.saturating_sub(allocated)
                    } else if est_intervening_sum > 0 {
                        ((actual_intervening as f64 * est as f64) / est_intervening_sum as f64)
                            .round() as u64
                    } else {
                        ((actual_intervening as f64) / (count as f64)).round() as u64
                    };
                    allocated += tok;
                    attribute_raw_step(
                        st,
                        tok,
                        Some((prev_calls, &mut offset, step_index)),
                        &mut buckets,
                        &mut heavy_tool_calls,
                    );
                }
            }
        }

        // Final planner step + trailing steps
        if let Some(&last_idx) = planner_indices.last() {
            let last_step = &steps[last_idx];
            let last_prompt =
                last_step.input_tokens.unwrap_or(0) + last_step.cache_read_tokens.unwrap_or(0);
            let last_out = last_step.output_tokens.unwrap_or(0);
            let (rep, thk, tca) = split_planner_output(last_step, last_out);
            buckets.agent_replies += rep;
            buckets.agent_thinking += thk;
            buckets.tool_call_args += tca;

            let mut trailing_tokens: u64 = 0;
            let last_calls = last_step.tool_calls.as_deref().unwrap_or(&[]);
            let mut trailing_offset = 0usize;
            let last_step_index = last_step.step_index.unwrap_or(last_idx as u64);
            for st in steps.iter().skip(last_idx + 1) {
                let tok = est_step_tokens(st);
                trailing_tokens += tok;
                attribute_raw_step(
                    st,
                    tok,
                    Some((last_calls, &mut trailing_offset, last_step_index)),
                    &mut buckets,
                    &mut heavy_tool_calls,
                );
            }

            let exact_target = last_prompt + last_out + trailing_tokens;
            reconcile_active_buckets(&mut buckets, exact_target);
        }
    }

    let used_tokens = buckets.active_total();
    let free_tokens = context_limit.saturating_sub(used_tokens);
    buckets.free_space = free_tokens;

    let used_percent = if context_limit > 0 {
        let pct = (used_tokens as f64 / context_limit as f64) * 100.0;
        round_1dp(pct.min(100.0))
    } else {
        0.0
    };

    let latest_planner = planner_indices.last().map(|&idx| &steps[idx]);
    let (
        last_prompt_total,
        last_input_uncached,
        last_cache_read,
        cache_hit_ratio_frac,
        last_output_tokens,
    ) = if let Some(ov) = override_latest_cache {
        ov
    } else {
        let uncached = latest_planner.and_then(|s| s.input_tokens).unwrap_or(0);
        let cached = latest_planner
            .and_then(|s| s.cache_read_tokens)
            .unwrap_or(0);
        let total = uncached + cached;
        let ratio = if total > 0 {
            cached as f64 / total as f64
        } else {
            0.0
        };
        let out = latest_planner.and_then(|s| s.output_tokens).unwrap_or(0);
        (total, uncached, cached, ratio, out)
    };

    let session_cache_hit_ratio = if cumulative_input_tokens > 0 {
        round_1dp((cumulative_cached_tokens as f64 / cumulative_input_tokens as f64) * 100.0)
    } else {
        0.0
    };

    heavy_tool_calls.sort_by_key(|a| std::cmp::Reverse(a.tokens));
    let total_tool_calls = heavy_tool_calls.len();
    heavy_tool_calls.truncate(15);

    let total_saved_tokens = compactions.iter().map(|c| c.saved_tokens).sum();
    let step_summaries = build_step_summaries(&steps, &compacted_step_positions);
    let last_step_at = steps.last().and_then(|s| s.created_at.clone());

    Ok((
        ConversationAnalysis {
            conversation_id: conv_id.to_string(),
            found: true,
            exact: !planner_indices.is_empty() && !just_compacted_pending_planner,
            model: model_info,
            context_limit,
            used_tokens,
            free_tokens,
            used_percent,
            step_count: steps.len(),
            planner_turn_count: planner_indices.len(),
            last_step_at,
            cache: CacheStats {
                last_prompt_tokens: last_prompt_total,
                since_last_cache_tokens: last_input_uncached,
                cached_tokens: last_cache_read,
                cache_hit_ratio: round_1dp(cache_hit_ratio_frac * 100.0),
                last_output_tokens,
                cumulative_input_tokens,
                cumulative_cached_tokens,
                session_cache_hit_ratio,
                cumulative_output_tokens,
            },
            compactions,
            total_saved_tokens,
            buckets,
            turns_history,
            heavy_tool_calls,
            total_tool_calls,
            step_summaries,
            spawned_subagents,
            db_busy: model_res.db_busy,
        },
        model_from_db,
    ))
}

struct NoAllocStr;

impl<'de> serde::Deserialize<'de> for NoAllocStr {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = NoAllocStr;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string")
            }

            fn visit_str<E: serde::de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(NoAllocStr)
            }
        }
        deserializer.deserialize_str(Visitor)
    }
}

struct NoAllocSeq<T>(std::marker::PhantomData<T>);

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for NoAllocSeq<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor<T>(std::marker::PhantomData<T>);
        impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for Visitor<T> {
            type Value = NoAllocSeq<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a sequence")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<T>()?.is_some() {}
                Ok(NoAllocSeq(std::marker::PhantomData))
            }
        }
        deserializer.deserialize_seq(Visitor(std::marker::PhantomData))
    }
}

#[derive(Deserialize)]
struct ToolCallProbe {
    #[serde(rename = "name", default)]
    _name: Option<NoAllocStr>,
    #[serde(rename = "args", default)]
    _args: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct TranscriptStepProbe {
    #[serde(rename = "step_index", default)]
    _step_index: Option<u64>,
    #[serde(rename = "source", default)]
    _source: Option<NoAllocStr>,
    #[serde(rename = "type", default)]
    _step_type: Option<NoAllocStr>,
    #[serde(rename = "status", default)]
    _status: Option<NoAllocStr>,
    #[serde(rename = "created_at", default)]
    _created_at: Option<NoAllocStr>,
    #[serde(rename = "content", default)]
    _content: Option<NoAllocStr>,
    #[serde(rename = "thinking", default)]
    _thinking: Option<NoAllocStr>,
    #[serde(rename = "media", default)]
    _media: Option<NoAllocSeq<serde::de::IgnoredAny>>,
    #[serde(rename = "input_tokens", default)]
    _input_tokens: Option<u64>,
    #[serde(rename = "cache_read_tokens", default)]
    _cache_read_tokens: Option<u64>,
    #[serde(rename = "output_tokens", default)]
    _output_tokens: Option<u64>,
    #[serde(rename = "tool_calls", default)]
    _tool_calls: Option<NoAllocSeq<ToolCallProbe>>,
}

fn read_transcript_file_steps(path: &Path, skip_valid: usize, out: &mut Vec<TranscriptStep>) {
    let Ok(file) = File::open(path) else {
        return;
    };
    if skip_valid == 0
        && let Ok(meta) = file.metadata()
    {
        let est = (meta.len() as usize) / 512;
        if est > out.capacity().saturating_sub(out.len()) {
            out.reserve(est);
        }
    }
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut skipped = 0usize;

    loop {
        buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut buf) else {
            break;
        };
        if n == 0 {
            break;
        }
        let line_cow = match std::str::from_utf8(&buf) {
            Ok(s) => std::borrow::Cow::Borrowed(s),
            Err(_) => String::from_utf8_lossy(&buf),
        };
        let line = line_cow.trim();
        if line.is_empty() {
            continue;
        }
        if skipped < skip_valid {
            if serde_json::from_str::<TranscriptStepProbe>(line).is_ok() {
                skipped += 1;
            }
            continue;
        }
        if let Ok(step) = serde_json::from_str::<TranscriptStep>(line) {
            out.push(step);
        }
    }
}

fn load_combined_steps(
    full_path: &Path,
    compact_path: &Path,
    tfp: &TranscriptFingerprint,
) -> Vec<TranscriptStep> {
    if tfp.full.exists {
        let mut steps = Vec::new();
        read_transcript_file_steps(full_path, 0, &mut steps);
        if tfp.compact.exists && tfp.compact.mtime_ns > tfp.full.mtime_ns {
            let existing = steps.len();
            read_transcript_file_steps(compact_path, existing, &mut steps);
        }
        steps
    } else if tfp.compact.exists {
        let mut steps = Vec::new();
        read_transcript_file_steps(compact_path, 0, &mut steps);
        steps
    } else {
        Vec::new()
    }
}

fn attribute_raw_step(
    st: &TranscriptStep,
    tok: u64,
    heavy_ctx: Option<(&[ToolCallJson], &mut usize, u64)>,
    buckets: &mut ContextBuckets,
    heavy_tool_calls: &mut Vec<HeavyToolCall>,
) {
    let stype = st.step_type.as_deref().unwrap_or("");
    let src = st.source.as_deref().unwrap_or("");
    if stype == "USER_INPUT" {
        buckets.user_messages += tok;
    } else if src == "SYSTEM" || stype == "SYSTEM_MESSAGE" || stype == "CHECKPOINT" {
        buckets.system_messages += tok;
    } else if stype == "GENERIC" {
        buckets.tool_call_outputs += tok;
        if let Some((calls, offset, step_index)) = heavy_ctx
            && tok > 0
        {
            let tc_opt = calls.get(*offset);
            *offset += 1;
            if let Some(tc) = tc_opt {
                let (label, target_path) = describe_tool_call_short(tc);
                heavy_tool_calls.push(HeavyToolCall {
                    step_index,
                    tool_name: tc.name.clone().unwrap_or_else(|| "tool".to_string()),
                    label,
                    target_path,
                    tokens: tok,
                });
            }
        }
    } else {
        buckets.system_messages += tok;
    }
}

fn build_step_summaries(
    steps: &[TranscriptStep],
    compacted_positions: &HashSet<usize>,
) -> Vec<StepSummary> {
    steps
        .iter()
        .enumerate()
        .map(|(idx, s)| {
            let step_type = s.step_type.clone().unwrap_or_else(|| "UNKNOWN".to_string());
            let source = s.source.clone().unwrap_or_default();
            let status = s.status.clone().unwrap_or_default();
            let uncached_tokens = s.input_tokens.unwrap_or(0);
            let cached_tokens = s.cache_read_tokens.unwrap_or(0);
            let prompt_tokens = uncached_tokens + cached_tokens;
            let output_tokens = s.output_tokens.unwrap_or(0);
            let est_tokens = est_step_tokens(s);
            let compacted = compacted_positions.contains(&idx);

            let summary = if let Some(tcs) = s.tool_calls.as_ref()
                && !tcs.is_empty()
            {
                tcs.iter()
                    .map(|tc| describe_tool_call_short(tc).0)
                    .collect::<Vec<_>>()
                    .join(", ")
            } else if let Some(content) = s.content.as_deref() {
                truncate_single_line(content, 80)
            } else {
                String::new()
            };

            StepSummary {
                step_index: s.step_index.unwrap_or(idx as u64),
                step_type,
                source,
                status,
                created_at: s.created_at.clone(),
                prompt_tokens,
                uncached_tokens,
                cached_tokens,
                output_tokens,
                est_tokens,
                compacted,
                summary,
            }
        })
        .collect()
}

fn describe_tool_call_short(tc: &ToolCallJson) -> (String, Option<String>) {
    let Some(name) = tc.name.as_deref().filter(|n| !n.is_empty()) else {
        return ("tool".to_string(), None);
    };
    let args = tc.args.as_ref().and_then(|v| v.as_object());
    let get_arg = |k: &str| -> String {
        args.and_then(|m| m.get(k))
            .and_then(json_unquote)
            .unwrap_or_default()
    };

    for key in ["Path", "AbsolutePath", "TargetFile"] {
        let p = get_arg(key);
        if !p.is_empty() {
            let base = PathBuf::from(&p)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.clone());
            return (format!("{name} ({base})"), Some(p));
        }
    }

    for key in ["toolSummary", "toolAction"] {
        let s = get_arg(key);
        if !s.is_empty() {
            return (format!("{name}: {s}"), None);
        }
    }

    if name == "run_command" {
        let cmd = get_arg("CommandLine");
        if !cmd.is_empty() {
            let short = truncate_single_line(&cmd, 48);
            return (format!("run_command: {short}"), None);
        }
    }

    if name == "invoke_subagent" {
        let tn = get_arg("TypeName");
        if !tn.is_empty() {
            let role = get_arg("Role");
            let label = if role.is_empty() {
                format!("subagent: {tn}")
            } else {
                format!("subagent: {tn} ({role})")
            };
            return (label, None);
        }
    }

    if name == "call_mcp_tool" {
        let srv = get_arg("ServerName");
        let tool = get_arg("ToolName");
        if !srv.is_empty() && !tool.is_empty() {
            return (format!("mcp: {srv}/{tool}"), None);
        }
    }

    (name.to_string(), None)
}

fn json_unquote(v: &serde_json::Value) -> Option<String> {
    let raw = match v {
        serde_json::Value::String(s) => s.trim().to_string(),
        serde_json::Value::Null => return None,
        other => other.to_string(),
    };
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        serde_json::from_str::<String>(&raw)
            .ok()
            .or_else(|| Some(raw[1..raw.len() - 1].to_string()))
    } else {
        Some(raw)
    }
}

fn truncate_single_line(text: &str, max_chars: usize) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        collapsed.chars().take(max_chars).collect()
    }
}

fn round_1dp(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn find_first_uuid(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.len() < 36 {
        return None;
    }
    for i in 0..=bytes.len() - 36 {
        let slice = &bytes[i..i + 36];
        if slice[8] == b'-'
            && slice[13] == b'-'
            && slice[18] == b'-'
            && slice[23] == b'-'
            && slice
                .iter()
                .enumerate()
                .all(|(idx, &b)| matches!(idx, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
        {
            return Some(String::from_utf8_lossy(slice).to_string());
        }
    }
    None
}

#[cfg(test)]
#[cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn ctx_05_scale_customization_always_to_budget_is_deterministic_and_exact() {
        let mut within = CustomizationBreakdown {
            mcp_tools: 100,
            mcp_instructions: 200,
            rules_files: 300,
            skills_index: 50,
            custom_agents: 50,
            mcp_deferred: 111,
            skills_deferred: 222,
            rules_deferred: 333,
        };
        assert_eq!(scale_customization_always_to_budget(&mut within, 1000), 700);
        assert_eq!(within.mcp_tools, 100);
        assert_eq!(within.mcp_deferred, 111);

        let mut oversized = CustomizationBreakdown {
            mcp_tools: 1000,
            mcp_instructions: 2000,
            rules_files: 3000,
            skills_index: 0,
            custom_agents: 1500,
            mcp_deferred: 444,
            skills_deferred: 555,
            rules_deferred: 666,
        };
        let budget = 1001;
        let scaled_sum = scale_customization_always_to_budget(&mut oversized, budget);
        assert_eq!(scaled_sum, budget);
        assert_eq!(custom_always_sum(&oversized), budget);
        assert_eq!(oversized.skills_index, 0);
        assert_eq!(oversized.mcp_deferred, 444);
        assert_eq!(oversized.skills_deferred, 555);
        assert_eq!(oversized.rules_deferred, 666);

        let mut tiny_budget = CustomizationBreakdown {
            mcp_tools: 100,
            mcp_instructions: 100,
            rules_files: 100,
            skills_index: 100,
            custom_agents: 100,
            mcp_deferred: 77,
            skills_deferred: 88,
            rules_deferred: 99,
        };
        assert_eq!(scale_customization_always_to_budget(&mut tiny_budget, 3), 3);
        assert_eq!(custom_always_sum(&tiny_budget), 3);
        assert_eq!(tiny_budget.mcp_deferred, 77);
        assert_eq!(tiny_budget.skills_deferred, 88);
        assert_eq!(tiny_budget.rules_deferred, 99);

        assert_eq!(scale_customization_always_to_budget(&mut tiny_budget, 0), 0);
        assert_eq!(custom_always_sum(&tiny_budget), 0);
        assert_eq!(tiny_budget.mcp_deferred, 77);
    }

    #[test]
    fn ctx_06_oversized_customizations_preserve_agent_replies_and_user_messages() {
        let tmp = TempDir::new().unwrap();
        let gemini = tmp.path().join(".gemini");
        let app = gemini.join("antigravity");
        let conv_id = "abababab-abab-abab-abab-abababababab";
        let logs = app
            .join("brain")
            .join(conv_id)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&logs).unwrap();

        let mcp_dir = app.join("mcp").join("demo-mcp");
        std::fs::create_dir_all(&mcp_dir).unwrap();
        std::fs::write(mcp_dir.join("instructions.md"), "instruction ".repeat(1000)).unwrap();

        let rules_dir = gemini
            .join("config")
            .join("plugins")
            .join("demo-plugin")
            .join("rules");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(rules_dir.join("always.md"), "rule ".repeat(1000)).unwrap();

        let compact_lines = [
            r#"{"step_index":0,"type":"USER_INPUT","content":"hello"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","input_tokens":500,"cache_read_tokens":800,"output_tokens":200,"content":"ok"}"#,
        ]
        .join("\n")
            + "\n";
        std::fs::write(logs.join("transcript.jsonl"), compact_lines).unwrap();

        // 1. Disk-scanned oversized customizations must not erase agent_replies or user_messages.
        let disk_res = analyze_conversation(&app, conv_id, None, None).unwrap();
        assert_eq!(disk_res.used_tokens, 1500);
        assert_eq!(disk_res.buckets.active_total(), 1500);
        assert_eq!(disk_res.buckets.agent_replies, 200);
        assert!(disk_res.buckets.user_messages > 0);
        assert_eq!(disk_res.buckets.system_tools, 0);
        assert_eq!(disk_res.buckets.system_prompt, 0);
        let disk_bd = disk_res
            .buckets
            .customization_breakdown
            .as_ref()
            .expect("customization_breakdown should be populated");
        assert!(disk_bd.mcp_instructions > 0);
        assert!(disk_bd.rules_files > 0);
        assert_eq!(
            custom_always_sum(disk_bd)
                + disk_res.buckets.user_messages
                + disk_res.buckets.agent_replies,
            1500
        );

        // 2. Explicit breakdown with deferred fields leaves deferred fields untouched.
        let explicit = CustomizationBreakdown {
            mcp_tools: 3000,
            mcp_instructions: 2000,
            rules_files: 1000,
            skills_index: 500,
            custom_agents: 500,
            mcp_deferred: 123,
            skills_deferred: 456,
            rules_deferred: 789,
        };
        let (explicit_res, _) = analyze_conversation_with_meta_and_customizations(
            &app,
            conv_id,
            None,
            None,
            Some(explicit),
        )
        .unwrap();
        assert_eq!(explicit_res.buckets.agent_replies, 200);
        assert!(explicit_res.buckets.user_messages > 0);
        assert_eq!(explicit_res.buckets.active_total(), 1500);
        let explicit_bd = explicit_res
            .buckets
            .customization_breakdown
            .as_ref()
            .unwrap();
        assert_eq!(explicit_bd.mcp_deferred, 123);
        assert_eq!(explicit_bd.skills_deferred, 456);
        assert_eq!(explicit_bd.rules_deferred, 789);
    }

    #[test]
    fn ctx_08_est_text_tokens_matches_reference_across_ascii_and_multibyte_boundaries() {
        fn reference_est_text_tokens(text: &str) -> u64 {
            if text.is_empty() {
                return 0;
            }
            let char_len = text.chars().count();
            if char_len == 0 {
                return 0;
            }
            let mut sample_len: usize = 0;
            let mut punct: usize = 0;
            for ch in text.chars().take(2000) {
                sample_len += 1;
                if matches!(ch, '{' | '}' | '[' | ']' | ':' | '"' | '<' | '>' | '\\') {
                    punct += 1;
                }
            }
            let density = if sample_len > 0 {
                punct as f64 / sample_len as f64
            } else {
                0.0
            };
            let chars_per_token = if density > 0.08 { 3.45 } else { 3.85 };
            ((char_len as f64) / chars_per_token).ceil().max(1.0) as u64
        }

        let mut cases: Vec<String> = vec![
            String::new(),
            "a".to_string(),
            "{".to_string(),
            "あ".to_string(),
            "🦀".to_string(),
        ];

        for len in [1999usize, 2000, 2001, 2500] {
            // Pure ASCII prose (low punctuation density)
            cases.push("a".repeat(len));
            // Pure ASCII JSON-like (high punctuation density > 0.08)
            cases.push(
                "{\"k\":\"v\"},"
                    .repeat((len / 10) + 1)
                    .chars()
                    .take(len)
                    .collect(),
            );
            // Non-ASCII prose (multi-byte Japanese > 2000 chars)
            cases.push("あ".repeat(len));
            // Non-ASCII with punctuation only after the 2000-char sample window
            let mut late_punct = "あ".repeat(len.min(2000));
            if len > 2000 {
                late_punct.push_str(&"{}".repeat(len - 2000));
            }
            cases.push(late_punct);
            // Non-ASCII mixed with high punctuation inside the first 2000 chars
            let mut mixed = "{\"キー\":\"値\"}".repeat((len / 9) + 1);
            mixed = mixed.chars().take(len).collect();
            cases.push(mixed);
        }

        for case in &cases {
            assert_eq!(
                est_text_tokens(case),
                reference_est_text_tokens(case),
                "mismatch for char_len={}, is_ascii={}",
                case.chars().count(),
                case.is_ascii()
            );
        }
    }

    #[test]
    fn ctx_09_load_combined_steps_handles_invalid_utf8_and_compact_diff_with_corrupted_lines() {
        use std::time::{Duration, SystemTime};

        let tmp = TempDir::new().unwrap();
        let logs = tmp.path().join("logs");
        std::fs::create_dir_all(&logs).unwrap();

        let full_path = logs.join("transcript_full.jsonl");
        let compact_path = logs.join("transcript.jsonl");

        // Full has 2 valid steps + 1 malformed line + invalid UTF-8 bytes inside content
        let mut full_bytes = Vec::new();
        full_bytes.extend_from_slice(br#"{"step_index":0,"type":"USER_INPUT","content":"hello "#);
        full_bytes.extend_from_slice(&[0xFF, 0xFE]);
        full_bytes.extend_from_slice(b" world\"}\n");
        full_bytes.extend_from_slice(b"{not valid json\n");
        full_bytes.extend_from_slice(
            b"{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"content\":\"reply1\"}\n",
        );
        std::fs::write(&full_path, &full_bytes).unwrap();

        // Compact is newer, contains malformed lines / wrong JSON types in the skipped prefix,
        // plus 2 newly appended steps (one with CRLF and invalid UTF-8) and a torn trailing line.
        let mut compact_bytes = Vec::new();
        compact_bytes.extend_from_slice(b"\n   \r\n");
        compact_bytes.extend_from_slice(b"{corrupt prefix line\n");
        compact_bytes.extend_from_slice(b"[1, 2, 3]\n");
        compact_bytes.extend_from_slice(b"{\"step_index\":\"wrong_type\"}\n");
        compact_bytes.extend_from_slice(
            b"{\"step_index\":0,\"type\":\"USER_INPUT\",\"content\":\"compact0\"}\r\n",
        );
        compact_bytes.extend_from_slice(
            b"{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"content\":\"compact1\"}\n",
        );
        compact_bytes.extend_from_slice(
            b"{\"step_index\":2,\"type\":\"USER_INPUT\",\"content\":\"new_step_2\"}\r\n",
        );
        compact_bytes.extend_from_slice(
            br#"{"step_index":3,"type":"PLANNER_RESPONSE","content":"new_step_3_"#,
        );
        compact_bytes.extend_from_slice(&[0x80, 0xFF]);
        compact_bytes.extend_from_slice(b"\"}\n");
        compact_bytes.extend_from_slice(b"{\"step_index\":4,\"content\":\"torn");
        std::fs::write(&compact_path, &compact_bytes).unwrap();

        let older = SystemTime::UNIX_EPOCH + Duration::from_secs(1_760_000_000);
        let newer = older + Duration::from_secs(30);
        std::fs::File::options()
            .write(true)
            .open(&full_path)
            .unwrap()
            .set_modified(older)
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&compact_path)
            .unwrap()
            .set_modified(newer)
            .unwrap();

        let tfp = TranscriptFingerprint::from_logs_dir(&logs);
        let steps = load_combined_steps(&full_path, &compact_path, &tfp);

        assert_eq!(steps.len(), 4);
        assert_eq!(steps[0].step_index, Some(0));
        assert!(steps[0].content.as_deref().unwrap().contains('\u{FFFD}'));
        assert_eq!(steps[1].step_index, Some(1));
        assert_eq!(steps[1].content.as_deref(), Some("reply1"));
        assert_eq!(steps[2].step_index, Some(2));
        assert_eq!(steps[2].content.as_deref(), Some("new_step_2"));
        assert_eq!(steps[3].step_index, Some(3));
        assert!(steps[3].content.as_deref().unwrap().contains('\u{FFFD}'));
    }
}
