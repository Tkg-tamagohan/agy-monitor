#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs::{self, File};
use std::hint::black_box;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Local, TimeZone};
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use rusqlite::{Connection, OpenFlags};
use tempfile::TempDir;

use agy_core::analyzer::analyze_conversation;
use agy_core::customizations::{CustomizationKind, LoadTiming, scan_customizations};
use agy_core::monitor::MonitorSnapshot;
use agy_core::paths::GeminiPaths;
use agy_core::sessions::load_session_index;
use agy_core::usage::{DEFAULT_MAX_USAGE_SESSIONS, UsageCache, UsagePeriod, aggregate_usage_at};

fn conv_id_for(idx: usize) -> String {
    format!("{idx:08x}-0000-4000-8000-000000000000")
}

fn encode_varint(mut v: u64, buf: &mut Vec<u8>) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        buf.push(b);
        if v == 0 {
            break;
        }
    }
}

fn encode_bytes_field(field: u64, data: &[u8], buf: &mut Vec<u8>) {
    encode_varint((field << 3) | 2, buf);
    encode_varint(data.len() as u64, buf);
    buf.extend_from_slice(data);
}

fn make_step_metadata_with_model(model_slug: &str) -> Vec<u8> {
    let mut model_msg = Vec::new();
    encode_bytes_field(12, model_slug.as_bytes(), &mut model_msg);
    let mut step_meta = Vec::new();
    encode_bytes_field(24, &model_msg, &mut step_meta);
    step_meta
}

fn write_conversation_db_model(app_data: &Path, conv_id: &str, model_slug: &str) {
    let conv_dir = app_data.join("conversations");
    fs::create_dir_all(&conv_dir).expect("create conversations dir");
    let db_path = conv_dir.join(format!("{conv_id}.db"));
    let conn = Connection::open(&db_path).expect("open conv db");
    conn.execute(
        "CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB)",
        [],
    )
    .expect("create steps table");
    let meta = make_step_metadata_with_model(model_slug);
    conn.execute("INSERT INTO steps (idx, metadata) VALUES (0, ?1)", [meta])
        .expect("insert step metadata");
}

fn write_file_bytes(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, content).expect("write fixture file");
}

fn setup_session_index_fixture(count: usize, unregistered_brain_count: usize) -> TempDir {
    let tmp = TempDir::new().expect("create tempdir");
    let gemini = tmp.path().join(".gemini");
    let app = gemini.join("antigravity");
    let brain = app.join("brain");
    let convs = app.join("conversations");
    fs::create_dir_all(&brain).expect("create brain dir");
    fs::create_dir_all(&convs).expect("create conversations dir");

    write_file_bytes(
        &gemini.join("projects.json"),
        br#"{"projects":{"E:\\Work\\alpha":"AlphaProject","E:\\Work\\beta":"BetaProject","E:\\Work\\gamma":"GammaProject"}}"#,
    );

    let sum_db = app.join("conversation_summaries.db");
    let mut conn = Connection::open_with_flags(
        &sum_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .expect("open summaries db");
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
    .expect("create conversation_summaries table");

    let tx = conn.transaction().expect("begin transaction");
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .expect("prepare insert");

        let workspaces = [
            r#"["file:///E%3A/Work/alpha"]"#,
            r#"["file:///E%3A/Work/beta"]"#,
            r#"["file:///E%3A/Work/gamma"]"#,
        ];
        for i in 0..count {
            let id = conv_id_for(i);
            let is_child = i % 5 != 0;
            let parent_id = if is_child {
                conv_id_for((i / 5) * 5)
            } else {
                String::new()
            };
            let depth = i32::from(is_child);
            let agent = if is_child { "research-worker" } else { "" };
            let ws = if is_child { "" } else { workspaces[i % 3] };
            let title = format!("Session {i:03} 日本語タイトル確認");
            let preview = format!("Preview text for session {i} with some Japanese 内容");
            let day = 1 + (i % 28);
            let hour = i % 24;
            let mtime = format!("2026-11-{day:02} {hour:02}:15:30+00:00");
            stmt.execute(rusqlite::params![
                id, title, preview, ws, "proj-1", agent, parent_id, depth, mtime
            ])
            .expect("insert summary");
        }
    }
    tx.commit().expect("commit summaries");

    let registered_in_brain = count.saturating_sub(unregistered_brain_count);
    for i in 0..registered_in_brain {
        let id = conv_id_for(i);
        let logs = brain.join(&id).join(".system_generated").join("logs");
        fs::create_dir_all(&logs).expect("create logs dir");
        if i % 2 == 0 {
            fs::write(logs.join("transcript.jsonl"), b"{}\n").expect("write marker transcript");
        }
        if i % 3 == 0 {
            fs::write(convs.join(format!("{id}.db")), b"").expect("write dummy db marker");
        }
    }

    for j in 0..unregistered_brain_count {
        let id = conv_id_for(count + j);
        let logs = brain.join(&id).join(".system_generated").join("logs");
        fs::create_dir_all(&logs).expect("create unreg logs dir");
        fs::write(logs.join("transcript.jsonl"), b"{}\n").expect("write unreg transcript");
    }

    tmp
}

