//! Integration tests for native Application `replicas` (parallel slots),
//! per-slot isolation, scale-up/scale-down reconciliation, single-slot lifecycle
//! & log targeting, API validation, and MCP tools.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tower::ServiceExt;

use self_host::apps::ApplicationRecord;
use self_host::docker::FakeDocker;
use self_host::metrics::Metrics;
use self_host::native::lifecycle::{
    NativeRuntime, desired_slots, plan_reconcile, slot_working_dir, validate_slot_target,
};
use self_host::native::supervision::{
    ServiceStatus, SlotStatus, slot_environment, slot_service_id,
};
use self_host::routes::FakeRoutes;
use self_host::store::{FakeStateStore, Runtime, StateStore};
use self_host::tailnet::{Arrival, NodeLookup};

const API_KEY: &str = "replicas-test-key";

struct StaticNodes;

#[async_trait]
impl NodeLookup for StaticNodes {
    async fn node_of(&self, _: IpAddr) -> Option<String> {
        Some("operator-laptop".into())
    }
}

#[derive(Debug, Clone)]
struct FakeSlot {
    service_id: String,
    command: Vec<String>,
    working_dir: PathBuf,
    slot_dir: PathBuf,
    env: Vec<(String, String)>,
    replicas: u32,
    running: bool,
    ready: bool,
    intended_running: bool,
    pid: Option<u32>,
    uptime_seconds: Option<u64>,
    starts: u32,
    stops: u32,
}

#[derive(Default)]
struct FakeState {
    next_pid: u32,
    data_root: PathBuf,
    /// app_id -> (slot_key -> FakeSlot)
    slots: HashMap<String, BTreeMap<Option<u32>, FakeSlot>>,
    /// Persisted slot directories created on disk (kept on scale-down).
    dirs_on_disk: Vec<PathBuf>,
}

/// Slot 1 is the legacy `<id>` service, keyed `None` like `desired_slots`.
fn key(slot: u32) -> Option<u32> {
    (slot > 1).then_some(slot)
}

/// Records what the API forwards to the native runtime. Real process and
/// environment behavior is covered against s6 in `native_supervision_linux`.
struct FakeNativeRuntime {
    state: Mutex<FakeState>,
}

impl FakeNativeRuntime {
    fn new(data_root: PathBuf) -> Self {
        Self {
            state: Mutex::new(FakeState {
                next_pid: 10_000,
                data_root,
                slots: HashMap::new(),
                dirs_on_disk: Vec::new(),
            }),
        }
    }

    fn snapshot(&self, app_id: &str) -> BTreeMap<Option<u32>, FakeSlot> {
        self.state
            .lock()
            .unwrap()
            .slots
            .get(app_id)
            .cloned()
            .unwrap_or_default()
    }

    fn dirs(&self) -> Vec<PathBuf> {
        self.state.lock().unwrap().dirs_on_disk.clone()
    }
}

