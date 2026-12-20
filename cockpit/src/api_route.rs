//! E5 wiring: dispatches addressed to an API worker never reach the extension. The scheduler,
//! the packs, the heal loop, the gates and the lessons are unchanged; only the last hop differs.
//!
//! 1. `stage_attachments` keeps an API worker's packs here instead of chunking them into frames.
//! 2. The IPC writer pops only browser messages (`pop_bridge_msg`); the API pump takes the rest
//!    (`take_api_jobs`), builds the request from the role's notebook and the inlined packs, and
//!    runs each call on its own thread.
//! 3. `finish_api_job` turns a reply into the same `RESPONSE_CAPTURED` a tab would send, or
//!    applies `compute::outcome` (requeue with cool-down, fail the node, disable the worker).

use super::*;
use dagi_api::ComputePort;
use dagi_core::compute::{
    self, ChatRequest, Completion, ComputeConfig, ComputeError, Conversation, Outcome,
};

/// Packs staged for one API dispatch.
#[derive(Clone)]
pub(crate) struct Staged {
    compact: String,
    files: Vec<(String, String)>,
    fresh: bool,
}

#[derive(Default)]
pub(crate) struct ApiState {
    pub(crate) config: Option<ComputeConfig>,
    staged: HashMap<String, Staged>,
    conversations: HashMap<String, Conversation>,
    ports: HashMap<String, Arc<dyn ComputePort>>,
    in_flight: BTreeSet<String>,
    cooldown_until: HashMap<String, u64>,
    failures: HashMap<String, u32>,
    pub(crate) disabled: BTreeMap<String, String>,
    last_start: HashMap<String, u64>,
}

impl ApiState {
    pub(crate) fn new(config: Option<ComputeConfig>) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }
}

/// One API call, taken from the outbound queue.
pub(crate) struct ApiJob {
    pub(crate) worker: String,
    endpoint: String,
    pub(crate) msg: OutboundBridgeMsg,
    staged: Option<Staged>,
    pub(crate) request: ChatRequest,
    port: Result<Arc<dyn ComputePort>, ComputeError>,
    started_ms: u64,
}

impl ApiJob {
    pub(crate) fn run(&self) -> Result<Completion, ComputeError> {
        match &self.port {
            Ok(p) => p.complete(&self.request),
            Err(e) => Err(e.clone()),
        }
    }
}

/// Adds one slot per configured API worker and points the architect slot at its endpoint.
/// API slots are ready at once: there is no tab to open or prime.
pub(crate) fn install_api_workers(
    workers: &mut BTreeMap<String, CanvasTabSlot>,
    cfg: &ComputeConfig,
) {
    for w in &cfg.workers {
        workers.insert(
            w.id.clone(),
            CanvasTabSlot {
                worker_id: w.id.clone(),
                role: w.role.clone(),
                primed: true,
                canvas_armed: false,
                busy_node: None,
                api: Some(w.endpoint.clone()),
            },
        );
    }
    if let (Some(ep), Some(arch)) = (&cfg.architect, workers.get_mut("architect")) {
        arch.api = Some(ep.clone());
        arch.primed = true;
    }
}

impl SharedBus {
    pub(crate) fn is_api_worker(&self, worker_id: &str) -> bool {
        self.workers.get(worker_id).is_some_and(|w| w.api.is_some())
    }

    fn is_api_dispatch(&self, m: &OutboundBridgeMsg) -> bool {
        m.msg_type == "DISPATCH_PROMPT" && self.is_api_worker(&m.role)
    }

    pub(crate) fn api_stage(
        &mut self,
        msg_id: &str,
        compact: &str,
        fresh: bool,
        files: Vec<(String, String)>,
    ) {
        self.api.staged.insert(
            msg_id.to_string(),
            Staged {
                compact: compact.to_string(),
                files,
                fresh,
            },
        );
    }