fn build_large_transcript_lines(step_count: usize) -> Vec<String> {
    let mut lines = Vec::with_capacity(step_count);
    for i in 0..step_count {
        let line = match i % 5 {
            0 => serde_json::json!({
                "step_index": i,
                "source": "USER",
                "type": "USER_INPUT",
                "status": "DONE",
                "created_at": "2026-11-24T10:00:00Z",
                "content": format!(
                    "ユーザー入力ステップ {i}: Rust のホットパス最適化とメモリ確保削減について調査してください。詳細ログと設定ファイルを確認します。"
                ),
            }),
            1 => serde_json::json!({
                "step_index": i,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-11-24T10:00:05Z",
                "input_tokens": 12000 + (i as u64 * 10),
                "cache_read_tokens": 9000 + (i as u64 * 8),
                "output_tokens": 350,
                "thinking": "Analyzing module boundaries, allocations, and I/O overhead in the workspace. 日本語の思考ログも混在させます。",
                "content": format!("ステップ {i} の応答: crates/agy-core/src/analyzer.rs と sessions.rs の実装を確認しました。"),
                "tool_calls": [
                    {
                        "name": "read_file",
                        "args": {
                            "Path": "crates/agy-core/src/analyzer.rs",
                            "StartLine": 1,
                            "EndLine": 120
                        }
                    }
                ]
            }),
            2 => serde_json::json!({
                "step_index": i,
                "source": "TOOL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-11-24T10:00:08Z",
                "tool_name": "read_file",
                "content": "pub fn est_text_tokens(text: &str) -> u64 { /* sample tool output payload with repeated lines for realistic 2-4MB size */ }\n".repeat(6)
            }),
            3 => serde_json::json!({
                "step_index": i,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-11-24T10:00:12Z",
                "input_tokens": 14000 + (i as u64 * 10),
                "cache_read_tokens": 11000 + (i as u64 * 8),
                "output_tokens": 420,
                "content": format!("ツール結果 {i} を踏まえて、次の変更案と検証手順を整理します。ベンチマーク計測が最優先です。"),
                "tool_calls": [
                    {
                        "name": "run_command",
                        "args": {
                            "CommandLine": "cargo test --workspace --locked"
                        }
                    }
                ]
            }),
            _ => {
                if i % 250 == 4 {
                    serde_json::json!({
                        "step_index": i,
                        "source": "SYSTEM",
                        "type": "CHECKPOINT",
                        "status": "DONE",
                        "created_at": "2026-11-24T10:05:00Z",
                        "content": "Compacted checkpoint summary after 250 steps"
                    })
                } else {
                    serde_json::json!({
                        "step_index": i,
                        "source": "TOOL",
                        "type": "GENERIC",
                        "status": "DONE",
                        "created_at": "2026-11-24T10:00:15Z",
                        "tool_name": "run_command",
                        "content": "cargo test --workspace --locked: test result: ok. 120 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out.\n".repeat(4)
                    })
                }
            }
        };
        lines.push(serde_json::to_string(&line).expect("serialize step"));
    }
    lines
}