#[async_trait]
impl NativeRuntime for FakeNativeRuntime {
    async fn deploy(
        &self,
        record: &ApplicationRecord,
        env: Vec<(String, String)>,
        running: bool,
    ) -> Result<()> {
        let Runtime::Native(def) = &record.runtime else {
            bail!("not native");
        };
        let replicas = def.replicas.max(1);
        let desired = desired_slots(replicas);
        let mut guard = self.state.lock().unwrap();
        let home = guard.data_root.join(&record.id);
        let base_workdir = match &def.working_dir {
            Some(rel) => home.join(rel),
            None => home.clone(),
        };
        let existing: Vec<Option<u32>> = guard
            .slots
            .get(&record.id)
            .map(|m| m.keys().copied().collect())
            .unwrap_or_default();

        let plan = plan_reconcile(&existing, &desired, |slot| {
            let wd = slot_working_dir(&base_workdir, slot);
            guard
                .slots
                .get(&record.id)
                .and_then(|m| m.get(&slot))
                .is_some_and(|existing_slot| {
                    existing_slot.command == def.command
                        && existing_slot.working_dir == wd
                        && existing_slot
                            .env
                            .iter()
                            .filter(|(k, _)| !self_host::native::supervision::is_slot_variable(k))
                            .cloned()
                            .collect::<Vec<_>>()
                            == env
                })
        });

        let mut next_pid = guard.next_pid;
        let mut alloc_pid = || {
            next_pid += 1;
            next_pid
        };
        let mut created_dirs = Vec::new();
        let app_slots = guard.slots.entry(record.id.clone()).or_default();

        // Remove excess slots (keep dirs_on_disk intact!)
        for slot in &plan.remove {
            app_slots.remove(slot);
        }

        // Update kept slots in place without restarting healthy ones
        for &slot in &plan.keep_in_place {
            if let Some(entry) = app_slots.get_mut(&slot) {
                entry.replicas = replicas;
                if running && !(entry.running && entry.ready && entry.intended_running) {
                    entry.running = true;
                    entry.ready = true;
                    entry.intended_running = true;
                    entry.pid = Some(alloc_pid());
                    entry.uptime_seconds = Some(1);
                    entry.starts += 1;
                } else if !running && (entry.running || entry.intended_running) {
                    entry.running = false;
                    entry.ready = false;
                    entry.intended_running = false;
                    entry.pid = None;
                    entry.uptime_seconds = None;
                    entry.stops += 1;
                }
            }
        }

        // Replace changed slots or prepare new slots
        for &slot in plan.replace.iter().chain(plan.prepare.iter()) {
            let working_dir = slot_working_dir(&base_workdir, slot);
            let slot_dir = working_dir.clone();
            if slot.is_some() {
                created_dirs.push(slot_dir.clone());
            }
            let mut full_env = env.clone();
            full_env.extend(slot_environment(slot.unwrap_or(1), replicas, &slot_dir));
            let prev_starts = app_slots.get(&slot).map(|s| s.starts).unwrap_or(0);
            let prev_stops = app_slots.get(&slot).map(|s| s.stops).unwrap_or(0);
            let pid = running.then(&mut alloc_pid);
            app_slots.insert(
                slot,
                FakeSlot {
                    service_id: slot_service_id(&record.id, slot),
                    command: def.command.clone(),
                    working_dir,
                    slot_dir,
                    env: full_env,
                    replicas,
                    running,
                    ready: running,
                    intended_running: running,
                    pid,
                    uptime_seconds: running.then_some(5),
                    starts: prev_starts + u32::from(running),
                    stops: prev_stops + u32::from(plan.replace.contains(&slot)),
                },
            );
        }

        guard.next_pid = next_pid;
        for dir in created_dirs {
            if !guard.dirs_on_disk.contains(&dir) {
                guard.dirs_on_disk.push(dir);
            }
        }
        Ok(())
    }

    async fn start(&self, record: &ApplicationRecord, slot: Option<u32>) -> Result<()> {
        let replicas = validate_slot_target(record, slot)?;
        let mut guard = self.state.lock().unwrap();
        let mut next_pid = guard.next_pid;
        let Some(app_slots) = guard.slots.get_mut(&record.id) else {
            bail!("not prepared");
        };
        let keys: Vec<Option<u32>> = match slot {
            Some(k) => vec![key(k)],
            None => desired_slots(replicas),
        };
        for key in keys {
            if let Some(entry) = app_slots.get_mut(&key) {
                next_pid += 1;
                entry.running = true;
                entry.ready = true;
                entry.intended_running = true;
                entry.pid = Some(next_pid);
                entry.uptime_seconds = Some(1);
                entry.starts += 1;
            }
        }
        guard.next_pid = next_pid;
        Ok(())
    }

    async fn stop(&self, record: &ApplicationRecord, slot: Option<u32>) -> Result<()> {
        validate_slot_target(record, slot)?;
        let mut guard = self.state.lock().unwrap();
        let Some(app_slots) = guard.slots.get_mut(&record.id) else {
            return Ok(());
        };
        let keys: Vec<Option<u32>> = match slot {
            Some(k) => vec![key(k)],
            None => app_slots.keys().copied().collect(),
        };
        for key in keys {
            if let Some(entry) = app_slots.get_mut(&key) {
                entry.running = false;
                entry.ready = false;
                entry.intended_running = false;
                entry.pid = None;
                entry.uptime_seconds = None;
                entry.stops += 1;
            }
        }
        Ok(())
    }