    /// Next message for the extension. API dispatches stay queued for the API pump.
    pub(crate) fn pop_bridge_msg(&mut self) -> Option<OutboundBridgeMsg> {
        let pos = self
            .outbound_queue
            .iter()
            .position(|m| !self.is_api_dispatch(m))?;
        self.outbound_queue.remove(pos)
    }

    fn api_port(
        &mut self,
        worker: &str,
        endpoint: &str,
    ) -> Result<Arc<dyn ComputePort>, ComputeError> {
        if let Some(p) = self.api.ports.get(worker) {
            return Ok(p.clone());
        }
        let ep = self
            .api
            .config
            .as_ref()
            .and_then(|c| c.endpoints.get(endpoint))
            .cloned()
            .ok_or_else(|| ComputeError::Fatal {
                status: None,
                message: format!("endpoint `{endpoint}` is not configured"),
            })?;
        let port: Arc<dyn ComputePort> = Arc::from(dagi_api::connect(&ep)?);
        self.api.ports.insert(worker.to_string(), port.clone());
        Ok(port)
    }

    /// Takes every API dispatch whose worker is free, rested and within its endpoint's pacing.
    pub(crate) fn take_api_jobs(&mut self, now_ms: u64) -> Vec<ApiJob> {
        let mut jobs = Vec::new();
        let mut i = 0;
        while i < self.outbound_queue.len() {
            let m = &self.outbound_queue[i];
            if !self.is_api_dispatch(m) {
                i += 1;
                continue;
            }
            let worker = m.role.clone();
            let endpoint = self.workers[&worker].api.clone().unwrap_or_default();
            let min_interval = self
                .api
                .config
                .as_ref()
                .and_then(|c| c.endpoints.get(&endpoint))
                .map_or(0, |e| e.min_interval_ms);
            let rested = self
                .api
                .cooldown_until
                .get(&worker)
                .is_none_or(|t| now_ms >= *t);
            if self.api.in_flight.contains(&worker)
                || !rested
                || !compute::pace_ready(
                    self.api.last_start.get(&endpoint).copied(),
                    now_ms,
                    min_interval,
                )
            {
                i += 1;
                continue;
            }
            let Some(msg) = self.outbound_queue.remove(i) else {
                break;
            };
            jobs.push(self.build_job(worker, endpoint, msg, now_ms));
        }
        jobs
    }

    fn build_job(
        &mut self,
        worker: String,
        endpoint: String,
        msg: OutboundBridgeMsg,
        now_ms: u64,
    ) -> ApiJob {
        let staged = self.api.staged.remove(&msg.msg_id);
        let tab_role = self.workers[&worker].role.clone();
        let schema = serde_json::to_string_pretty(&schema_for!(IncomingDagGraph))
            .unwrap_or_else(|_| "{}".to_string());
        let (instructions, sources) = compute::notebook_bundle(&self.workspace, &tab_role, &schema);
        let (compact, files, fresh) = match &staged {
            Some(s) => (s.compact.as_str(), s.files.as_slice(), s.fresh),
            // Unstaged follow-ups (an architect re-ask) continue the thread, as in a tab.
            None => ("", &[][..], false),
        };
        let user = compute::compose_user_message(compact, &msg.prompt, files);
        let messages = self
            .api
            .conversations
            .entry(worker.clone())
            .or_default()
            .begin(fresh, user);
        let port = self.api_port(&worker, &endpoint);
        self.api.in_flight.insert(worker.clone());
        self.api.last_start.insert(endpoint.clone(), now_ms);
        ApiJob {
            worker,
            endpoint,
            msg,
            staged,
            request: ChatRequest {
                system: compute::system_prompt(&instructions, &sources),
                messages,
            },
            port,
            started_ms: now_ms,
        }
    }