fn setup_large_conversation_fixture() -> (TempDir, String) {
    let tmp = TempDir::new().expect("create tempdir");
    let app = tmp.path().join(".gemini").join("antigravity");
    let conv_id = conv_id_for(1);
    write_conversation_db_model(&app, &conv_id, "MODEL_PLACEHOLDER_M37");

    let logs_dir = app
        .join("brain")
        .join(&conv_id)
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&logs_dir).expect("create logs dir");

    // 4500 steps produces ~2.5-3.0 MB transcript_full.jsonl, plus 8 newer steps in transcript.jsonl
    let lines = build_large_transcript_lines(4508);
    let full_path = logs_dir.join("transcript_full.jsonl");
    {
        let mut full_file = File::create(&full_path).expect("create transcript_full.jsonl");
        for line in &lines[..4500] {
            writeln!(full_file, "{line}").expect("write full line");
        }
    }

    let compact_path = logs_dir.join("transcript.jsonl");
    {
        let mut compact_file = File::create(&compact_path).expect("create transcript.jsonl");
        for line in &lines {
            writeln!(compact_file, "{line}").expect("write compact line");
        }
    }

    let older = SystemTime::UNIX_EPOCH + Duration::from_secs(1_760_000_000);
    let newer = older + Duration::from_secs(60);
    File::options()
        .write(true)
        .open(&full_path)
        .expect("open full for mtime")
        .set_modified(older)
        .expect("set full mtime");
    File::options()
        .write(true)
        .open(&compact_path)
        .expect("open compact for mtime")
        .set_modified(newer)
        .expect("set compact mtime");

    (tmp, conv_id)
}

fn local_dt(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> DateTime<Local> {
    Local
        .with_ymd_and_hms(year, month, day, hour, min, sec)
        .single()
        .expect("valid local datetime")
}

fn setup_usage_fixture(
    session_count: usize,
) -> (TempDir, agy_core::sessions::SessionIndex, DateTime<Local>) {
    let tmp = TempDir::new().expect("create tempdir");
    let gemini = tmp.path().join(".gemini");
    let app = gemini.join("antigravity");
    fs::create_dir_all(app.join("brain")).expect("create brain");
    fs::create_dir_all(app.join("conversations")).expect("create conversations");
    write_file_bytes(
        &gemini.join("projects.json"),
        br#"{"projects":{"E:\\Work\\alpha":"AlphaProject","E:\\Work\\beta":"BetaProject"}}"#,
    );

    let sum_db = app.join("conversation_summaries.db");
    let mut conn = Connection::open_with_flags(
        &sum_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .expect("open usage summaries db");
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
    .expect("create usage summaries table");

    let models = [
        "MODEL_PLACEHOLDER_M37",
        "MODEL_CLAUDE_4_5_SONNET",
        "MODEL_PLACEHOLDER_M47",
    ];
    let workspaces = [
        r#"["file:///E%3A/Work/alpha"]"#,
        r#"["file:///E%3A/Work/beta"]"#,
    ];

    {
        let tx = conn.transaction().expect("begin usage tx");
        {
            let mut stmt = tx
                .prepare("INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)")
                .expect("prepare usage insert");
            for i in 0..session_count {
                let id = conv_id_for(i);
                let day = 1 + (i % 25);
                let hour = i % 24;
                let mtime = format!("2026-11-{day:02} {hour:02}:30:00+00:00");
                stmt.execute(rusqlite::params![
                    id,
                    format!("Usage Session {i:03}"),
                    "Preview",
                    workspaces[i % 2],
                    "proj-1",
                    "",
                    "",
                    0,
                    mtime
                ])
                .expect("insert usage summary");
            }
        }
        tx.commit().expect("commit usage summaries");
    }
    drop(conn);

    let step_lines = build_large_transcript_lines(20);
    let transcript_payload = format!("{}\n", step_lines.join("\n"));
    #[expect(
        clippy::duration_suboptimal_units,
        reason = "Unix エポック秒の基準時刻を秒単位で明示する"
    )]
    let base_epoch = SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_000_000); // ~2026-11-06 UTC
    for i in 0..session_count {
        let id = conv_id_for(i);
        write_conversation_db_model(&app, &id, models[i % models.len()]);
        let path = app
            .join("brain")
            .join(&id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        write_file_bytes(&path, transcript_payload.as_bytes());
        let mtime = base_epoch + Duration::from_secs((i as u64 % 20) * 86_400);
        File::options()
            .write(true)
            .open(&path)
            .expect("open usage transcript for mtime")
            .set_modified(mtime)
            .expect("set usage transcript mtime");
        let db_path = app.join("conversations").join(format!("{id}.db"));
        File::options()
            .write(true)
            .open(&db_path)
            .expect("open usage db for mtime")
            .set_modified(mtime)
            .expect("set usage db mtime");
    }

    let paths = GeminiPaths::from_gemini_dir(&gemini);
    let index = load_session_index(&paths);
    let now_local = local_dt(2026, 11, 26, 12, 0, 0);
    (tmp, index, now_local)
}