    async fn restart(&self, record: &ApplicationRecord, slot: Option<u32>) -> Result<()> {
        self.stop(record, slot).await?;
        self.start(record, slot).await
    }

    async fn remove(&self, record: &ApplicationRecord, delete_data: bool) -> Result<()> {
        let mut guard = self.state.lock().unwrap();
        guard.slots.remove(&record.id);
        if delete_data {
            let prefix = guard.data_root.join(&record.id);
            guard.dirs_on_disk.retain(|d| !d.starts_with(&prefix));
        }
        Ok(())
    }

    async fn status(&self, record: &ApplicationRecord) -> Result<ServiceStatus> {
        let replicas = match &record.runtime {
            Runtime::Native(def) => def.replicas.max(1),
            _ => 1,
        };
        let guard = self.state.lock().unwrap();
        let Some(app_slots) = guard.slots.get(&record.id) else {
            bail!("not deployed");
        };
        if replicas <= 1 {
            let Some(entry) = app_slots.get(&None) else {
                bail!("missing single slot");
            };
            return Ok(ServiceStatus {
                running: entry.running,
                ready: entry.ready,
                intended_running: entry.intended_running,
                runner_pid: entry.pid,
                uptime_seconds: entry.uptime_seconds,
                exit_code: if entry.running { None } else { Some(0) },
                slots: vec![SlotStatus {
                    slot: 1,
                    running: entry.running,
                    ready: entry.ready,
                    intended_running: entry.intended_running,
                    runner_pid: entry.pid,
                    uptime_seconds: entry.uptime_seconds,
                    exit_code: if entry.running { None } else { Some(0) },
                }],
                stale_slots: false,
            });
        }
        let mut slots = Vec::new();
        for k in 1..=replicas {
            if let Some(entry) = app_slots.get(&key(k)) {
                slots.push(SlotStatus {
                    slot: k,
                    running: entry.running,
                    ready: entry.ready,
                    intended_running: entry.intended_running,
                    runner_pid: entry.pid,
                    uptime_seconds: entry.uptime_seconds,
                    exit_code: if entry.running { None } else { Some(0) },
                });
            }
        }
        Ok(ServiceStatus::aggregate(slots))
    }

    async fn logs(
        &self,
        record: &ApplicationRecord,
        slot: Option<u32>,
    ) -> Result<mpsc::Receiver<String>> {
        let replicas = validate_slot_target(record, slot)?;
        let (tx, rx) = mpsc::channel(16);
        let lines = if replicas <= 1 {
            vec!["single-slot line".to_string()]
        } else if let Some(k) = slot {
            vec![format!("only slot {k} output")]
        } else {
            (1..=replicas)
                .map(|k| format!("[slot-{k}] hello from slot {k}"))
                .collect()
        };
        tokio::spawn(async move {
            for line in lines {
                let _ = tx.send(line).await;
            }
        });
        Ok(rx)
    }
}

async fn setup() -> (Router, Arc<FakeNativeRuntime>, FakeStateStore) {
    let store = FakeStateStore::new();
    store.store_state("api_key", API_KEY).await.unwrap();
    store.store_state("dns_suffix", "home.lan").await.unwrap();
    let native = Arc::new(FakeNativeRuntime::new(PathBuf::from(
        "/var/lib/self-host/native-data",
    )));
    let router = self_host::boot_app_with_native_runtime(
        store.clone(),
        Arc::new(FakeDocker::new()),
        Arc::new(FakeRoutes::new()),
        Metrics::new(),
        native.clone(),
    )
    .await;
    (router, native, store)
}

async fn api(
    router: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {API_KEY}"));
    let body = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, value)
}

