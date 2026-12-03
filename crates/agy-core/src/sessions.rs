use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::CoreError;
use crate::fingerprint::{DbFingerprint, TranscriptFingerprint};
use crate::paths::{
    AppDataRoot, GeminiPaths, Surface, normalize_file_uri, normalize_path_key, path_basename,
};
use crate::sqlite::{RETRY_BACKOFFS_MS, with_readonly_retry_schedule_with_hook};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInfo {
    pub key: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub conversation_id: String,
    pub surface: Surface,
    pub app_data_dir: PathBuf,
    pub title: String,
    pub preview: String,
    pub display_title: String,
    pub agent_name: String,
    pub parent_conversation_id: String,
    pub root_session_id: String,
    pub root_title: String,
    pub is_subagent: bool,
    pub nesting_depth: u32,
    pub project_id: String,
    pub project_key: String,
    pub project_label: String,
    pub workspace_keys: Vec<String>,
    pub last_modified_ms: i64,
    pub effective_mtime_ms: i64,
    pub has_transcript: bool,
    pub has_db: bool,
    pub model_label: String,
}

#[derive(Debug, Clone)]
pub struct SessionTreeNode {
    pub summary: SessionSummary,
    pub children: Vec<SessionSummary>,
}

#[derive(Debug, Clone, Default)]
pub struct SessionIndex {
    pub projects: Vec<ProjectInfo>,
    pub roots: Vec<SessionTreeNode>,
    pub by_id: HashMap<String, SessionSummary>,
    pub db_busy: bool,
}

impl SessionIndex {
    pub fn latest_root_id(&self) -> Option<&str> {
        self.roots
            .iter()
            .find(|n| n.summary.has_transcript || n.summary.has_db)
            .or_else(|| self.roots.first())
            .map(|n| n.summary.conversation_id.as_str())
    }
}

#[derive(Debug, Clone)]
struct RawSummaryRow {
    conversation_id: String,
    surface: Surface,
    app_data_dir: PathBuf,
    title: String,
    preview: String,
    workspace_keys: Vec<String>,
    workspace_paths: Vec<PathBuf>,
    project_id: String,
    agent_name: String,
    parent_conversation_id: String,
    nesting_depth: u32,
    last_modified_ms: i64,
}

#[derive(Debug, Clone)]
struct ProjectEntry {
    id: String,
    name: String,
    folder_keys: Vec<String>,
}

pub fn is_valid_conv_id(id: &str) -> bool {
    id.len() >= 8 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

pub fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// UTF-8 char-boundary safe truncation to `max_chars` characters.
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    let normalized: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let char_count = normalized.chars().count();
    if char_count <= max_chars {
        normalized
    } else {
        let mut out: String = normalized.chars().take(max_chars).collect();
        out.push_str("...");
        out
    }
}

pub fn parse_datetime_ms(raw: &str) -> i64 {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let normalized = if trimmed.len() >= 19 && trimmed.as_bytes().get(10) == Some(&b' ') {
        let mut s = trimmed.to_string();
        s.replace_range(10..11, "T");
        s
    } else {
        trimmed.to_string()
    };

    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&normalized) {
        return dt.timestamp_millis();
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f") {
        return naive.and_utc().timestamp_millis();
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        return naive.and_utc().timestamp_millis();
    }
    0
}

pub fn parse_workspace_uris(raw_uris: &str) -> (Vec<String>, Vec<PathBuf>) {
    let trimmed = raw_uris.trim();
    if trimmed.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let Ok(uris) = serde_json::from_str::<Vec<String>>(trimmed) else {
        return (Vec::new(), Vec::new());
    };
    let mut keys = Vec::new();
    let mut paths = Vec::new();
    for uri in uris {
        let key = normalize_path_key(&uri);
        if !key.is_empty() && !keys.contains(&key) {
            keys.push(key);
            if let Some(pb) = normalize_file_uri(&uri) {
                paths.push(pb);
            }
        }
    }
    (keys, paths)
}