    fn api_fail_node(&mut self, job: &ApiJob, reason: &str) {
        let nid = job.msg.node_id.clone();
        if let Some(w) = self.workers.get_mut(&job.worker) {
            w.busy_node = None;
        }
        let Some(&idx) = self.node_lookup.get(&nid) else {
            self.status = format!("API architect failed: {reason}");
            self.log(
                "ERR",
                format!("API architect on `{}` failed: {}", job.endpoint, reason),
            );
            return;
        };
        let run_id = self.current_run_id.clone();
        let snapshot = self.dag_graph.node_weight_mut(idx).map(|n| {
            n.state = DagNodeState::Failed;
            n.last_error = reason.to_string();
            n.clone()
        });
        if let Some(sn) = snapshot {
            let _ = self
                .journal
                .checkpoint_node(&run_id, &sn, "FAILED_API", reason);
        }
        self.refresh_dot_export();
        self.log(
            "ERR",
            format!(
                "Node [{}] failed on API worker {}: {}",
                nid, job.worker, reason
            ),
        );
        self.schedule_ready_dag_nodes();
    }

    fn api_disable(&mut self, job: &ApiJob, reason: &str) {
        self.api
            .disabled
            .insert(job.worker.clone(), reason.to_string());
        self.api.ports.remove(&job.worker);
        let node = self.workers.get_mut(&job.worker).and_then(|w| {
            w.primed = false;
            w.busy_node.take()
        });
        if let Some(n) = node
            .and_then(|nid| self.node_lookup.get(&nid).copied())
            .and_then(|idx| self.dag_graph.node_weight_mut(idx))
        {
            n.state = DagNodeState::Pending;
            n.assigned_worker = None;
        }
        self.status = format!("API worker {} disabled", job.worker);
        self.log(
            "ERR",
            format!(
                "API worker {} (endpoint `{}`) disabled: {}. Fix .factory/{} or the key, then restart.",
                job.worker,
                job.endpoint,
                reason,
                compute::CONFIG_FILE
            ),
        );
        self.schedule_ready_dag_nodes();
    }

    /// Puts a job back at the front of the queue, with its packs, for a later attempt.
    fn api_requeue(&mut self, job: ApiJob, cooldown_ms: u64, now_ms: u64, why: &str) {
        self.api
            .cooldown_until
            .insert(job.worker.clone(), now_ms.saturating_add(cooldown_ms));
        if let Some(s) = job.staged {
            self.api.staged.insert(job.msg.msg_id.clone(), s);
        }
        self.log(
            "WARN",
            format!(
                "API worker {} will retry {} in {} s: {}",
                job.worker,
                job.msg.msg_id,
                cooldown_ms / 1000,
                why
            ),
        );
        self.outbound_queue.push_front(job.msg);
    }
}

/// Applies a finished call. A delivered reply goes through the same handler as a tab's.
pub(crate) fn finish_api_job(
    bus: &Arc<Mutex<SharedBus>>,
    job: ApiJob,
    result: Result<Completion, ComputeError>,
) {
    let delivered = {
        let mut b = bus.lock().unwrap();
        let now = b.life.now_ms();
        b.api.in_flight.remove(&job.worker);
        let failures = {
            let f = b.api.failures.entry(job.worker.clone()).or_insert(0);
            *f = if matches!(&result, Ok(c) if !c.text.trim().is_empty()) {
                0
            } else {
                *f + 1
            };
            *f
        };
        let decision = compute::outcome(&result, failures);
        let conversation = b.api.conversations.entry(job.worker.clone()).or_default();
        match &decision {
            Outcome::Deliver(text) => conversation.record_reply(text),
            _ => conversation.abandon(),
        }
        let ws = b.workspace.clone();
        swarm_ext::telemetry(
            &ws,
            "API_CALL",
            serde_json::json!({
                "worker": job.worker,
                "endpoint": job.endpoint,
                "msgId": job.msg.msg_id,
                "nodeId": job.msg.node_id,
                "ms": now.saturating_sub(job.started_ms),
                "inputTokens": result.as_ref().map_or(0, |c| c.input_tokens),
                "outputTokens": result.as_ref().map_or(0, |c| c.output_tokens),
                "status": result.as_ref().err().and_then(ComputeError::status),
                "error": result.as_ref().err().map(ComputeError::message),
            }),
        );
        match decision {
            Outcome::Deliver(text) => Some((job.worker, job.msg, text)),
            Outcome::Requeue { cooldown_ms } => {
                let why = result
                    .as_ref()
                    .err()
                    .map_or("empty reply".to_string(), |e| e.message().to_string());
                b.api_requeue(job, cooldown_ms, now, &why);
                None
            }
            Outcome::FailNode(reason) => {
                b.api_fail_node(&job, &reason);
                None
            }
            Outcome::DisableWorker(reason) => {
                b.api_disable(&job, &reason);
                None
            }
        }
    };
    if let Some((worker, msg, text)) = delivered {
        handle_inbound_bridge_message(
            bus,
            InboundBridgeMsg {
                msg_type: "RESPONSE_CAPTURED".into(),
                msg_id: msg.msg_id,
                role: worker,
                node_id: msg.node_id,
                content: text,
                roles: Vec::new(),
                canvas_armed: false,
            },
        );
    }
}