async fn wait_task(router: &Router, task_id: &str) -> Value {
    for _ in 0..100 {
        let (_, events) = api(router, "GET", "/events", None).await;
        if let Some(event) = events
            .as_array()
            .into_iter()
            .flatten()
            .find(|e| e["id"].as_str() == Some(task_id))
            && matches!(event["status"].as_str(), Some("completed" | "failed"))
        {
            return event.clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
    panic!("task {task_id} did not finish");
}

async fn mcp(router: &Router, method: &str, params: Value) -> Value {
    let mut request = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("host", "host.tailnet.ts.net")
        .header("authorization", format!("Bearer {API_KEY}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string(),
        ))
        .unwrap();
    request.extensions_mut().insert(Arrival {
        name: "host.tailnet.ts.net".into(),
        peer: "100.64.0.1".parse().unwrap(),
        nodes: Arc::new(StaticNodes),
    });
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn single_replica_keeps_backwards_compatible_layout_and_service_name() {
    let (router, native, _) = setup().await;
    let (status, created) = api(
        &router,
        "POST",
        "/apps",
        Some(json!({
            "name": "legacy-worker",
            "runtime": {
                "kind": "native",
                "command": ["/bin/sleep", "300"],
                "working_dir": "work"
            },
            "publication": { "kind": "unpublished" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let event = wait_task(&router, created["task_id"].as_str().unwrap()).await;
    assert_eq!(event["status"], "completed", "{event}");

    let (_, app) = api(&router, "GET", &format!("/apps/id/{id}"), None).await;
    assert_eq!(app["status"], "running");
    assert_eq!(app["runtime"]["replicas"], 1);
    assert_eq!(app["services"].as_array().unwrap().len(), 1);
    assert_eq!(app["services"][0]["service"], "main");
    assert!(app["services"][0]["pid"].is_number());
    assert!(app["services"][0]["uptime_seconds"].is_number());

    let slots = native.snapshot(&id);
    assert_eq!(slots.len(), 1);
    let only = &slots[&None];
    assert_eq!(only.service_id, id);
    assert_eq!(
        only.working_dir,
        PathBuf::from(format!("/var/lib/self-host/native-data/{id}/work"))
    );
    assert!(only.env.contains(&("SELF_HOST_SLOT".into(), "1".into())));
    assert!(
        only.env
            .contains(&("SELF_HOST_REPLICAS".into(), "1".into()))
    );
    assert!(only.env.contains(&(
        "SELF_HOST_SLOT_DIR".into(),
        format!("/var/lib/self-host/native-data/{id}/work")
    )));
    assert!(native.dirs().is_empty());

    // Single-replica logs remain unprefixed.
    let (log_status, log_body) = api(&router, "GET", &format!("/apps/id/{id}/logs"), None).await;
    assert_eq!(log_status, StatusCode::OK);
    let log_text = log_body.as_str().unwrap();
    assert!(log_text.contains("data: single-slot line"), "{log_text}");
    assert!(!log_text.contains("[slot-1]"), "{log_text}");
}

#[tokio::test]
async fn multi_slot_isolation_scale_up_scale_down_and_single_slot_targeting() {
    let (router, native, _) = setup().await;

    // 1. Deploy directly with replicas = 2
    let (status, created) = api(
        &router,
        "POST",
        "/apps",
        Some(json!({
            "name": "gh-runner",
            "runtime": {
                "kind": "native",
                "command": ["/bin/sh", "-c", "exec ./run.sh"],
                "working_dir": "runner",
                "replicas": 2
            },
            "publication": { "kind": "unpublished" },
            "environment": { "RUNNER_ORG": "momoi-labs" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let event = wait_task(&router, created["task_id"].as_str().unwrap()).await;
    assert_eq!(event["status"], "completed", "{event}");

    // Check per-slot isolation and injected env metadata
    let slots = native.snapshot(&id);
    assert_eq!(slots.len(), 2);
    for k in 1..=2_u32 {
        let s = &slots[&key(k)];
        let (expected_id, expected_dir) = if k == 1 {
            (
                id.clone(),
                format!("/var/lib/self-host/native-data/{id}/runner"),
            )
        } else {
            (
                format!("{id}-{k}"),
                format!("/var/lib/self-host/native-data/{id}/runner/slots/{k}"),
            )
        };
        assert_eq!(s.service_id, expected_id);
        assert_eq!(s.working_dir, PathBuf::from(&expected_dir));
        assert_eq!(s.slot_dir, PathBuf::from(&expected_dir));
        assert!(s.env.contains(&("SELF_HOST_SLOT".into(), k.to_string())));
        assert!(
            s.env
                .contains(&("SELF_HOST_REPLICA_INDEX".into(), k.to_string()))
        );
        assert!(s.env.contains(&("SELF_HOST_REPLICAS".into(), "2".into())));
        assert!(s.env.contains(&("SELF_HOST_SLOT_DIR".into(), expected_dir)));
    }
    let pid1_before = slots[&None].pid.unwrap();
    let pid2_before = slots[&Some(2)].pid.unwrap();

    // Check GET /apps/id/{id} aggregate + per-slot status
    let (_, observed) = api(&router, "GET", &format!("/apps/id/{id}"), None).await;
    assert_eq!(observed["status"], "running");
    assert_eq!(observed["runtime"]["replicas"], 2);
    let svcs = observed["services"].as_array().unwrap();
    assert_eq!(svcs.len(), 2);
    assert_eq!(svcs[0]["service"], "slot-1");
    assert_eq!(svcs[0]["slot"], 1);
    assert_eq!(svcs[0]["state"], "running");
    assert_eq!(svcs[0]["health"], "healthy");
    assert_eq!(svcs[0]["pid"], pid1_before);
    assert_eq!(svcs[1]["service"], "slot-2");
    assert_eq!(svcs[1]["slot"], 2);
    assert_eq!(svcs[1]["pid"], pid2_before);

    // 2. Scale up 2 -> 4: healthy slots 1 & 2 MUST NOT restart!
    let mut updated_runtime = observed["runtime"].clone();
    updated_runtime["replicas"] = json!(4);
    let (status, scaled_up) = api(
        &router,
        "PUT",
        &format!("/apps/id/{id}"),
        Some(json!({ "runtime": updated_runtime })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{scaled_up}");
    let event = wait_task(&router, scaled_up["task_id"].as_str().unwrap()).await;
    assert_eq!(event["status"], "completed", "{event}");

    let slots_after_up = native.snapshot(&id);
    assert_eq!(slots_after_up.len(), 4);
    assert_eq!(slots_after_up[&None].pid, Some(pid1_before));
    assert_eq!(slots_after_up[&None].starts, 1);
    assert_eq!(slots_after_up[&Some(2)].pid, Some(pid2_before));
    assert_eq!(slots_after_up[&Some(2)].starts, 1);
    assert_eq!(slots_after_up[&Some(3)].starts, 1);
    assert_eq!(slots_after_up[&Some(4)].starts, 1);

    // 3. Target a single slot: stop slot 2, verify slots 1/3/4 keep running and app stays running
    let (status, stopped_slot2) =
        api(&router, "POST", &format!("/apps/id/{id}/stop?slot=2"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{stopped_slot2}");
    let event = wait_task(&router, stopped_slot2["task_id"].as_str().unwrap()).await;
    assert_eq!(event["status"], "completed", "{event}");

    let (_, after_stop2) = api(&router, "GET", &format!("/apps/id/{id}"), None).await;
    assert_eq!(after_stop2["status"], "running");
    assert_eq!(after_stop2["services"][0]["state"], "running");
    assert_eq!(after_stop2["services"][1]["state"], "stopped");
    assert!(after_stop2["services"][1]["pid"].is_null());
    assert_eq!(after_stop2["services"][2]["state"], "running");
    assert_eq!(after_stop2["services"][3]["state"], "running");

    // Start slot 2 via JSON body {"slot": 2}
    let (status, started_slot2) = api(
        &router,
        "POST",
        &format!("/apps/id/{id}/start"),
        Some(json!({ "slot": 2 })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started_slot2}");
    let event = wait_task(&router, started_slot2["task_id"].as_str().unwrap()).await;
    assert_eq!(event["status"], "completed", "{event}");
    let slots_after_start2 = native.snapshot(&id);
    assert!(slots_after_start2[&Some(2)].running);
    assert_eq!(slots_after_start2[&None].pid, Some(pid1_before));
    let pid2_restarted = slots_after_start2[&Some(2)].pid.unwrap();
    assert_ne!(pid2_restarted, pid2_before);

    // Restart slot 3 only
    let pid3_before = slots_after_start2[&Some(3)].pid.unwrap();
    let (status, restarted_slot3) = api(
        &router,
        "POST",
        &format!("/apps/id/{id}/restart?slot=3"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{restarted_slot3}");
    let event = wait_task(&router, restarted_slot3["task_id"].as_str().unwrap()).await;
    assert_eq!(event["status"], "completed", "{event}");
    let slots_after_r3 = native.snapshot(&id);
    assert_eq!(slots_after_r3[&None].pid, Some(pid1_before));
    assert_ne!(slots_after_r3[&Some(3)].pid.unwrap(), pid3_before);

    // Status of one slot
    let (s_slot, one_slot) = api(&router, "GET", &format!("/apps/id/{id}?slot=2"), None).await;
    assert_eq!(s_slot, StatusCode::OK, "{one_slot}");
    let only = one_slot["services"].as_array().unwrap();
    assert_eq!(only.len(), 1);
    assert_eq!(only[0]["slot"], 2);
    assert_eq!(
        api(&router, "GET", &format!("/apps/id/{id}?slot=9"), None)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );

    // Logs: aggregate (prefixed) vs single slot (?slot=2)
    let (s_all, logs_all) = api(&router, "GET", &format!("/apps/id/{id}/logs"), None).await;
    assert_eq!(s_all, StatusCode::OK);
    let text_all = logs_all.as_str().unwrap();
    assert!(
        text_all.contains("[slot-1] hello from slot 1"),
        "{text_all}"
    );
    assert!(
        text_all.contains("[slot-4] hello from slot 4"),
        "{text_all}"
    );

    let (s_one, logs_one) = api(&router, "GET", &format!("/apps/id/{id}/logs?slot=2"), None).await;
    assert_eq!(s_one, StatusCode::OK);
    let text_one = logs_one.as_str().unwrap();
    assert!(text_one.contains("only slot 2 output"), "{text_one}");
    assert!(!text_one.contains("[slot-1]"), "{text_one}");

    // Out-of-range slot and mismatched query/body return 400
    assert_eq!(
        api(&router, "POST", &format!("/apps/id/{id}/stop?slot=0"), None)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api(&router, "POST", &format!("/apps/id/{id}/stop?slot=9"), None)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api(
            &router,
            "POST",
            &format!("/apps/id/{id}/stop?slot=1"),
            Some(json!({ "slot": 2 }))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api(&router, "GET", &format!("/apps/id/{id}/logs?slot=5"), None)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );

    // 4. Scale down 4 -> 2: removes slots 3 & 4, keeps slots 1 & 2 running, keeps dirs on disk!
    updated_runtime["replicas"] = json!(2);
    let (status, scaled_down) = api(
        &router,
        "PUT",
        &format!("/apps/id/{id}"),
        Some(json!({ "runtime": updated_runtime })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{scaled_down}");
    let event = wait_task(&router, scaled_down["task_id"].as_str().unwrap()).await;
    assert_eq!(event["status"], "completed", "{event}");

    let slots_after_down = native.snapshot(&id);
    assert_eq!(slots_after_down.len(), 2);
    assert_eq!(slots_after_down[&None].pid, Some(pid1_before));
    assert_eq!(slots_after_down[&Some(2)].pid, Some(pid2_restarted));
    // Slot directories 3 and 4 remain on disk.
    let dirs = native.dirs();
    assert!(dirs.contains(&PathBuf::from(format!(
        "/var/lib/self-host/native-data/{id}/runner/slots/3"
    ))));
    assert!(dirs.contains(&PathBuf::from(format!(
        "/var/lib/self-host/native-data/{id}/runner/slots/4"
    ))));

    // 5. Scale down 2 -> 1: slot 1 keeps running as `<id>`.
    updated_runtime["replicas"] = json!(1);
    let (status, to_one) = api(
        &router,
        "PUT",
        &format!("/apps/id/{id}"),
        Some(json!({ "runtime": updated_runtime })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{to_one}");
    let event = wait_task(&router, to_one["task_id"].as_str().unwrap()).await;
    assert_eq!(event["status"], "completed", "{event}");

    let slots_at_one = native.snapshot(&id);
    assert_eq!(slots_at_one.len(), 1);
    assert_eq!(slots_at_one[&None].pid, Some(pid1_before));
    let (_, app_at_one) = api(&router, "GET", &format!("/apps/id/{id}"), None).await;
    assert_eq!(app_at_one["services"][0]["service"], "main");
}

#[tokio::test]
async fn validation_rejects_invalid_replicas_web_multi_slot_and_reserved_slot_env() {
    let (router, _, _) = setup().await;

    // replicas = 0
    let (status, _) = api(
        &router,
        "POST",
        "/apps",
        Some(json!({
            "name": "bad-zero",
            "runtime": { "kind": "native", "command": ["/bin/sleep", "10"], "replicas": 0 },
            "publication": { "kind": "unpublished" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // replicas > 1 with Publication::Web
    let (status, body) = api(
        &router,
        "POST",
        "/apps",
        Some(json!({
            "name": "bad-web",
            "runtime": {
                "kind": "native",
                "command": ["/bin/sleep", "10"],
                "port": 18080,
                "replicas": 2
            },
            "publication": { "kind": "web" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Reserved SELF_HOST_SLOT variable
    let (status, body) = api(
        &router,
        "POST",
        "/apps",
        Some(json!({
            "name": "bad-env",
            "runtime": { "kind": "native", "command": ["/bin/sleep", "10"], "replicas": 2 },
            "publication": { "kind": "unpublished" },
            "environment": { "SELF_HOST_SLOT": "99" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn mcp_tools_deploy_scale_target_slot_and_stream_slot_logs() {
    let (router, native, _) = setup().await;

    // 1. tools/list advertises replicas and slot parameters
    let list = mcp(&router, "tools/list", json!({})).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    let update = tools.iter().find(|t| t["name"] == "update_app").unwrap();
    assert!(update["inputSchema"]["properties"]["replicas"].is_object());
    let stop = tools.iter().find(|t| t["name"] == "stop_app").unwrap();
    assert!(stop["inputSchema"]["properties"]["slot"].is_object());
    let logs = tools.iter().find(|t| t["name"] == "app_logs").unwrap();
    assert!(logs["inputSchema"]["properties"]["slot"].is_object());

    // 2. deploy_app with replicas: 2
    let deployed = mcp(
        &router,
        "tools/call",
        json!({
            "name": "deploy_app",
            "arguments": {
                "name": "mcp-runner",
                "runtime": { "kind": "native", "command": ["/bin/sleep", "60"], "replicas": 2 },
                "publication": { "kind": "unpublished" }
            }
        }),
    )
    .await;
    assert_eq!(deployed["result"]["isError"], false, "{deployed}");
    let id = deployed["result"]["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let task_id = deployed["result"]["structuredContent"]["task_id"]
        .as_str()
        .unwrap();
    assert_eq!(wait_task(&router, task_id).await["status"], "completed");

    // 3. update_app with { id, replicas: 3 } scales without restarting slots 1 & 2
    let pid1 = native.snapshot(&id)[&None].pid.unwrap();
    let scaled = mcp(
        &router,
        "tools/call",
        json!({
            "name": "update_app",
            "arguments": { "id": id, "replicas": 3 }
        }),
    )
    .await;
    assert_eq!(scaled["result"]["isError"], false, "{scaled}");
    let scale_task = scaled["result"]["structuredContent"]["task_id"]
        .as_str()
        .unwrap();
    assert_eq!(wait_task(&router, scale_task).await["status"], "completed");
    assert_eq!(native.snapshot(&id).len(), 3);
    assert_eq!(native.snapshot(&id)[&None].pid, Some(pid1));

    // 4. stop_app with slot = 2 stops only slot 2
    let stopped = mcp(
        &router,
        "tools/call",
        json!({
            "name": "stop_app",
            "arguments": { "id": id, "slot": 2 }
        }),
    )
    .await;
    assert_eq!(stopped["result"]["isError"], false, "{stopped}");
    let stop_task = stopped["result"]["structuredContent"]["task_id"]
        .as_str()
        .unwrap();
    assert_eq!(wait_task(&router, stop_task).await["status"], "completed");
    assert!(native.snapshot(&id)[&None].running);
    assert!(!native.snapshot(&id)[&Some(2)].running);
    assert!(native.snapshot(&id)[&Some(3)].running);

    // 5. app_logs with slot = 2 reads slot 2 logs
    let slot_logs = mcp(
        &router,
        "tools/call",
        json!({
            "name": "app_logs",
            "arguments": { "id": id, "slot": 2 }
        }),
    )
    .await;
    assert_eq!(slot_logs["result"]["isError"], false, "{slot_logs}");
    let text = slot_logs["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("only slot 2 output"), "{text}");
}