pub fn load_session_index(paths: &GeminiPaths) -> SessionIndex {
    let projects_json = paths.load_projects_json();
    let roots = paths.app_data_roots();

    let mut raw_map: HashMap<String, RawSummaryRow> = HashMap::new();
    let mut db_busy = false;

    for root in &roots {
        let (rows, busy) = read_summaries_for_root(root);
        if busy {
            db_busy = true;
        }
        for row in rows {
            let replace = match raw_map.get(&row.conversation_id) {
                None => true,
                Some(existing) => row.last_modified_ms >= existing.last_modified_ms,
            };
            if replace {
                raw_map.insert(row.conversation_id.clone(), row);
            }
        }
    }

    // Supplement unregistered conversations discovered under `<app_data>/brain/<id>`.
    for root in &roots {
        let brain_dir = root.dir.join("brain");
        let Ok(entries) = std::fs::read_dir(&brain_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if !is_valid_conv_id(&id) || raw_map.contains_key(&id) {
                continue;
            }
            let logs_dir = entry.path().join(".system_generated").join("logs");
            let tfp = TranscriptFingerprint::from_logs_dir(&logs_dir);
            let conv_db = root.dir.join("conversations").join(format!("{id}.db"));
            let dfp = DbFingerprint::from_db_path(&conv_db);
            if !tfp.exists() && !dfp.exists() {
                continue;
            }
            let mtime_ms = tfp.latest_mtime_ms().max(dfp.latest_mtime_ms());
            raw_map.insert(
                id.clone(),
                RawSummaryRow {
                    conversation_id: id,
                    surface: root.surface,
                    app_data_dir: root.dir.clone(),
                    title: String::new(),
                    preview: String::new(),
                    workspace_keys: Vec::new(),
                    workspace_paths: Vec::new(),
                    project_id: String::new(),
                    agent_name: String::new(),
                    parent_conversation_id: String::new(),
                    nesting_depth: 0,
                    last_modified_ms: mtime_ms,
                },
            );
        }
    }

    // Build fallback project catalog from summaries + projects.json
    let mut project_by_id: HashMap<String, ProjectEntry> = HashMap::new();

    for row in raw_map.values() {
        let pid = row.project_id.trim();
        if !is_real_project_id(pid) {
            continue;
        }
        let entry = if let Some(existing) = project_by_id.get_mut(pid) {
            existing
        } else {
            project_by_id
                .entry(pid.to_string())
                .or_insert_with(|| ProjectEntry {
                    id: pid.to_string(),
                    name: String::new(),
                    folder_keys: Vec::new(),
                })
        };
        for (idx, key) in row.workspace_keys.iter().enumerate() {
            if !entry.folder_keys.contains(key) {
                entry.folder_keys.push(key.clone());
            }
            if entry.name.is_empty()
                && let Some(name) = projects_json.get(key)
            {
                entry.name.clone_from(name);
            }
            if entry.name.is_empty()
                && let Some(pb) = row.workspace_paths.get(idx)
            {
                entry.name = path_basename(pb);
            }
        }
    }
    let mut project_by_path: HashMap<&str, &ProjectEntry> = HashMap::new();
    for entry in project_by_id.values() {
        if entry.name.is_empty() {
            continue;
        }
        for key in &entry.folder_keys {
            project_by_path.entry(key.as_str()).or_insert(entry);
        }
    }

    // Resolve parent chains (max 6 hops) and construct SessionSummary items.
    let mut summaries: HashMap<String, SessionSummary> = HashMap::with_capacity(raw_map.len());

    for (id, meta) in &raw_map {
        let mut root_id = id.as_str();
        let mut cur = meta;
        let mut inherited_project_id = meta.project_id.as_str();
        let mut inherited_keys: &[String] = &meta.workspace_keys;
        let mut inherited_paths: &[PathBuf] = &meta.workspace_paths;
        let mut visited: [&str; 7] = [""; 7];
        visited[0] = id.as_str();
        let mut visited_len = 1;

        let mut hops = 0;
        while !cur.parent_conversation_id.is_empty() && hops < 6 {
            let parent_id = cur.parent_conversation_id.as_str();
            if visited[..visited_len].contains(&parent_id) {
                break;
            }
            visited[visited_len] = parent_id;
            visited_len += 1;
            root_id = parent_id;
            if let Some(parent) = raw_map.get(parent_id) {
                cur = parent;
                if is_real_project_id(&parent.project_id)
                    && !is_real_project_id(inherited_project_id)
                {
                    inherited_project_id = parent.project_id.as_str();
                }
                if inherited_keys.is_empty() && !parent.workspace_keys.is_empty() {
                    inherited_keys = &parent.workspace_keys;
                    inherited_paths = &parent.workspace_paths;
                }
            } else {
                break;
            }
            hops += 1;
        }

        let is_subagent = !meta.parent_conversation_id.is_empty();
        let display_title = resolve_display_title(meta, is_subagent);
        let root_title = if root_id == id.as_str() {
            display_title.clone()
        } else if let Some(root_raw) = raw_map.get(root_id) {
            resolve_display_title(root_raw, false)
        } else {
            short_id(root_id)
        };

        let (project_key, project_label) = resolve_session_project(
            &meta.project_id,
            inherited_project_id,
            inherited_keys,
            inherited_paths,
            &projects_json,
            &project_by_id,
            &project_by_path,
        );

        let (effective_mtime_ms, has_transcript, has_db) = compute_effective_mtime_ms(
            &meta.app_data_dir,
            &meta.conversation_id,
            meta.last_modified_ms,
        );

        summaries.insert(
            id.clone(),
            SessionSummary {
                conversation_id: meta.conversation_id.clone(),
                surface: meta.surface,
                app_data_dir: meta.app_data_dir.clone(),
                title: meta.title.clone(),
                preview: meta.preview.clone(),
                display_title,
                agent_name: meta.agent_name.clone(),
                parent_conversation_id: meta.parent_conversation_id.clone(),
                root_session_id: root_id.to_string(),
                root_title,
                is_subagent,
                nesting_depth: meta.nesting_depth,
                project_id: inherited_project_id.to_string(),
                project_key,
                project_label,
                workspace_keys: inherited_keys.to_vec(),
                last_modified_ms: meta.last_modified_ms,
                effective_mtime_ms,
                has_transcript,
                has_db,
                model_label: String::new(),
            },
        );
    }

    // Group children under roots.
    let mut children_by_root: HashMap<String, Vec<SessionSummary>> = HashMap::new();
    let mut root_nodes: Vec<SessionTreeNode> = Vec::new();
    let mut seen_projects: HashMap<String, String> = HashMap::new();

    for summary in summaries.values() {
        if summary.project_key != "none"
            && !summary.project_label.is_empty()
            && !seen_projects.contains_key(&summary.project_key)
        {
            seen_projects.insert(summary.project_key.clone(), summary.project_label.clone());
        }
        if summary.is_subagent && summaries.contains_key(&summary.root_session_id) {
            children_by_root
                .entry(summary.root_session_id.clone())
                .or_default()
                .push(summary.clone());
        }
    }

    for summary in summaries.values() {
        if !summary.is_subagent || !summaries.contains_key(&summary.root_session_id) {
            let mut children = children_by_root
                .remove(&summary.conversation_id)
                .unwrap_or_default();
            children.sort_by(|a, b| {
                b.effective_mtime_ms
                    .cmp(&a.effective_mtime_ms)
                    .then_with(|| a.conversation_id.cmp(&b.conversation_id))
            });
            root_nodes.push(SessionTreeNode {
                summary: summary.clone(),
                children,
            });
        }
    }

    // Root effective mtime should also reflect newest child activity? Keep root's own effective_mtime_ms
    // so auto-follow follows root conversations by their own effective_mtime_ms (matching spec).
    root_nodes.sort_by(|a, b| {
        b.summary
            .effective_mtime_ms
            .cmp(&a.summary.effective_mtime_ms)
            .then_with(|| a.summary.conversation_id.cmp(&b.summary.conversation_id))
    });

    let mut projects: Vec<ProjectInfo> = seen_projects
        .into_iter()
        .map(|(key, label)| ProjectInfo { key, label })
        .collect();
    projects.sort_by_key(|a| a.label.to_lowercase());

    SessionIndex {
        projects,
        roots: root_nodes,
        by_id: summaries,
        db_busy,
    }
}

