//! E6 wiring: "Pull next work" replaces the typed intent with the top item of the intake queue
//! (`dagi_core::intake`), and the run's outcome is written back to `.factory/INTAKE.json`.
//!
//! 1. `pull_next_work` fetches `agent-ready` issues on its own thread (network stays off the UI
//!    and off the bus lock), then `begin_intake` ranks findings, issues and roadmap milestones,
//!    claims the first eligible item and queues it for the architect exactly like a typed intent.
//! 2. When every node of the run is verified, `intake_run_finished(Ok)` marks the item done.
//!    When a node exhausts its heals, `intake_run_finished(Err)` puts the item back in the
//!    queue, or escalates it after `intake::MAX_ATTEMPTS` failed runs.
//! 3. A typed intent releases a claimed item without counting a failure.
//!
//! All state lives in the ledger file, so a crash-recovered run still reports its outcome.

use super::*;
use dagi_core::intake::{self, FailOutcome, Intake, WorkItem};

/// Ranked queue from every enabled source. A source that cannot be read is logged and skipped.
fn gather(
    bus: &mut SharedBus,
    cfg: &Intake,
    issues: Result<Vec<serde_json::Value>, String>,
) -> Vec<WorkItem> {
    let ws = bus.workspace.clone();
    let mut items = Vec::new();
    if cfg.findings {
        match intake::load_findings(&ws) {
            Ok((f, bad)) => {
                if bad > 0 {
                    bus.log(
                        "WARN",
                        format!(
                            "Intake skipped {bad} malformed line(s) in .factory/FINDINGS.jsonl"
                        ),
                    );
                }
                items.extend(f);
            }
            Err(e) => bus.log("WARN", format!("Intake: {e}")),
        }
    }
    match issues {
        Ok(list) => items.extend(intake::issue_items(&list)),
        Err(e) => bus.log("WARN", format!("Intake: issues unavailable: {e}")),
    }
    if cfg.roadmap {
        match intake::load_roadmap(&ws) {
            Ok(r) => items.extend(r),
            Err(e) => bus.log("WARN", format!("Intake: {e}")),
        }
    }
    intake::rank(items)
}

impl SharedBus {
    /// Claims the next intake item and queues it for the architect. Returns its key.
    pub(crate) fn begin_intake(
        &mut self,
        issues: Result<Vec<serde_json::Value>, String>,
    ) -> Option<String> {
        let mut ledger = match Intake::load(&self.workspace) {
            Ok(l) => l,
            Err(e) => {
                self.log("ERR", format!("Intake off: {e}"));
                return None;
            }
        };
        if let Some(k) = ledger.claimed() {
            let k = k.to_string();
            self.log("WARN", format!("Intake: {k} is still being built"));
            return None;
        }
        let ranked = gather(self, &ledger, issues);
        let Some(item) = ledger.next(&ranked).cloned() else {
            self.status = "Intake queue is empty".into();
            self.log(
                "INFO",
                "Intake: nothing eligible in findings, issues or roadmap",
            );
            return None;
        };
        let pending = ledger.pending(&ranked);
        if let Err(e) = ledger
            .claim(&item)
            .and_then(|_| ledger.save(&self.workspace))
        {
            self.log("ERR", format!("Intake: could not claim {}: {e}", item.key));
            return None;
        }
        self.queue_architect_intent(&intake::intent_text(&item));
        self.log(
            "INFO",
            format!(
                "Intake picked {} ({} eligible): {}",
                item.key, pending, item.title
            ),
        );
        Some(item.key)
    }

    /// Writes a run's outcome back to the ledger. No-op when no intake item is claimed.
    pub(crate) fn intake_run_finished(&mut self, outcome: Result<(), &str>) {
        let mut ledger = match Intake::load(&self.workspace) {
            Ok(l) => l,
            Err(e) => {
                self.log("WARN", format!("Intake outcome not recorded: {e}"));
                return;
            }
        };
        let note = match outcome {
            Ok(()) => ledger.complete().map(|k| ("OK", format!("Intake: {k} done"))),
            Err(err) => match ledger.fail(err) {
                FailOutcome::NothingClaimed => None,
                FailOutcome::Retry(n) => Some((
                    "WARN",
                    format!(
                        "Intake: run failed (attempt {n}/{}); the item goes back to the queue",
                        intake::MAX_ATTEMPTS
                    ),
                )),
                FailOutcome::Escalated => Some((
                    "ERR",
                    format!(
                        "Intake: item failed {} runs and is escalated; it needs a human (AGENTS.md section 6)",
                        intake::MAX_ATTEMPTS
                    ),
                )),
            },
        };
        let Some((level, text)) = note else { return };
        match ledger.save(&self.workspace) {
            Ok(()) => self.log(level, text),
            Err(e) => self.log("ERR", format!("Intake ledger not saved: {e}")),
        }
    }