/// Moves API dispatches from the queue to worker threads every 100 ms.
pub(crate) fn start_api_pump(bus: Arc<Mutex<SharedBus>>) {
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(100));
        let jobs = match bus.lock() {
            Ok(mut b) => {
                let now = b.life.now_ms();
                b.take_api_jobs(now)
            }
            Err(_) => {
                error!("API pump stopped: the shared bus lock is poisoned");
                return;
            }
        };
        for job in jobs {
            let bus = bus.clone();
            thread::spawn(move || {
                let result = job.run();
                finish_api_job(&bus, job, result);
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v14_wiring_tests::bus_for;
    use dagi_api::mock::{openai_reply, serve, Seen};

    const GOOD: &str = "\x60\x60\x60python\ndef double(x):\n    return 2 * x\n\x60\x60\x60";
    const BROKEN: &str = "\x60\x60\x60python\ndef double(x:\n    return 2 * x\n\x60\x60\x60";

    /// A bus whose only code-capable worker is an OpenAI-compatible API worker on a mock server.
    fn api_bus(tag: &str, replies: Vec<dagi_api::mock::Reply>) -> (SharedBus, Seen) {
        let (base, seen) = serve(replies);
        let mut bus = bus_for(tag);
        bus.workers.remove("worker-1");
        let cfg = ComputeConfig::parse(
            &serde_json::json!({
                "schema_version": 1,
                "endpoints": { "mock": { "protocol": "openai", "base_url": format!("{base}/v1"), "model": "m", "max_retries": 0 } },
                "workers": [{ "id": "api-worker-1", "role": "canvas-worker-9", "endpoint": "mock" }]
            })
            .to_string(),
        )
        .unwrap();
        install_api_workers(&mut bus.workers, &cfg);
        bus.api = ApiState::new(Some(cfg));
        let graph: IncomingDagGraph = serde_json::from_value(serde_json::json!({
            "intent": "demo",
            "nodes": [{ "id": "util", "target_file": "app/util.py", "prompt": "double(x) returns 2x", "kind": "code" }]
        }))
        .unwrap();
        bus.load_petgraph_dag(graph).unwrap();
        (bus, seen)
    }

    fn run_one(bus: &Arc<Mutex<SharedBus>>, now_ms: u64) -> ChatRequest {
        let mut jobs = bus.lock().unwrap().take_api_jobs(now_ms);
        assert_eq!(jobs.len(), 1, "exactly one API job");
        let job = jobs.remove(0);
        let request = job.request.clone();
        let result = job.run();
        finish_api_job(bus, job, result);
        request
    }

    fn node_state(bus: &Arc<Mutex<SharedBus>>) -> DagNodeState {
        let b = bus.lock().unwrap();
        let idx = b.node_lookup["util"];
        b.dag_graph[idx].state.clone()
    }

    #[test]
    fn api_worker_runs_dispatch_heal_and_lesson_through_the_same_gates() {
        let (mut bus, seen) = api_bus(
            "api-flow",
            vec![
                (200, vec![], openai_reply(BROKEN)),
                (200, vec![], openai_reply(GOOD)),
            ],
        );
        bus.schedule_ready_dag_nodes();
        assert_eq!(bus.outbound_queue.len(), 1);
        assert_eq!(bus.outbound_queue[0].role, "api-worker-1");
        assert!(
            bus.outbound_frames.is_empty(),
            "no attachment frames for an API worker"
        );
        assert!(
            bus.pop_bridge_msg().is_none(),
            "the extension never sees an API dispatch"
        );
        let bus = Arc::new(Mutex::new(bus));

        let first = run_one(&bus, 0);
        assert!(first.system.contains("ROLE: WORKER"));
        assert!(first.system.contains("no notebook"));
        assert_eq!(first.messages.len(), 1);
        assert!(first.messages[0]
            .text
            .contains("## Attachment `CONTEXT_util.md`"));
        assert!(
            first.messages[0].text.contains("Then double(2) is 4"),
            "holdouts travel in the pack"
        );
        assert_eq!(node_state(&bus), DagNodeState::Healing);

        let heal = run_one(&bus, 1);
        assert_eq!(heal.messages.len(), 3, "the heal continues the thread");
        assert!(heal.messages[1].text.contains("def double(x:"));
        assert!(heal.messages[2].text.contains("HEAL_util_1.md"));
        assert_eq!(node_state(&bus), DagNodeState::Completed);

        let b = bus.lock().unwrap();
        assert_eq!(
            fs::read_to_string(b.workspace.join("app/util.py"))
                .unwrap()
                .trim(),
            "def double(x):\n    return 2 * x"
        );
        assert_eq!(
            b.lessons.lessons.len(),
            1,
            "a healed API node records a lesson"
        );
        assert!(b.workers["api-worker-1"].busy_node.is_none());
        let tel = fs::read_to_string(b.workspace.join(".factory/TELEMETRY.jsonl")).unwrap();
        assert_eq!(tel.matches("\"API_CALL\"").count(), 2);
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn rate_limit_requeues_the_same_dispatch_after_a_cooldown() {
        let (mut bus, _) = api_bus(
            "api-429",
            vec![
                (429, vec![], "{}".into()),
                (200, vec![], openai_reply(GOOD)),
            ],
        );
        bus.schedule_ready_dag_nodes();
        let bus = Arc::new(Mutex::new(bus));
        run_one(&bus, 0);
        {
            let mut b = bus.lock().unwrap();
            assert_eq!(b.outbound_queue.len(), 1, "dispatch is back in the queue");
            assert!(
                b.take_api_jobs(compute::COOLDOWN_BASE_MS - 1).is_empty(),
                "resting"
            );
            assert!(b.logs.iter().any(|l| l.text.contains("will retry")));
        }
        // Synthetic clock well past the cool-down (the bus stamps it from its own clock).
        let again = run_one(&bus, compute::COOLDOWN_BASE_MS * 10);
        assert!(
            again.messages[0]
                .text
                .contains("## Attachment `CONTEXT_util.md`"),
            "packs kept"
        );
        assert_eq!(again.messages.len(), 1);
        assert_eq!(node_state(&bus), DagNodeState::Completed);
    }

    #[test]
    fn bad_key_disables_the_worker_and_frees_the_node() {
        let (mut bus, _) = api_bus(
            "api-401",
            vec![(401, vec![], r#"{"error":{"message":"bad key"}}"#.into())],
        );
        bus.schedule_ready_dag_nodes();
        let bus = Arc::new(Mutex::new(bus));
        run_one(&bus, 0);
        assert_eq!(node_state(&bus), DagNodeState::Pending);
        let b = bus.lock().unwrap();
        assert!(!b.workers["api-worker-1"].primed);
        assert!(b.api.disabled["api-worker-1"].contains("bad key"));
        assert!(
            b.outbound_queue.is_empty(),
            "nobody else may take the node yet"
        );
    }

    #[test]
    fn rejected_request_fails_the_node() {
        let (mut bus, _) = api_bus(
            "api-400",
            vec![(
                400,
                vec![],
                r#"{"error":{"message":"prompt too long"}}"#.into(),
            )],
        );
        bus.schedule_ready_dag_nodes();
        let bus = Arc::new(Mutex::new(bus));
        run_one(&bus, 0);
        assert_eq!(node_state(&bus), DagNodeState::Failed);
        let b = bus.lock().unwrap();
        assert!(b.workers["api-worker-1"].primed, "the worker stays usable");
        assert!(b.workers["api-worker-1"].busy_node.is_none());
    }

    #[test]
    fn missing_key_disables_without_a_request() {
        let (mut bus, seen) = api_bus("api-nokey", vec![]);
        if let Some(c) = bus.api.config.as_mut() {
            c.endpoints.get_mut("mock").unwrap().api_key_env = "DAGI_COCKPIT_TEST_UNSET".into();
        }
        bus.schedule_ready_dag_nodes();
        let bus = Arc::new(Mutex::new(bus));
        run_one(&bus, 0);
        assert!(bus
            .lock()
            .unwrap()
            .api
            .disabled
            .contains_key("api-worker-1"));
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn api_workers_keep_working_behind_a_human_gate_and_skip_tab_lifecycle() {
        let (mut bus, _) = api_bus("api-gate", vec![]);
        bus.life.phase = Phase::HumanGate;
        let pool: Vec<String> = bus.snapshot(0).pool.into_iter().map(|(r, _)| r).collect();
        assert!(!pool
            .iter()
            .any(|r| r.starts_with(compute::API_WORKER_PREFIX)));
        bus.schedule_ready_dag_nodes();
        assert_eq!(bus.outbound_queue.len(), 1);
        assert_eq!(bus.outbound_queue[0].role, "api-worker-1");
    }

    #[test]
    fn pacing_holds_a_second_call_on_the_same_endpoint() {
        let (mut bus, _) = api_bus("api-pace", vec![]);
        if let Some(c) = bus.api.config.as_mut() {
            c.endpoints.get_mut("mock").unwrap().min_interval_ms = 1_000;
        }
        bus.api.last_start.insert("mock".into(), 500);
        bus.schedule_ready_dag_nodes();
        assert!(bus.take_api_jobs(1_499).is_empty());
        let jobs = bus.take_api_jobs(1_500);
        assert_eq!(jobs.len(), 1);
        assert!(
            bus.take_api_jobs(9_999).is_empty(),
            "one call in flight per worker"
        );
    }

    #[test]
    fn api_architect_replaces_the_architect_tab() {
        let mut bus = bus_for("api-arch");
        let cfg = ComputeConfig::parse(
            r#"{"schema_version":1,"endpoints":{"c":{"protocol":"openai","base_url":"http://127.0.0.1:9/v1","model":"m"}},"architect":"c"}"#,
        )
        .unwrap();
        bus.workers.get_mut("architect").unwrap().primed = false;
        install_api_workers(&mut bus.workers, &cfg);
        bus.api = ApiState::new(Some(cfg));
        assert!(bus.is_api_worker("architect") && bus.workers["architect"].primed);
        bus.stage_attachments(
            "arch-1",
            "architect",
            "Plan with REPO_MAP.md",
            true,
            vec![("REPO_MAP.md".into(), "tree".into())],
        );
        bus.outbound_queue.push_back(OutboundBridgeMsg {
            msg_type: "DISPATCH_PROMPT".into(),
            msg_id: "arch-1".into(),
            role: "architect".into(),
            ..Default::default()
        });
        let jobs = bus.take_api_jobs(0);
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].request.system.contains("ROLE: ARCHITECT"));
        assert!(jobs[0].request.messages[0]
            .text
            .contains("## Attachment `REPO_MAP.md`"));
        assert!(!bus.snapshot(0).pool.iter().any(|(r, _)| r == "architect"));
    }
}