fn read_summaries_for_root(root: &AppDataRoot) -> (Vec<RawSummaryRow>, bool) {
    read_summaries_for_root_with_hook(root, |_| {})
}

fn read_summaries_for_root_with_hook<H>(
    root: &AppDataRoot,
    on_retry: H,
) -> (Vec<RawSummaryRow>, bool)
where
    H: FnMut(usize),
{
    let db_path = root.dir.join("conversation_summaries.db");
    if !db_path.is_file() {
        return (Vec::new(), false);
    }

    let res = with_readonly_retry_schedule_with_hook(
        &db_path,
        &RETRY_BACKOFFS_MS,
        on_retry,
        |conn| {
            let has_table: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='conversation_summaries')",
            [],
            |r| r.get(0),
        )?;
            if !has_table {
                return Ok(Vec::new());
            }

            let mut col_stmt = conn.prepare("PRAGMA table_info(conversation_summaries)")?;
            let cols: HashSet<String> = col_stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<std::result::Result<HashSet<String>, rusqlite::Error>>(
            )?;

            let preview_expr = if cols.contains("preview") {
                "COALESCE(preview, '')"
            } else {
                "''"
            };
            let query = format!(
                "SELECT conversation_id,
                    COALESCE(title, ''),
                    {preview_expr},
                    COALESCE(workspace_uris, ''),
                    COALESCE(project_id, ''),
                    COALESCE(agent_name, ''),
                    COALESCE(parent_conversation_id, ''),
                    COALESCE(nesting_depth, 0),
                    COALESCE(last_modified_time, '')
             FROM conversation_summaries"
            );
            let mut stmt = conn.prepare(&query)?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                let conv_id: String = row.get::<_, String>(0).unwrap_or_default();
                let conv_id = conv_id.trim().to_string();
                if conv_id.is_empty() {
                    continue;
                }
                let title: String = row
                    .get::<_, String>(1)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let preview: String = row
                    .get::<_, String>(2)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let raw_uris: String = row.get::<_, String>(3).unwrap_or_default();
                let (workspace_keys, workspace_paths) = parse_workspace_uris(&raw_uris);
                let project_id: String = row
                    .get::<_, String>(4)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let agent_name: String = row
                    .get::<_, String>(5)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let parent_conversation_id: String = row
                    .get::<_, String>(6)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let nesting_depth: u32 = row.get::<_, i64>(7).unwrap_or(0).max(0) as u32;
                let last_modified_ms = match row.get_ref(8) {
                    Ok(rusqlite::types::ValueRef::Text(bytes)) => {
                        parse_datetime_ms(&String::from_utf8_lossy(bytes))
                    }
                    Ok(rusqlite::types::ValueRef::Integer(n)) => {
                        if n > 0 && n < 10_000_000_000 {
                            n * 1000
                        } else {
                            n.max(0)
                        }
                    }
                    _ => 0,
                };

                out.push(RawSummaryRow {
                    conversation_id: conv_id,
                    surface: root.surface,
                    app_data_dir: root.dir.clone(),
                    title,
                    preview,
                    workspace_keys,
                    workspace_paths,
                    project_id,
                    agent_name,
                    parent_conversation_id,
                    nesting_depth,
                    last_modified_ms,
                });
            }
            Ok(out)
        },
    );

    match res {
        Ok(rows) => (rows, false),
        Err(CoreError::DbBusy { .. }) => (Vec::new(), true),
        Err(_) => (Vec::new(), false),
    }
}

