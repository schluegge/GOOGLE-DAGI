use crate::factory::{Evidence, Factory, FindingInput, Severity, FINDINGS_FILE, PROPOSALS_FILE};
use crate::server::CockpitMcp;
use dagi_core::swarm_ext::lessons::LessonBook;
use rusqlite::{params, Connection};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};

fn tmp_ws(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("dagi-mcp-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(p.join(".factory")).unwrap();
    p
}

/// Writes a journal with the cockpit's schema: run `r1` (older) and run `r2` (latest).
fn seed_journal(ws: &Path) {
    let conn = Connection::open(ws.join(".factory/DAG_JOURNAL.sqlite")).unwrap();
    conn.execute_batch(
        "CREATE TABLE dag_runs (run_id TEXT PRIMARY KEY, intent TEXT NOT NULL, created_at TEXT NOT NULL, status TEXT NOT NULL);
         CREATE TABLE dag_nodes (run_id TEXT NOT NULL, node_order INTEGER NOT NULL, node_id TEXT NOT NULL,
             depends_on_json TEXT NOT NULL, target_file TEXT NOT NULL, prompt TEXT NOT NULL, state TEXT NOT NULL,
             retry_count INTEGER NOT NULL, last_good_content TEXT NOT NULL, extracted_signatures_json TEXT NOT NULL,
             injected_context_count INTEGER NOT NULL, last_error TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'code',
             PRIMARY KEY (run_id, node_id));
         CREATE TABLE journal_events (seq INTEGER PRIMARY KEY AUTOINCREMENT, run_id TEXT NOT NULL, ts TEXT NOT NULL,
             node_id TEXT NOT NULL, event_type TEXT NOT NULL, detail TEXT NOT NULL);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO dag_runs VALUES ('r1', 'old intent', '2026-12-01T10:00:00+00:00', 'DONE')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO dag_runs VALUES ('r2', 'build a todo app', '2026-12-20T10:00:00+00:00', 'ACTIVE')",
        [],
    )
    .unwrap();
    let nodes = [
        (
            "r2",
            0,
            "util",
            "[]",
            "src/util.rs",
            "Completed",
            0,
            "pub fn add() {}",
            "",
        ),
        (
            "r2",
            1,
            "page",
            "[\"util\"]",
            "web/index.html",
            "Completed",
            1,
            "<html>é</html>",
            "",
        ),
        (
            "r2",
            2,
            "api",
            "[\"util\"]",
            "src/api.rs",
            "Failed",
            2,
            "",
            "error[E0425]: cannot find value `x`",
        ),
        (
            "r2",
            3,
            "evil",
            "[]",
            "../outside.txt",
            "Completed",
            0,
            "x",
            "",
        ),
        ("r1", 0, "old", "[]", "old.rs", "Completed", 0, "", ""),
    ];
    for (run, order, id, deps, target, state, retries, content, err) in nodes {
        conn.execute(
            "INSERT INTO dag_nodes VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, '[\"fn add\"]', 2, ?10, 'code')",
            params![run, order, id, deps, target, format!("write {id}"), state, retries, content, err],
        )
        .unwrap();
    }
    for i in 0..5 {
        let node = if i % 2 == 0 { "util" } else { "api" };
        conn.execute(
            "INSERT INTO journal_events (run_id, ts, node_id, event_type, detail) VALUES ('r2', ?1, ?2, 'VERIFY', ?3)",
            params![format!("t{i}"), node, format!("event {i}")],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO journal_events (run_id, ts, node_id, event_type, detail) VALUES ('r1', 't9', 'old', 'ACCEPT', 'old event')",
        [],
    )
    .unwrap();
    fs::create_dir_all(ws.join("web")).unwrap();
    fs::write(ws.join("web/index.html"), "<html></html>").unwrap();
}

fn finding(title: &str, evidence: Vec<Evidence>) -> FindingInput {
    FindingInput {
        kind: "ui".into(),
        title: title.into(),
        evidence,
        repro: "open / and click Login".into(),
        severity: Severity::High,
    }
}

fn lines(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn status_without_journal_is_empty_not_an_error() {
    let ws = tmp_ws("nojournal");
    let f = Factory::new(&ws, &[]).unwrap();
    let s = f.dag_status(None).unwrap();
    assert!(s["run"].is_null());
    assert_eq!(s["all_completed"], false);
    assert_eq!(
        f.journal_tail(None, None, None).unwrap()["events"],
        serde_json::json!([])
    );
    assert!(f.node_get("util", None, None).is_err());
    assert!(
        !ws.join(".factory/DAG_JOURNAL.sqlite").exists(),
        "reads must not create the journal"
    );
}

#[test]
fn dag_status_reads_latest_run_and_counts_states() {
    let ws = tmp_ws("status");
    seed_journal(&ws);
    let f = Factory::new(&ws, &[]).unwrap();
    let s = f.dag_status(None).unwrap();
    assert_eq!(s["run"]["run_id"], "r2");
    assert_eq!(s["run"]["intent"], "build a todo app");
    assert_eq!(s["counts"]["Completed"], 3);
    assert_eq!(s["counts"]["Failed"], 1);
    assert_eq!(s["all_completed"], false);
    let ids: Vec<_> = s["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["util", "page", "api", "evil"]);
    assert_eq!(s["nodes"][2]["has_error"], true);
    assert_eq!(s["nodes"][1]["depends_on"], serde_json::json!(["util"]));

    let old = f.dag_status(Some("r1")).unwrap();
    assert_eq!(old["all_completed"], true);
    assert_eq!(old["nodes"].as_array().unwrap().len(), 1);
    assert!(f
        .dag_status(Some("nope"))
        .unwrap_err()
        .contains("unknown run"));
}

#[test]
fn node_get_returns_full_record_and_truncates_on_char_boundary() {
    let ws = tmp_ws("node");
    seed_journal(&ws);
    let f = Factory::new(&ws, &[]).unwrap();
    let api = f.node_get("api", None, None).unwrap();
    assert_eq!(api["state"], "Failed");
    assert_eq!(api["retry_count"], 2);
    assert_eq!(api["prompt"], "write api");
    assert!(api["last_error"].as_str().unwrap().contains("E0425"));
    assert_eq!(api["extracted_signatures"], serde_json::json!(["fn add"]));

    // "<html>é" is 8 bytes; a 7-byte cap would split the é, so 6 bytes come back.
    let page = f.node_get("page", None, Some(7)).unwrap();
    assert_eq!(page["last_good_content"], "<html>");
    assert_eq!(page["content_truncated"], true);
    let full = f.node_get("page", None, None).unwrap();
    assert_eq!(full["content_truncated"], false);

    assert!(
        f.node_get("old", None, None).is_err(),
        "old node is not in the latest run"
    );
    assert_eq!(f.node_get("old", Some("r1"), None).unwrap()["run_id"], "r1");
}

#[test]
fn journal_tail_is_newest_n_oldest_first_and_filters() {
    let ws = tmp_ws("journal");
    seed_journal(&ws);
    let f = Factory::new(&ws, &[]).unwrap();
    let all = f.journal_tail(Some(3), None, None).unwrap();
    let details: Vec<_> = all["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["detail"].as_str().unwrap())
        .collect();
    assert_eq!(details, ["event 3", "event 4", "old event"]);

    let r2_api = f.journal_tail(None, Some("r2"), Some("api")).unwrap();
    let details: Vec<_> = r2_api["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["detail"].as_str().unwrap())
        .collect();
    assert_eq!(details, ["event 1", "event 3"]);

    let capped = f.journal_tail(Some(100_000), None, None).unwrap();
    assert_eq!(capped["events"].as_array().unwrap().len(), 6);
}

#[test]
fn telemetry_query_filters_by_level_and_text_and_keeps_newest() {
    let ws = tmp_ws("telemetry");
    let mut body = String::new();
    for i in 0..10 {
        let level = if i % 2 == 0 { "ERR" } else { "OK" };
        body.push_str(&format!(
            "{{\"ts\":\"t{i}\",\"level\":\"{level}\",\"event\":\"Node n{i} Selector miss\"}}\n"
        ));
    }
    body.push_str("not json\n");
    fs::write(ws.join(".factory/TELEMETRY.jsonl"), body).unwrap();
    let f = Factory::new(&ws, &[]).unwrap();

    let errs = f.telemetry_query(Some("err"), None, Some(2)).unwrap();
    assert_eq!(errs["matched"], 5);
    let ts: Vec<_> = errs["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["ts"].as_str().unwrap())
        .collect();
    assert_eq!(ts, ["t6", "t8"]);

    let text = f.telemetry_query(None, Some("N3 SELECTOR"), None).unwrap();
    assert_eq!(text["matched"], 1);
    assert_eq!(text["lines"][0]["ts"], "t3");

    let none = Factory::new(&tmp_ws("telemetry-none"), &[]).unwrap();
    assert_eq!(
        none.telemetry_query(None, None, None).unwrap()["matched"],
        0
    );
}

#[test]
fn lessons_get_lists_all_or_matches_an_error_class() {
    let ws = tmp_ws("lessons");
    let mut book = LessonBook::default();
    book.record(
        "error[E0425]: cannot find value `x` in this scope",
        "src/a.rs",
        1,
        "declare x first",
        "t0",
    );
    book.save(&ws).unwrap();
    let f = Factory::new(&ws, &[]).unwrap();

    let all = f.lessons_get(None).unwrap();
    assert_eq!(all["lessons"].as_array().unwrap().len(), 1);
    assert_eq!(all["lessons"][0]["fix_summary"], "declare x first");

    let hit = f
        .lessons_get(Some("error[E0425]: cannot find value `y` in this scope"))
        .unwrap();
    assert_eq!(hit["relevant"].as_array().unwrap().len(), 1);
    assert!(hit["relevant"][0]
        .as_str()
        .unwrap()
        .contains("declare x first"));
    let miss = f.lessons_get(Some("thread 'main' panicked")).unwrap();
    assert_eq!(miss["relevant"], serde_json::json!([]));
}

#[test]
fn artifact_path_lists_only_completed_targets_inside_the_workspace() {
    let ws = tmp_ws("artifact");
    seed_journal(&ws);
    let f = Factory::new(&ws, &[]).unwrap();
    let a = f.artifact_path().unwrap();
    let canon = fs::canonicalize(&ws).unwrap();
    assert_eq!(a["workspace"], canon.display().to_string());
    assert_eq!(a["run_id"], "r2");
    let accepted = a["accepted"].as_array().unwrap();
    let ids: Vec<_> = accepted
        .iter()
        .map(|n| n["node_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        ["util", "page"],
        "Failed node and the `..` target are left out"
    );
    assert_eq!(accepted[0]["exists"], false);
    assert_eq!(accepted[1]["exists"], true);
    assert_eq!(
        accepted[1]["path"],
        canon.join("web/index.html").display().to_string()
    );
}

#[test]
fn file_finding_appends_intake_shape_and_counts_repeated_titles() {
    let ws = tmp_ws("finding");
    let f = Factory::new(&ws, &[]).unwrap();
    let ev = vec![Evidence {
        path: None,
        name: Some("console.log".into()),
        text: Some("TypeError: x\r\n".into()),
    }];
    let first = f
        .file_finding(&finding("Login button does nothing", ev))
        .unwrap();
    assert_eq!(first["previous_reports"], 0);
    let ev_path = first["evidence"][0].as_str().unwrap();
    assert!(ev_path.starts_with(".factory/attachments/") && ev_path.ends_with(".log"));
    assert_eq!(
        fs::read_to_string(ws.join(ev_path)).unwrap(),
        "TypeError: x\n"
    );

    let second = f
        .file_finding(&finding("  login   BUTTON does nothing ", vec![]))
        .unwrap();
    assert_eq!(second["previous_reports"], 1);
    assert_ne!(first["id"], second["id"]);

    let rows = lines(&ws.join(".factory").join(FINDINGS_FILE));
    assert_eq!(rows.len(), 2);
    for key in [
        "kind", "title", "evidence", "repro", "severity", "id", "ts", "source",
    ] {
        assert!(rows[0].get(key).is_some(), "missing {key}");
    }
    assert_eq!(rows[0]["severity"], "high");
    assert_eq!(rows[0]["source"], "mcp");
    assert_eq!(rows[1]["title"], "login   BUTTON does nothing");
}

#[test]
fn file_finding_rejects_bad_input_without_writing() {
    let ws = tmp_ws("finding-bad");
    let f = Factory::new(&ws, &[]).unwrap();
    assert!(f.file_finding(&finding("   ", vec![])).is_err());
    assert!(f.file_finding(&finding(&"x".repeat(201), vec![])).is_err());
    let mut no_kind = finding("t", vec![]);
    no_kind.kind = " ".into();
    assert!(f.file_finding(&no_kind).is_err());
    let both = Evidence {
        path: Some("/etc/hostname".into()),
        name: None,
        text: Some("x".into()),
    };
    assert!(f.file_finding(&finding("t", vec![both])).is_err());
    let neither = Evidence::default();
    assert!(f.file_finding(&finding("t", vec![neither])).is_err());
    let many = (0..11)
        .map(|_| Evidence {
            path: None,
            name: None,
            text: Some("x".into()),
        })
        .collect();
    assert!(f.file_finding(&finding("t", many)).is_err());
    assert!(!ws.join(".factory").join(FINDINGS_FILE).exists());
}

#[test]
fn evidence_files_must_live_in_the_workspace_or_an_allowed_dir() {
    let ws = tmp_ws("evidence");
    let outside = tmp_ws("evidence-outside");
    let allowed = tmp_ws("evidence-allowed");
    fs::write(outside.join("secret.txt"), "key").unwrap();
    fs::write(allowed.join("shot.png"), [0x89, b'P', b'N', b'G']).unwrap();
    fs::write(ws.join("trace.txt"), "trace").unwrap();
    let path_ev = |p: &Path| Evidence {
        path: Some(p.display().to_string()),
        name: None,
        text: None,
    };

    let f = Factory::new(&ws, std::slice::from_ref(&allowed)).unwrap();
    let err = f
        .file_finding(&finding("t", vec![path_ev(&outside.join("secret.txt"))]))
        .unwrap_err();
    assert!(err.contains("outside"), "{err}");
    let traversal = ws
        .join("..")
        .join(outside.file_name().unwrap())
        .join("secret.txt");
    assert!(f
        .file_finding(&finding("t", vec![path_ev(&traversal)]))
        .is_err());
    assert!(!ws.join(".factory").join(FINDINGS_FILE).exists());

    let ok = f
        .file_finding(&finding(
            "t",
            vec![
                path_ev(&ws.join("trace.txt")),
                path_ev(&allowed.join("shot.png")),
            ],
        ))
        .unwrap();
    assert!(ok["evidence"][1].as_str().unwrap().ends_with(".png"));

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("secret.txt"), ws.join("link.txt")).unwrap();
        assert!(f
            .file_finding(&finding("t", vec![path_ev(&ws.join("link.txt"))]))
            .is_err());
    }
}

#[test]
fn sealed_tests_stay_under_factory_sealed() {
    let ws = tmp_ws("sealed");
    let f = Factory::new(&ws, &[]).unwrap();
    let first = f
        .add_sealed_test("ui/login.spec.ts", "test('a', () => {});\r\n")
        .unwrap();
    assert_eq!(first["path"], ".factory/sealed/ui/login.spec.ts");
    assert_eq!(first["replaced"], false);
    assert_eq!(
        fs::read_to_string(ws.join(".factory/sealed/ui/login.spec.ts")).unwrap(),
        "test('a', () => {});\n"
    );
    let again = f
        .add_sealed_test("ui/login.spec.ts", "test('b', () => {});")
        .unwrap();
    assert_eq!(again["replaced"], true);
    assert_ne!(first["sha256"], again["sha256"]);

    for bad in [
        "../escape.js",
        "/etc/passwd",
        "a/../../b.js",
        "./a.js",
        "C:/x.js",
        "a\\b.js",
        "",
        "ui",
    ] {
        assert!(f.add_sealed_test(bad, "x").is_err(), "accepted {bad:?}");
    }
    assert!(f.add_sealed_test("empty.js", "  \n").is_err());
    assert!(f
        .add_sealed_test("big.js", &"x".repeat(256 * 1024 + 1))
        .is_err());
    assert!(!ws.join("escape.js").exists() && !ws.join(".factory/escape.js").exists());

    #[cfg(unix)]
    {
        let outside = tmp_ws("sealed-outside");
        std::os::unix::fs::symlink(&outside, ws.join(".factory/sealed/out")).unwrap();
        let r = f.add_sealed_test("out/pwn.js", "x").unwrap();
        assert!(r["path"].as_str().unwrap().starts_with(".factory/sealed/"));
        assert!(
            !outside.join("pwn.js").exists(),
            "a link must not carry the write outside"
        );
    }
}

#[test]
fn propose_instruction_validates_role_and_stores_once() {
    let ws = tmp_ws("proposal");
    let f = Factory::new(&ws, &[]).unwrap();
    assert!(f
        .propose_instruction("hacker", "x")
        .unwrap_err()
        .contains("unknown role"));
    assert!(f.propose_instruction("worker", " ").is_err());
    let a = f
        .propose_instruction("Worker", "Reply with one fenced block.")
        .unwrap();
    assert_eq!(a["role"], "worker");
    assert_eq!(a["duplicate"], false);
    let b = f
        .propose_instruction("worker", "Reply with one fenced block.")
        .unwrap();
    assert_eq!(b["duplicate"], true);
    assert_eq!(a["id"], b["id"]);
    f.propose_instruction("visual-qa", "Compare against the last screenshot.")
        .unwrap();
    let rows = lines(&ws.join(".factory").join(PROPOSALS_FILE));
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["status"], "candidate");
}

#[test]
fn server_exposes_exactly_the_contract_tools() {
    let ws = tmp_ws("server");
    let server = CockpitMcp::new(Factory::new(&ws, &[]).unwrap());
    let mut names = server.tool_names();
    names.sort();
    assert_eq!(
        names,
        [
            "add_sealed_test",
            "artifact_path",
            "dag_status",
            "file_finding",
            "journal_tail",
            "lessons_get",
            "node_get",
            "propose_instruction",
            "telemetry_query",
        ]
    );
    let read_only = server.read_only_tools();
    let mut read_only: Vec<_> = read_only.iter().map(String::as_str).collect();
    read_only.sort();
    assert_eq!(
        read_only,
        [
            "artifact_path",
            "dag_status",
            "journal_tail",
            "lessons_get",
            "node_get",
            "telemetry_query"
        ]
    );
}

#[test]
fn parse_args_reads_workspace_and_evidence_dirs() {
    let args: Vec<String> = [
        "--mcp",
        "--evidence-dir",
        "/tmp/shots",
        "/work/ws",
        "--evidence-dir",
        "/tmp/logs",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let (ws, dirs) = crate::parse_args(&args);
    assert_eq!(ws, PathBuf::from("/work/ws"));
    assert!(dirs.starts_with(&[PathBuf::from("/tmp/shots"), PathBuf::from("/tmp/logs")]));
    let (ws, _) = crate::parse_args(&[]);
    assert_eq!(ws, PathBuf::from("."));
}