    /// Releases a claimed item without counting a failure (typed intent, or a claim left over
    /// from a run that did not survive a restart).
    pub(crate) fn intake_release(&mut self, why: &str) {
        let Ok(mut ledger) = Intake::load(&self.workspace) else {
            return;
        };
        if let Some(k) = ledger.release() {
            match ledger.save(&self.workspace) {
                Ok(()) => self.log("INFO", format!("Intake: released {k} ({why})")),
                Err(e) => self.log("ERR", format!("Intake ledger not saved: {e}")),
            }
        }
    }
}

/// Fetches issues off the UI thread, then claims and queues the next item.
pub(crate) fn pull_next_work(bus: Arc<Mutex<SharedBus>>) {
    let ws = bus.lock().unwrap().workspace.clone();
    std::thread::spawn(move || {
        let issues = Intake::load(&ws).and_then(|cfg| dagi_api::github::fetch_ready_issues(&cfg));
        bus.lock().unwrap().begin_intake(issues);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v14_wiring_tests::bus_for;
    use dagi_core::intake::{append_finding, Finding, ItemState, Severity};

    const GOOD: &str = "\x60\x60\x60python\ndef double(x):\n    return 2 * x\n\x60\x60\x60";
    const BROKEN: &str = "\x60\x60\x60python\ndef double(x:\n    return 2 * x\n\x60\x60\x60";

    fn roadmap(bus: &SharedBus) {
        fs::write(
            bus.workspace.join(".factory/ROADMAP.json"),
            serde_json::json!({"milestones": [
                {"id": "E1", "status": "done"},
                {"id": "E6", "status": "planned", "summary": "Work intake", "depends_on": ["E1"]}
            ]})
            .to_string(),
        )
        .unwrap();
    }

    fn load_util(bus: &mut SharedBus) {
        let graph: IncomingDagGraph = serde_json::from_value(serde_json::json!({
            "nodes": [{ "id": "util", "target_file": "app/util.py", "prompt": "double(x) returns 2x", "kind": "code" }]
        }))
        .unwrap();
        bus.load_petgraph_dag(graph).unwrap();
    }

    fn answer(bus: &Arc<Mutex<SharedBus>>, content: &str) {
        let (msg_id, worker) = {
            let mut b = bus.lock().unwrap();
            b.schedule_ready_dag_nodes();
            let d = b.outbound_queue.pop_front().expect("a dispatch");
            (d.msg_id, d.role)
        };
        handle_inbound_bridge_message(
            bus,
            InboundBridgeMsg {
                msg_type: "RESPONSE_CAPTURED".into(),
                msg_id,
                role: worker,
                node_id: "util".into(),
                content: content.into(),
                roles: Vec::new(),
                canvas_armed: false,
            },
        );
    }

    fn ledger(bus: &Arc<Mutex<SharedBus>>) -> Intake {
        Intake::load(&bus.lock().unwrap().workspace).unwrap()
    }

    #[test]
    fn pull_claims_top_item_and_queues_it_for_the_architect() {
        let mut bus = bus_for("intake-pull");
        roadmap(&bus);
        let issue = serde_json::json!({"number": 4, "title": "Fix login", "state": "open",
            "body": "steps", "labels": [{"name": "agent-ready"}]});
        assert_eq!(
            bus.begin_intake(Ok(vec![issue])).as_deref(),
            Some("issue:4")
        );
        let arch = bus.outbound_queue.pop_front().expect("architect dispatch");
        assert_eq!(arch.role, "architect");
        assert!(
            arch.prompt.contains("[intake issue:4] Fix login"),
            "{}",
            arch.prompt
        );
        assert!(arch.prompt.contains("GitHub issue #4\nsteps"));
        assert_eq!(
            bus.dag_intent,
            intake::intent_text(
                &intake::issue_items(&[
                    serde_json::json!({"number": 4, "title": "Fix login", "body": "steps", "labels": ["agent-ready"]})
                ])[0]
            )
        );
        assert_eq!(
            Intake::load(&bus.workspace).unwrap().claimed(),
            Some("issue:4")
        );
        // One intake run at a time.
        assert_eq!(bus.begin_intake(Ok(vec![])), None);
        assert!(bus.outbound_queue.is_empty());
    }

    #[test]
    fn urgent_findings_beat_issues_and_unavailable_issues_do_not_stop_intake() {
        let mut bus = bus_for("intake-finding");
        roadmap(&bus);
        append_finding(
            &bus.workspace,
            &Finding {
                kind: "bug".into(),
                title: "Save button dead".into(),
                evidence: vec![],
                repro: "click save".into(),
                severity: Severity::Critical,
            },
        )
        .unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(bus.workspace.join(".factory/FINDINGS.jsonl"))
            .unwrap()
            .write_all(b"garbage\n")
            .unwrap();
        assert_eq!(
            bus.begin_intake(Err("GitHub answered 403".into()))
                .as_deref(),
            Some("finding:save button dead")
        );
        assert!(bus
            .logs
            .iter()
            .any(|l| l.text.contains("issues unavailable: GitHub answered 403")));
        assert!(bus.logs.iter().any(|l| l.text.contains("1 malformed line")));
    }

    #[test]
    fn empty_queue_and_broken_ledger_queue_nothing() {
        let mut bus = bus_for("intake-empty");
        assert_eq!(bus.begin_intake(Ok(vec![])), None);
        assert_eq!(bus.status, "Intake queue is empty");
        fs::write(
            bus.workspace.join(".factory/INTAKE.json"),
            r#"{"repo":"bad"}"#,
        )
        .unwrap();
        roadmap(&bus);
        assert_eq!(bus.begin_intake(Ok(vec![])), None);
        assert!(bus.outbound_queue.is_empty());
        assert!(bus.logs.iter().any(|l| l.text.starts_with("Intake off:")));
    }

    #[test]
    fn verified_run_marks_the_item_done_and_it_is_never_picked_again() {
        let mut bus = bus_for("intake-done");
        roadmap(&bus);
        assert_eq!(bus.begin_intake(Ok(vec![])).as_deref(), Some("roadmap:E6"));
        bus.outbound_queue.clear();
        load_util(&mut bus);
        let bus = Arc::new(Mutex::new(bus));
        answer(&bus, GOOD);
        let l = ledger(&bus);
        assert_eq!(l.items["roadmap:E6"].state, ItemState::Done);
        assert_eq!(l.claimed(), None);
        let mut b = bus.lock().unwrap();
        assert_eq!(b.begin_intake(Ok(vec![])), None);
        assert_eq!(b.status, "Intake queue is empty");
    }

    #[test]
    fn exhausted_run_requeues_then_escalates() {
        let mut bus = bus_for("intake-fail");
        roadmap(&bus);
        let bus = {
            bus.begin_intake(Ok(vec![])).unwrap();
            bus.outbound_queue.clear();
            load_util(&mut bus);
            Arc::new(Mutex::new(bus))
        };
        for _ in 0..3 {
            answer(&bus, BROKEN);
        }
        let l = ledger(&bus);
        assert_eq!(l.items["roadmap:E6"].state, ItemState::Open);
        assert_eq!(l.items["roadmap:E6"].attempts, 1);
        assert!(!l.items["roadmap:E6"].last_error.is_empty());

        {
            let mut b = bus.lock().unwrap();
            assert_eq!(b.begin_intake(Ok(vec![])).as_deref(), Some("roadmap:E6"));
            b.outbound_queue.clear();
            load_util(&mut b);
        }
        for _ in 0..3 {
            answer(&bus, BROKEN);
        }
        let l = ledger(&bus);
        assert_eq!(l.items["roadmap:E6"].state, ItemState::Escalated);
        let mut b = bus.lock().unwrap();
        assert!(b.logs.iter().any(|x| x.text.contains("escalated")));
        assert_eq!(b.begin_intake(Ok(vec![])), None);
    }

    #[test]
    fn release_and_outcome_without_claim_change_nothing() {
        let mut bus = bus_for("intake-release");
        roadmap(&bus);
        bus.intake_run_finished(Err("x"));
        bus.intake_run_finished(Ok(()));
        assert!(!bus.workspace.join(".factory/INTAKE.json").exists());
        bus.begin_intake(Ok(vec![])).unwrap();
        bus.intake_release("typed intent");
        let l = Intake::load(&bus.workspace).unwrap();
        assert_eq!(l.items["roadmap:E6"].state, ItemState::Open);
        assert_eq!(l.items["roadmap:E6"].attempts, 0);
        assert!(bus
            .logs
            .iter()
            .any(|x| x.text == "Intake: released roadmap:E6 (typed intent)"));
    }
}