fn resolve_display_title(row: &RawSummaryRow, is_subagent: bool) -> String {
    if is_subagent && !row.agent_name.trim().is_empty() {
        return row.agent_name.trim().to_string();
    }
    if !row.title.trim().is_empty() {
        return row.title.trim().to_string();
    }
    if !row.preview.trim().is_empty() {
        return truncate_chars(&row.preview, 60);
    }
    short_id(&row.conversation_id)
}

fn is_real_project_id(pid: &str) -> bool {
    let trimmed = pid.trim();
    !trimmed.is_empty() && trimmed != "outside-of-project" && trimmed != "default-cli-project"
}

fn resolve_session_project(
    own_project_id: &str,
    inherited_project_id: &str,
    workspace_keys: &[String],
    workspace_paths: &[PathBuf],
    projects_json: &HashMap<String, String>,
    project_by_id: &HashMap<String, ProjectEntry>,
    project_by_path: &HashMap<&str, &ProjectEntry>,
) -> (String, String) {
    // 1. Direct project_id lookup
    for pid in [own_project_id, inherited_project_id] {
        if is_real_project_id(pid)
            && let Some(entry) = project_by_id.get(pid)
            && !entry.name.is_empty()
        {
            return (entry.id.clone(), entry.name.clone());
        }
    }

    // 2. Workspace URI match against projects.json or project_by_path
    for (idx, ws_key) in workspace_keys.iter().enumerate() {
        if let Some(name) = projects_json.get(ws_key) {
            return (format!("path:{ws_key}"), name.clone());
        }
        if let Some(entry) = project_by_path.get(ws_key.as_str()) {
            return (entry.id.clone(), entry.name.clone());
        }
        for (proj_key, name) in projects_json {
            if ws_key
                .strip_prefix(proj_key.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
            {
                return (format!("path:{proj_key}"), name.clone());
            }
        }
        for (proj_key, entry) in project_by_path {
            if ws_key.starts_with(&format!("{proj_key}/")) {
                return (entry.id.clone(), entry.name.clone());
            }
        }
        if let Some(pb) = workspace_paths.get(idx) {
            let base = path_basename(pb);
            if !base.is_empty() {
                return (format!("path:{ws_key}"), base);
            }
        }
    }

    ("none".to_string(), String::new())
}

pub fn compute_effective_mtime_ms(
    app_data_dir: &Path,
    conv_id: &str,
    db_modified_ms: i64,
) -> (i64, bool, bool) {
    let logs_dir = app_data_dir
        .join("brain")
        .join(conv_id)
        .join(".system_generated")
        .join("logs");
    let tfp = TranscriptFingerprint::from_logs_dir(&logs_dir);
    let conv_db = app_data_dir
        .join("conversations")
        .join(format!("{conv_id}.db"));
    let dfp = DbFingerprint::from_db_path(&conv_db);
    let effective = db_modified_ms
        .max(tfp.latest_mtime_ms())
        .max(dfp.latest_mtime_ms());
    (effective, tfp.exists(), dfp.exists())
}

#[cfg(test)]
#[cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
mod tests {
    use std::time::Duration;

    use rusqlite::{Connection, OpenFlags};
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn sess_03_deterministic_retry_recovers_after_first_busy_callback() {
        let tmp = TempDir::new().unwrap();
        let app = tmp.path().join(".gemini").join("antigravity");
        std::fs::create_dir_all(&app).unwrap();

        let conv_id = "cccccccc-cccc-cccc-cccc-cccccccccccc";
        let sum_db = app.join("conversation_summaries.db");
        let lock_conn = Connection::open_with_flags(
            &sum_db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )
        .unwrap();
        lock_conn
            .execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    preview TEXT NOT NULL DEFAULT '',
                    workspace_uris TEXT NOT NULL DEFAULT '',
                    project_id TEXT NOT NULL DEFAULT '',
                    agent_name TEXT NOT NULL DEFAULT '',
                    parent_conversation_id TEXT NOT NULL DEFAULT '',
                    nesting_depth INTEGER NOT NULL DEFAULT 0,
                    last_modified_time TEXT NOT NULL DEFAULT ''
                );",
            )
            .unwrap();
        lock_conn
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, '', '', '', '', '', 0, '2026-11-24 10:00:00+00:00')",
                rusqlite::params![conv_id, "Deterministic Recovery"],
            )
            .unwrap();

        lock_conn.execute_batch("BEGIN EXCLUSIVE;").unwrap();

        let (busy_tx, busy_rx) = std::sync::mpsc::channel();
        let root = AppDataRoot {
            surface: Surface::App,
            dir: app,
        };
        let mut signaled = false;
        let reader = std::thread::spawn(move || {
            read_summaries_for_root_with_hook(&root, |attempt| {
                if !signaled {
                    signaled = true;
                    let _ = busy_tx.send(attempt);
                }
            })
        });

        let attempt = busy_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader should trigger SQLITE_BUSY retry callback");
        assert_eq!(attempt, 0);

        lock_conn.execute_batch("COMMIT;").unwrap();
        drop(lock_conn);

        let (rows, db_busy) = reader.join().unwrap();
        assert!(!db_busy, "reader should recover after lock release");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].conversation_id, conv_id);
        assert_eq!(rows[0].title, "Deterministic Recovery");
    }

    #[test]
    fn sess_04_brain_supplement_skips_registered_and_keeps_unregistered() {
        let tmp = TempDir::new().unwrap();
        let gemini = tmp.path().join(".gemini");
        let app = gemini.join("antigravity");
        std::fs::create_dir_all(&app).unwrap();

        let registered_id = "11111111-1111-1111-1111-111111111111";
        let unregistered_id = "22222222-2222-2222-2222-222222222222";
        let empty_brain_id = "33333333-3333-3333-3333-333333333333";

        let sum_db = app.join("conversation_summaries.db");
        let conn = Connection::open_with_flags(
            &sum_db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '',
                workspace_uris TEXT NOT NULL DEFAULT '',
                project_id TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                nesting_depth INTEGER NOT NULL DEFAULT 0,
                last_modified_time TEXT NOT NULL DEFAULT ''
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, '', '', '', '', '', 0, '2026-11-24 10:00:00+00:00')",
            rusqlite::params![registered_id, "Registered Title"],
        )
        .unwrap();
        drop(conn);

        // Registered session also exists under brain/
        let reg_logs = app
            .join("brain")
            .join(registered_id)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&reg_logs).unwrap();
        std::fs::write(
            reg_logs.join("transcript.jsonl"),
            "{\"step_index\":0,\"type\":\"USER_INPUT\",\"content\":\"hi\"}\n",
        )
        .unwrap();

        // Unregistered session exists only under brain/
        let unreg_logs = app
            .join("brain")
            .join(unregistered_id)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&unreg_logs).unwrap();
        std::fs::write(
            unreg_logs.join("transcript.jsonl"),
            "{\"step_index\":0,\"type\":\"USER_INPUT\",\"content\":\"unregistered\"}\n",
        )
        .unwrap();

        // Empty brain directory without logs or conversation DB must be ignored
        std::fs::create_dir_all(app.join("brain").join(empty_brain_id)).unwrap();

        let paths = GeminiPaths::from_gemini_dir(&gemini);
        let index = load_session_index(&paths);

        assert_eq!(index.by_id.len(), 2);
        let reg = index.by_id.get(registered_id).expect("registered present");
        assert_eq!(reg.title, "Registered Title");
        assert!(reg.has_transcript);

        let unreg = index
            .by_id
            .get(unregistered_id)
            .expect("unregistered supplemented");
        assert!(unreg.title.is_empty());
        assert!(unreg.has_transcript);
        assert!(unreg.effective_mtime_ms > 0);

        assert!(!index.by_id.contains_key(empty_brain_id));
    }
}