fn setup_customizations_fixture() -> TempDir {
    let tmp = TempDir::new().expect("create tempdir");
    let g = tmp.path();

    write_file_bytes(
        &g.join("antigravity").join("mcp_config.json"),
        br#"{"mcpServers":{"srv_0":{"tools":{"tool_0_0":{"eager":true}}}}}"#,
    );
    write_file_bytes(
        &g.join("config").join("mcp_config.json"),
        br#"{"mcpServers":{"srv_1":{"tools":{"tool_1_0":{"eager":true}}}}}"#,
    );

    for s in 0..4 {
        let srv_dir = g.join("antigravity").join("mcp").join(format!("srv_{s}"));
        write_file_bytes(
            &srv_dir.join("instructions.md"),
            b"Always validate input arguments before invoking tools.\n",
        );
        for t in 0..8 {
            let body = format!(
                r#"{{"name":"tool_{s}_{t}","description":"Tool {t} on server {s}","parameters":{{"type":"object"}}}}"#
            );
            write_file_bytes(&srv_dir.join(format!("tool_{s}_{t}.json")), body.as_bytes());
        }
    }

    for b in 0..6 {
        let skill_dir = g
            .join("antigravity")
            .join("builtin")
            .join("skills")
            .join(format!("builtin-skill-{b}"));
        let md = format!(
            "---\nname: builtin-skill-{b}\ndescription: Builtin skill {b} description.\n---\n# Skill {b}\nBody text.\n"
        );
        write_file_bytes(&skill_dir.join("SKILL.md"), md.as_bytes());
    }

    for p in 0..5 {
        let pdir = g.join("config").join("plugins").join(format!("plugin-{p}"));
        write_file_bytes(
            &pdir.join(".mcp.json"),
            format!(r#"{{"mcpServers":{{"plug_srv_{p}":{{"tools":{{"plug_tool_{p}":{{"eager":true}}}}}}}}}}"#).as_bytes(),
        );
        for r in 0..4 {
            let rule_md = if r % 2 == 0 {
                format!("# Always Rule {p}-{r}\nKeep invariants intact.\n")
            } else {
                format!(
                    "---\ndescription: Deferred rule {p}-{r}\nglobs: \"**/*.rs\"\n---\n# Deferred\n"
                )
            };
            write_file_bytes(
                &pdir.join("rules").join(format!("rule_{r}.md")),
                rule_md.as_bytes(),
            );
        }
        let skill_md = format!(
            "---\nname: plugin-skill-{p}\ndescription: Plugin skill {p}\n---\n# Body\nSteps.\n"
        );
        write_file_bytes(
            &pdir.join("skills").join("main").join("SKILL.md"),
            skill_md.as_bytes(),
        );
        write_file_bytes(
            &pdir.join("agents").join("reviewer.md"),
            b"---\nname: reviewer\ndescription: Code reviewer\n---\nReview carefully.\n",
        );
        write_file_bytes(
            &pdir.join("hooks").join("hooks.json"),
            br#"{"hooks":{"PreToolUse":[{"matcher":"Edit","hooks":[{"type":"command","command":"echo ok"}]}]}}"#,
        );
    }

    write_file_bytes(
        &g.join("config").join("hooks.json"),
        br#"{"hooks":{"PostToolUse":[{"matcher":"Write","hooks":[{"type":"command","command":"echo done"}]}]}}"#,
    );

    tmp
}

fn bench_load_session_index_500(c: &mut Criterion) {
    let tmp = setup_session_index_fixture(500, 5);
    let paths = GeminiPaths::from_gemini_dir(tmp.path().join(".gemini"));
    c.bench_function("load_session_index_500", |b| {
        b.iter(|| black_box(load_session_index(black_box(&paths))));
    });
}

fn bench_analyze_conversation_large(c: &mut Criterion) {
    let (tmp, conv_id) = setup_large_conversation_fixture();
    let app_data = tmp.path().join(".gemini").join("antigravity");
    let sanity =
        analyze_conversation(&app_data, &conv_id, None, None).expect("sanity analyze succeeds");
    assert!(sanity.total_tool_calls > 0);
    assert!(!sanity.heavy_tool_calls.is_empty());
    assert!(sanity.buckets.tool_call_outputs > 0);

    c.bench_function("analyze_conversation_large", |b| {
        b.iter(|| {
            black_box(
                analyze_conversation(black_box(&app_data), black_box(&conv_id), None, None)
                    .expect("analyze_conversation succeeds"),
            )
        });
    });
}

fn bench_aggregate_usage_200(c: &mut Criterion) {
    let (_tmp, index, now_local) = setup_usage_fixture(200);
    let cancel = AtomicBool::new(false);

    let mut group = c.benchmark_group("aggregate_usage_200_cold_and_warm");
    group.bench_function("cold", |b| {
        b.iter_batched(
            UsageCache::new,
            |mut cache| {
                black_box(aggregate_usage_at(
                    black_box(&index),
                    UsagePeriod::Last30Days,
                    DEFAULT_MAX_USAGE_SESSIONS,
                    &mut cache,
                    &cancel,
                    now_local,
                ))
            },
            BatchSize::SmallInput,
        );
    });

    let mut warm_cache = UsageCache::new();
    let warm_report = aggregate_usage_at(
        &index,
        UsagePeriod::Last30Days,
        DEFAULT_MAX_USAGE_SESSIONS,
        &mut warm_cache,
        &cancel,
        now_local,
    )
    .expect("warm up usage cache");
    assert_eq!(warm_report.total_sessions, 200);
    assert!(!warm_report.heavy_tools.is_empty());

    group.bench_function("warm", |b| {
        b.iter(|| {
            black_box(aggregate_usage_at(
                black_box(&index),
                UsagePeriod::Last30Days,
                DEFAULT_MAX_USAGE_SESSIONS,
                &mut warm_cache,
                &cancel,
                now_local,
            ))
        });
    });
    group.finish();
}

fn bench_monitor_snapshot_clone(c: &mut Criterion) {
    let idx_tmp = setup_session_index_fixture(500, 5);
    let idx_paths = GeminiPaths::from_gemini_dir(idx_tmp.path().join(".gemini"));
    let index = load_session_index(&idx_paths);

    let (conv_tmp, conv_id) = setup_large_conversation_fixture();
    let app_data = conv_tmp.path().join(".gemini").join("antigravity");
    let analysis =
        analyze_conversation(&app_data, &conv_id, None, None).expect("build analysis fixture");

    let (_usage_tmp, usage_index, now_local) = setup_usage_fixture(200);
    let mut cache = UsageCache::new();
    let cancel = AtomicBool::new(false);
    let usage_report = aggregate_usage_at(
        &usage_index,
        UsagePeriod::Last30Days,
        DEFAULT_MAX_USAGE_SESSIONS,
        &mut cache,
        &cancel,
        now_local,
    )
    .expect("build usage report fixture");

    let cust_tmp = setup_customizations_fixture();
    let cust_paths = GeminiPaths::from_gemini_dir(cust_tmp.path());
    let customizations = scan_customizations(&cust_paths);

    let snapshot = MonitorSnapshot {
        index: std::sync::Arc::new(index),
        selected_id: Some(conv_id),
        analysis: Some(std::sync::Arc::new(analysis)),
        usage_report: Some(std::sync::Arc::new(usage_report)),
        customizations: Some(std::sync::Arc::new(customizations)),
        ..MonitorSnapshot::default()
    };

    c.bench_function("monitor_snapshot_clone", |b| {
        b.iter(|| black_box(black_box(&snapshot).clone()));
    });
}

fn bench_scan_customizations_bounded(c: &mut Criterion) {
    let tmp = setup_customizations_fixture();
    let paths = GeminiPaths::from_gemini_dir(tmp.path());
    let sanity = scan_customizations(&paths);
    assert!(sanity.items.iter().any(|item| {
        item.kind == CustomizationKind::McpTool && item.timing == LoadTiming::Always
    }));
    assert!(sanity.items.iter().any(|item| {
        item.kind == CustomizationKind::McpTool && item.timing == LoadTiming::Deferred
    }));

    c.bench_function("scan_customizations_bounded", |b| {
        b.iter(|| black_box(scan_customizations(black_box(&paths))));
    });
}

criterion_group!(
    benches,
    bench_load_session_index_500,
    bench_analyze_conversation_large,
    bench_aggregate_usage_200,
    bench_monitor_snapshot_clone,
    bench_scan_customizations_bounded
);
criterion_main!(benches);
