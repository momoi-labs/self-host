use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
};
use http_body_util::BodyExt;
use self_host::{
    build_app_with_vm_runtime,
    dns_records::FakeZone,
    docker::FakeDocker,
    environments::{RunnerObservation, VmConfig, VmRuntime, VmState},
    metrics::Metrics,
    routes::FakeRoutes,
    store::{ApiKeyRecord, ApplicationRecord, AuditRow, FakeStateStore, StateStore, StoreError},
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify};
use tower::ServiceExt;

const KEY: &str = "test-key";

#[derive(Clone)]
struct FakeRuntime {
    inspect_error: bool,
    unknown_state: bool,
    fail_delete: bool,
    calls: Arc<Mutex<Vec<String>>>,
    release: Option<Arc<Notify>>,
    network: Arc<Mutex<(Option<String>, Option<String>)>>,
}

impl FakeRuntime {
    fn new() -> Self {
        Self {
            inspect_error: false,
            unknown_state: false,
            fail_delete: false,
            calls: Arc::new(Mutex::new(Vec::new())),
            release: None,
            network: Arc::new(Mutex::new((None, None))),
        }
    }

    fn unknown() -> Self {
        Self {
            unknown_state: true,
            ..Self::new()
        }
    }
}

#[async_trait]
impl VmRuntime for FakeRuntime {
    async fn inspect(&self, _id: &str) -> Result<RunnerObservation, String> {
        if self.inspect_error {
            return Err("runner unavailable".into());
        }
        if self.unknown_state {
            return Ok(RunnerObservation::default());
        }
        let (mac_address, lan_address) = self.network.lock().await.clone();
        // Lima reports its loopback forwards; the record turns them into the
        // machine's own name.
        Ok(RunnerObservation {
            state: VmState::Stopped,
            ssh_command: Some("ssh -p 60022 dev@127.0.0.1".into()),
            web_url: Some("http://127.0.0.1:54321".into()),
            mac_address,
            lan_address,
            ..RunnerObservation::default()
        })
    }

    async fn execute(
        &self,
        _id: &str,
        action: &str,
        _config: &VmConfig,
    ) -> Result<RunnerObservation, String> {
        self.calls.lock().await.push(action.to_owned());
        if action == "delete" && self.fail_delete {
            return Err("delete failed".into());
        }
        if let Some(release) = &self.release {
            release.notified().await;
        }
        Ok(RunnerObservation {
            state: if action == "delete" {
                VmState::Missing
            } else {
                VmState::Running
            },
            ..RunnerObservation::default()
        })
    }
}

fn config(name: &str) -> VmConfig {
    VmConfig {
        name: name.into(),
        cpus: 2,
        memory_gib: 4,
        disk_gib: 20,
        os: Default::default(),
        ssh_public_key: "ssh-ed25519 AAAA test".into(),
        recipe: self_host::custom_images::Recipe {
            name: "T3".into(),
            template_id: Some("t3-code".into()),
            dependencies: vec![self_host::custom_images::Dependency {
                tool: "node".into(),
                version: "22".into(),
                allow_builds: vec![],
                options: Default::default(),
            }],
            setup: vec![],
            build_checks: vec![],
            dockerfile: None,
        },
        command: "t3 serve --port 3000".into(),
        web_port: 3000,
    }
}

/// Integration tests link the library without `cfg(test)`, so the guard in
/// `paths` does not apply to them and the event log would land in the
/// Operator's real Platform State. Point it somewhere disposable first.
fn use_a_disposable_event_log() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("self-host-test-{}", std::process::id()));
        unsafe { std::env::set_var("SELF_HOST_ENVIRONMENTS_STATE_DIR", dir) };
    });
}

async fn app(runtime: FakeRuntime) -> (Router, FakeStateStore) {
    let (app, store, _) = app_with_zone(runtime).await;
    (app, store)
}

async fn app_with_zone(runtime: FakeRuntime) -> (Router, FakeStateStore, Arc<FakeZone>) {
    use_a_disposable_event_log();
    let store = FakeStateStore::new();
    store.store_state("api_key", KEY).await.unwrap();
    store.store_state("dns_suffix", "home.lan").await.unwrap();
    let zone = Arc::new(FakeZone::new());
    let app = build_app_with_vm_runtime(
        store.clone(),
        Arc::new(FakeDocker::new()),
        Arc::new(FakeRoutes::new()),
        Metrics::new(),
        Arc::new(runtime),
        zone.clone(),
    );
    (app, store, zone)
}

async fn request(
    app: &Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {KEY}"));
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    let request = builder
        .body(Body::from(
            body.map(|value| value.to_string()).unwrap_or_default(),
        ))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn inspection_persists_the_current_lan_lease_and_clears_an_absent_one() {
    let runtime = FakeRuntime::new();
    let network = runtime.network.clone();
    let (app, store) = app(runtime.clone()).await;
    let (_, created) = request(
        &app,
        Method::POST,
        "/virtual-machines",
        Some(json!({
            "request_id":"lan-1", "config":config("lan-machine")
        })),
    )
    .await;
    let uri = format!("/virtual-machines/{}", created["id"].as_str().unwrap());
    tokio::time::sleep(Duration::from_millis(20)).await;
    for address in [Some("192.168.1.41"), Some("192.168.1.42"), None] {
        *network.lock().await = (Some("02:11:22:33:44:55".into()), address.map(str::to_owned));
        let (status, current) = request(&app, Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(current["lan_address"], json!(address));
        assert_eq!(current["mac_address"], "02:11:22:33:44:55");
        let (restarted, _) = app_with_store(
            store.clone(),
            FakeRuntime {
                inspect_error: true,
                ..runtime.clone()
            },
        )
        .await;
        let (_, persisted) = request(&restarted, Method::GET, &uri, None).await;
        assert_eq!(persisted["lan_address"], json!(address));
        assert_eq!(persisted["mac_address"], "02:11:22:33:44:55");
    }
}

/// A machine's name is its own under the DNS Suffix, and what the Operator
/// copies reaches the machine by that name (ADR-0025). Lima reports loopback
/// forwards; the record says `foo.home.lan`.
#[tokio::test]
async fn a_machine_is_named_under_the_suffix_and_reached_by_that_name() {
    let (app, _) = app(FakeRuntime::new()).await;
    let (status, created) = request(
        &app,
        Method::POST,
        "/virtual-machines",
        Some(json!({"request_id":"named-1", "config":config("foo")})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    assert_eq!(created["hostname"], "foo.home.lan");
    let uri = format!("/virtual-machines/{}", created["id"].as_str().unwrap());
    tokio::time::sleep(Duration::from_millis(20)).await;
    let (_, current) = request(&app, Method::GET, &uri, None).await;
    assert_eq!(current["hostname"], "foo.home.lan");
    assert_eq!(current["web_url"], "http://foo.home.lan:3000");
    assert_eq!(current["ssh_command"], "ssh dev@foo.home.lan");
}

/// The machine's Record answers with its lease, moves when the lease does,
/// is absent while there is none, survives a restart, and goes with the
/// machine.
#[tokio::test]
async fn a_machine_record_follows_the_lease_and_goes_with_the_machine() {
    let runtime = FakeRuntime::new();
    let network = runtime.network.clone();
    let (app, store, zone) = app_with_zone(runtime).await;
    let (_, created) = request(
        &app,
        Method::POST,
        "/virtual-machines",
        Some(json!({"request_id":"lease-1", "config":config("foo")})),
    )
    .await;
    let id = created["id"].as_str().unwrap().to_owned();
    let uri = format!("/virtual-machines/{id}");
    tokio::time::sleep(Duration::from_millis(20)).await;

    for lease in [
        Some("192.168.1.41"),
        Some("192.168.1.42"),
        None,
        Some("192.168.1.41"),
    ] {
        *network.lock().await = (Some("02:11:22:33:44:55".into()), lease.map(str::to_owned));
        request(&app, Method::GET, &uri, None).await;
        assert_eq!(
            zone.answer("foo"),
            lease.map(|address| address.parse().unwrap()),
            "{lease:?}"
        );
        let (_, inventory) = request(&app, Method::GET, "/dns/records", None).await;
        let published: Vec<&Value> = inventory
            .as_array()
            .unwrap()
            .iter()
            .filter(|record| record["name"] == "foo")
            .collect();
        match lease {
            Some(address) => assert_eq!(
                published,
                vec![&json!({
                    "name": "foo", "type": "A", "value": address, "ttl": 60,
                    "owner": "virtual-machine", "virtual_machine_id": id
                })]
            ),
            None => assert!(published.is_empty()),
        }
    }

    // The Zone is memory; the machine's last lease is state, and answers
    // again before the first inspect after a restart.
    let restarted = FakeZone::new();
    self_host::dns_records::rebuild(&store, &restarted)
        .await
        .unwrap();
    assert_eq!(
        restarted.answer("foo"),
        Some("192.168.1.41".parse().unwrap())
    );

    let (status, _) = request(
        &app,
        Method::POST,
        &format!("{uri}/actions"),
        Some(json!({"action":"delete", "confirm_name":"foo"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let mut status = StatusCode::ACCEPTED;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        status = request(&app, Method::GET, &uri, None).await.0;
        if status == StatusCode::NOT_FOUND {
            break;
        }
    }
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(zone.answer("foo"), None);
    let (_, inventory) = request(&app, Method::GET, "/dns/records", None).await;
    assert!(
        inventory
            .as_array()
            .unwrap()
            .iter()
            .all(|record| record["name"] != "foo")
    );
}

/// One namespace: a machine cannot take a name a Record, `admin`, or an
/// Application already answers on, and the refusal names the holder. The
/// apex and a name that is not a DNS name are refused before anyone is asked.
#[tokio::test]
async fn a_machine_cannot_take_a_name_that_is_answered_already() {
    let (app, _) = app(FakeRuntime::new()).await;
    for name in ["nas", "admin"] {
        let (status, _) = request(
            &app,
            Method::POST,
            "/dns/records",
            Some(json!({"name": name, "type": "A", "value": "192.168.1.30"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }
    let (status, _) = request(
        &app,
        Method::POST,
        "/apps",
        Some(json!({"name": "blog", "image": "nginx:alpine", "aliases": ["news.home.lan"]})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    for (name, holder) in [
        ("nas", "Record 'nas/A'"),
        ("NAS.home.lan", "Record 'nas/A'"),
        ("admin", "Record 'admin/A'"),
        ("blog", "Application 'blog'"),
        ("news", "Application 'blog'"),
    ] {
        let (status, error) = request(
            &app,
            Method::POST,
            "/virtual-machines",
            Some(json!({"request_id": format!("take-{name}"), "config": config(name)})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{name}: {error}");
        let message = error["error"].as_str().unwrap();
        assert!(message.contains(holder), "{name}: {message}");
    }
    for (name, reason) in [("home.lan", "apex"), ("my box", "DNS name")] {
        let (status, error) = request(
            &app,
            Method::POST,
            "/virtual-machines",
            Some(json!({"request_id": format!("take-{name}"), "config": config(name)})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {error}");
        assert!(error["error"].as_str().unwrap().contains(reason), "{error}");
    }
    let (_, machines) = request(&app, Method::GET, "/virtual-machines", None).await;
    assert_eq!(machines, json!([]));
}

/// A machine made before it had a name is given one when the Platform reads
/// it back, so the Operator does not have to recreate it to reach it by name.
/// A name someone already answers on stays with them: the machine goes
/// without, rather than taking over a Record.
#[tokio::test]
async fn a_machine_from_before_names_is_given_its_own_on_load() {
    let store = FakeStateStore::new();
    store.store_state("api_key", KEY).await.unwrap();
    store.store_state("dns_suffix", "home.lan").await.unwrap();
    let legacy = |id: &str, name: &str| {
        json!({
            "id": id, "config": config(name), "applied_config": null,
            "state": "stopped", "service_ready": false, "operation": null,
            "log": "", "ssh_command": null, "tunnel_command": null, "web_url": null,
            "base_image": null, "installed_versions": null
        })
    };
    store
        .replace_records(
            "virtual-machine",
            &[
                ("env-old".into(), legacy("env-old", "Old-Box").to_string()),
                ("env-nas".into(), legacy("env-nas", "nas").to_string()),
            ],
        )
        .await
        .unwrap();
    store
        .replace_records(
            "dns-record",
            &[(
                "nas/A".into(),
                json!({"name": "nas", "type": "A", "value": "192.168.1.30", "ttl": 60, "owner": "operator"})
                    .to_string(),
            )],
        )
        .await
        .unwrap();
    let (app, _) = app_with_store(store.clone(), FakeRuntime::new()).await;
    let (status, current) = request(&app, Method::GET, "/virtual-machines/env-old", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(current["hostname"], "old-box.home.lan");
    assert!(
        store
            .list_records("virtual-machine")
            .await
            .unwrap()
            .join("")
            .contains("old-box.home.lan")
    );
    let (_, unnamed) = request(&app, Method::GET, "/virtual-machines/env-nas", None).await;
    assert_eq!(unnamed["hostname"], "");
    assert_eq!(unnamed["web_url"], "http://127.0.0.1:54321");
    let (_, inventory) = request(&app, Method::GET, "/dns/records", None).await;
    let nas: Vec<&Value> = inventory
        .as_array()
        .unwrap()
        .iter()
        .filter(|record| record["name"] == "nas")
        .collect();
    assert_eq!(nas.len(), 1);
    assert_eq!(nas[0]["owner"], "operator");
}

#[tokio::test]
async fn creation_is_idempotent_and_rejects_reused_request_ids_with_new_config() {
    let (app, _store) = app(FakeRuntime::new()).await;
    let first = json!({"request_id":"request-1", "config":config("alpha")});
    let (status, record) =
        request(&app, Method::POST, "/virtual-machines", Some(first.clone())).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (again, same) = request(&app, Method::POST, "/virtual-machines", Some(first)).await;
    assert_eq!(again, StatusCode::ACCEPTED);
    assert_eq!(record["id"], same["id"]);
    let changed = json!({"request_id":"request-1", "config":config("different")});
    let (conflict, _) = request(&app, Method::POST, "/virtual-machines", Some(changed)).await;
    assert_eq!(conflict, StatusCode::CONFLICT);
}

#[tokio::test]
async fn retrying_delete_requires_confirmation_again() {
    let (app, _store) = app(FakeRuntime {
        fail_delete: true,
        ..FakeRuntime::new()
    })
    .await;
    let (_, created) = request(
        &app,
        Method::POST,
        "/virtual-machines",
        Some(json!({"request_id":"delete-1", "config":config("alpha")})),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let id = created["id"].as_str().unwrap();
    let (_, _) = request(
        &app,
        Method::POST,
        &format!("/virtual-machines/{id}/actions"),
        Some(json!({"action":"delete", "confirm_name":"alpha"})),
    )
    .await;
    for _ in 0..20 {
        let (_, current) =
            request(&app, Method::GET, &format!("/virtual-machines/{id}"), None).await;
        if current["operation"]["status"] == "failed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (bad_confirmation, _) = request(
        &app,
        Method::POST,
        &format!("/virtual-machines/{id}/actions"),
        Some(json!({"action":"retry"})),
    )
    .await;
    assert_eq!(bad_confirmation, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_unknown_runner_never_starts_create() {
    let runtime = FakeRuntime::unknown();
    let calls = runtime.calls.clone();
    let (app, _store) = app(runtime).await;
    let (_, created) = request(
        &app,
        Method::POST,
        "/virtual-machines",
        Some(json!({"request_id":"unknown-1", "config":config("alpha")})),
    )
    .await;
    assert_eq!(created["operation"]["status"], "running");
    let path = format!("/virtual-machines/{}", created["id"].as_str().unwrap());
    let current = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, current) = request(&app, Method::GET, &path, None).await;
            assert_eq!(status, StatusCode::OK);
            if current["operation"]["status"] != "running" {
                break current;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the create operation should finish");
    assert!(calls.lock().await.is_empty());
    assert_eq!(current["state"], "unknown");
    assert_eq!(current["operation"]["status"], "failed");
}

#[tokio::test]
async fn saving_a_draft_keeps_the_last_applied_configuration() {
    let (app, _store) = app(FakeRuntime::new()).await;
    let (_, created) = request(
        &app,
        Method::POST,
        "/virtual-machines",
        Some(json!({"request_id":"draft-1", "config":config("alpha")})),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let id = created["id"].as_str().unwrap();
    let mut draft = config("alpha");
    draft.command = "t3 serve --port 4000".into();
    let (status, saved) = request(
        &app,
        Method::PUT,
        &format!("/virtual-machines/{id}"),
        Some(serde_json::to_value(draft).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["config"]["command"], "t3 serve --port 4000");
    assert_eq!(saved["applied_config"]["command"], "t3 serve --port 3000");
}

/// The OS is the disk, so a machine keeps the one it was created with. A
/// machine saved before the choice existed reads as the Ubuntu it runs.
#[tokio::test]
async fn a_machine_keeps_its_operating_system() {
    let (app, _store) = app(FakeRuntime::new()).await;
    let mut older = serde_json::to_value(config("alpha")).unwrap();
    older.as_object_mut().unwrap().remove("os");
    let (_, created) = request(
        &app,
        Method::POST,
        "/virtual-machines",
        Some(json!({"request_id":"os-1", "config":older})),
    )
    .await;
    assert_eq!(created["config"]["os"], "ubuntu-24.04");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let id = created["id"].as_str().unwrap();
    let mut other = config("alpha");
    other.os = self_host::environments::BaseOs::OracleLinux10;
    let (status, _) = request(
        &app,
        Method::PUT,
        &format!("/virtual-machines/{id}"),
        Some(serde_json::to_value(other).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn restart_marks_running_operation_interrupted_without_resuming_it() {
    let store = FakeStateStore::new();
    store.store_state("api_key", KEY).await.unwrap();
    let record = json!({
        "id":"env-recovered", "config":config("alpha"), "applied_config":null,
        "state":"missing", "service_ready":false,
        "operation":{"action":"create","status":"running","step":"creating","error":null},
        "log":"started", "ssh_command":null, "tunnel_command":null, "web_url":null,
        "base_image":null, "installed_versions":null
    });
    store
        .replace_records(
            "virtual-machine",
            &[("env-recovered".into(), record.to_string())],
        )
        .await
        .unwrap();
    let (app, _) = app_with_store(store.clone(), FakeRuntime::new()).await;
    let (status, current) =
        request(&app, Method::GET, "/virtual-machines/env-recovered", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(current["operation"]["status"], "interrupted");
    assert!(
        store
            .list_records("virtual-machine")
            .await
            .unwrap()
            .join("")
            .contains("interrupted")
    );
}

async fn app_with_store(store: FakeStateStore, runtime: FakeRuntime) -> (Router, FakeStateStore) {
    let app = build_app_with_vm_runtime(
        store.clone(),
        Arc::new(FakeDocker::new()),
        Arc::new(FakeRoutes::new()),
        Metrics::new(),
        Arc::new(runtime),
        Arc::new(FakeZone::new()),
    );
    (app, store)
}

#[derive(Clone)]
struct FailOnceStore {
    inner: FakeStateStore,
    fail_next: Arc<AtomicBool>,
}

#[async_trait]
impl StateStore for FailOnceStore {
    async fn initialize(&self) -> Result<(), StoreError> {
        self.inner.initialize().await
    }
    async fn is_initialized(&self) -> Result<bool, StoreError> {
        self.inner.is_initialized().await
    }
    async fn store_state(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.inner.store_state(key, value).await
    }
    async fn get_state(&self, key: &str) -> Result<Option<String>, StoreError> {
        self.inner.get_state(key).await
    }
    async fn insert_application(&self, value: &ApplicationRecord) -> Result<(), StoreError> {
        self.inner.insert_application(value).await
    }
    async fn set_application_outcome(
        &self,
        id: &str,
        status: &str,
        error: Option<self_host::error::ErrorReport>,
    ) -> Result<ApplicationRecord, StoreError> {
        self.inner.set_application_outcome(id, status, error).await
    }
    async fn get_application(&self, id: &str) -> Result<Option<ApplicationRecord>, StoreError> {
        self.inner.get_application(id).await
    }
    async fn find_application_by_name(
        &self,
        name: &str,
    ) -> Result<Option<ApplicationRecord>, StoreError> {
        self.inner.find_application_by_name(name).await
    }
    async fn list_applications(&self) -> Result<Vec<ApplicationRecord>, StoreError> {
        self.inner.list_applications().await
    }
    async fn delete_application(&self, id: &str) -> Result<(), StoreError> {
        self.inner.delete_application(id).await
    }
    async fn set_env(&self, id: &str, key: &str, value: &str) -> Result<(), StoreError> {
        self.inner.set_env(id, key, value).await
    }
    async fn get_env(&self, id: &str, key: &str) -> Result<Option<String>, StoreError> {
        self.inner.get_env(id, key).await
    }
    async fn get_all_env(&self, id: &str) -> Result<Vec<(String, String)>, StoreError> {
        self.inner.get_all_env(id).await
    }
    async fn unset_env(&self, id: &str, key: &str) -> Result<(), StoreError> {
        self.inner.unset_env(id, key).await
    }
    async fn list_api_keys(&self) -> Result<Vec<ApiKeyRecord>, StoreError> {
        self.inner.list_api_keys().await
    }
    async fn create_api_key(&self, key: &ApiKeyRecord) -> Result<(), StoreError> {
        self.inner.create_api_key(key).await
    }
    async fn revoke_api_key(&self, id: &str, at: &str) -> Result<(), StoreError> {
        self.inner.revoke_api_key(id, at).await
    }
    async fn touch_api_key(&self, id: &str, at: &str) -> Result<(), StoreError> {
        self.inner.touch_api_key(id, at).await
    }
    async fn list_records(&self, kind: &str) -> Result<Vec<String>, StoreError> {
        self.inner.list_records(kind).await
    }
    async fn get_record(&self, kind: &str, id: &str) -> Result<Option<String>, StoreError> {
        self.inner.get_record(kind, id).await
    }
    async fn put_record(&self, kind: &str, id: &str, body: &str) -> Result<(), StoreError> {
        self.inner.put_record(kind, id, body).await
    }
    async fn delete_record(&self, kind: &str, id: &str) -> Result<bool, StoreError> {
        self.inner.delete_record(kind, id).await
    }
    async fn replace_records(
        &self,
        kind: &str,
        items: &[(String, String)],
    ) -> Result<(), StoreError> {
        if kind == "virtual-machine" && self.fail_next.swap(false, Ordering::SeqCst) {
            return Err(StoreError::Io("test".into(), "injected failure".into()));
        }
        self.inner.replace_records(kind, items).await
    }
    async fn get_audit_event(&self, id: &str) -> Result<Option<String>, StoreError> {
        self.inner.get_audit_event(id).await
    }
    async fn put_audit_event(&self, row: &AuditRow) -> Result<(), StoreError> {
        self.inner.put_audit_event(row).await
    }
    async fn list_audit_events(&self) -> Result<Vec<String>, StoreError> {
        self.inner.list_audit_events().await
    }
    async fn prune_audit_events(&self, before: &str) -> Result<u64, StoreError> {
        self.inner.prune_audit_events(before).await
    }
}

#[tokio::test]
async fn completion_save_failure_is_persisted_as_failed_and_keeps_record() {
    let inner = FakeStateStore::new();
    inner.store_state("api_key", KEY).await.unwrap();
    inner.store_state("dns_suffix", "home.lan").await.unwrap();
    let fail_next = Arc::new(AtomicBool::new(false));
    let release = Arc::new(Notify::new());
    let runtime = FakeRuntime {
        inspect_error: false,
        unknown_state: false,
        fail_delete: false,
        calls: Arc::new(Mutex::new(Vec::new())),
        release: Some(release.clone()),
        ..FakeRuntime::new()
    };
    let calls = runtime.calls.clone();
    let store = FailOnceStore {
        inner: inner.clone(),
        fail_next: fail_next.clone(),
    };
    let app = build_app_with_vm_runtime(
        store,
        Arc::new(FakeDocker::new()),
        Arc::new(FakeRoutes::new()),
        Metrics::new(),
        Arc::new(runtime),
        Arc::new(FakeZone::new()),
    );
    let (_, created) = request(
        &app,
        Method::POST,
        "/virtual-machines",
        Some(json!({"request_id":"save-failure", "config":config("alpha")})),
    )
    .await;
    for _ in 0..50 {
        if !calls.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The runtime is done and the worker is about to save its result.
    fail_next.store(true, Ordering::SeqCst);
    release.notify_waiters();
    let mut current = Value::Null;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let (_, next) = request(
            &app,
            Method::GET,
            &format!("/virtual-machines/{}", created["id"].as_str().unwrap()),
            None,
        )
        .await;
        current = next;
        if current["operation"]["status"] == "failed" {
            break;
        }
    }
    assert_eq!(current["operation"]["status"], "failed");
    assert!(
        inner
            .list_records("virtual-machine")
            .await
            .unwrap()
            .join("")
            .contains("failed")
    );
}

/// The Operator asked to see the machine's own logs. The names are a fixed
/// pair, so anything else is a wrong address rather than an empty pane.
#[tokio::test]
async fn only_the_machines_own_logs_can_be_asked_for() {
    let (app, _) = app(FakeRuntime::new()).await;
    let (status, body) = request(
        &app,
        Method::POST,
        "/virtual-machines",
        Some(json!({"request_id":"one", "config":config("alpha")})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let id = body["id"].as_str().unwrap().to_owned();

    for source in ["boot", "provisioning"] {
        let (status, _) = request(
            &app,
            Method::GET,
            &format!("/virtual-machines/{id}/logs/{source}"),
            None,
        )
        .await;
        assert_ne!(status, StatusCode::NOT_FOUND, "{source} should be a log");
    }

    let (status, _) = request(
        &app,
        Method::GET,
        &format!("/virtual-machines/{id}/logs/../../etc/passwd"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = request(
        &app,
        Method::GET,
        &format!("/virtual-machines/{id}/logs/secrets"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A machine nobody created keeps no logs, and the Platform says that rather
/// than reaching for a hypervisor that has nothing to answer with.
#[tokio::test]
async fn a_machine_that_does_not_exist_has_no_logs() {
    let (app, _) = app(FakeRuntime::new()).await;

    let (status, _) = request(
        &app,
        Method::GET,
        "/virtual-machines/env-nothing/logs/boot",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, _) = request(
        &app,
        Method::GET,
        "/virtual-machines/env-nothing/events",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A machine needs a name and a size. A key, a recipe and a service are all
/// offers, and refusing them is how an Operator asks for a plain Ubuntu.
#[tokio::test]
async fn a_machine_can_be_created_with_nothing_but_a_name_and_a_size() {
    let (app, _) = app(FakeRuntime::new()).await;
    let bare = json!({
        "name": "plain",
        "cpus": 2,
        "memory_gib": 4,
        "disk_gib": 20,
        "ssh_public_key": "",
        "recipe": {"name": "", "dependencies": [], "build_checks": []},
        "command": "",
        "web_port": 0,
    });

    let (status, body) = request(
        &app,
        Method::POST,
        "/virtual-machines",
        Some(json!({"request_id": "bare", "config": bare})),
    )
    .await;

    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    // The recipe takes the machine's name, because a custom image needs one
    // and this is the same shape.
    assert_eq!(body["config"]["recipe"]["name"], "plain");
}

/// A service the Platform cannot reach is a configuration mistake, not a
/// machine without a service.
#[tokio::test]
async fn a_service_without_a_port_is_refused() {
    let (app, _) = app(FakeRuntime::new()).await;
    let mut broken = config("alpha");
    broken.command = "serve".into();
    broken.web_port = 0;

    let (status, _) = request(
        &app,
        Method::POST,
        "/virtual-machines",
        Some(json!({"request_id": "no-port", "config": broken})),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn audit_keeps_one_event_for_a_failed_vm_operation() {
    let (app, _) = app(FakeRuntime::unknown()).await;
    let (status, machine) = request(
        &app,
        Method::POST,
        "/virtual-machines",
        Some(json!({"request_id":"audit-vm", "config":config("audited-vm")})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let id = machine["id"].as_str().unwrap();
    let mut events = Value::Null;
    for _ in 0..100 {
        events = request(&app, Method::GET, "/events", None).await.1;
        if events
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["status"] == "failed")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let events = events.as_array().unwrap();
    assert_eq!(events.len(), 1);

    assert!(events.iter().any(|event| event["status"] == "failed"));
    assert!(events.iter().all(|event| event["action"] == "create"
        && event["subject"]["id"] == id
        && event["subject"]["name"] == "audited-vm"
        && event["apiName"] == "admin"));
}

#[tokio::test]
async fn audit_updates_the_same_event_from_pending_to_running_to_completed() {
    let release = Arc::new(Notify::new());
    let (app, _) = app(FakeRuntime {
        release: Some(release.clone()),
        ..FakeRuntime::new()
    })
    .await;
    let (status, created) = request(
        &app,
        Method::POST,
        "/virtual-machines",
        Some(json!({"request_id":"audit-transition", "config":config("transition-vm")})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (_, queued) = request(&app, Method::GET, "/events", None).await;
    assert_eq!(queued.as_array().unwrap().len(), 1);
    assert_eq!(queued[0]["id"], created["task_id"]);
    assert!(["pending", "running"].contains(&queued[0]["status"].as_str().unwrap()));
    assert!(queued[0]["finishedAt"].is_null());
    let mut started = Value::Null;
    for _ in 0..100 {
        started = request(&app, Method::GET, "/events", None).await.1;
        if started[0]["status"] == "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(started[0]["status"], "running");
    assert_eq!(started[0]["id"], queued[0]["id"]);
    assert!(started[0]["startedAt"].is_string());
    assert!(started[0]["finishedAt"].is_null());
    release.notify_one();
    let mut finished = Value::Null;
    for _ in 0..100 {
        finished = request(&app, Method::GET, "/events", None).await.1;
        if finished[0]["status"] == "completed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(finished.as_array().unwrap().len(), 1);
    assert_eq!(finished[0]["status"], "completed");
    assert_eq!(finished[0]["id"], started[0]["id"]);
    assert_eq!(finished[0]["startedAt"], started[0]["startedAt"]);
    assert!(finished[0]["finishedAt"].is_string());
    assert_eq!(finished[0]["updatedAt"], finished[0]["finishedAt"]);
    assert!(
        finished[0]["finishedAt"].as_str().unwrap() >= started[0]["startedAt"].as_str().unwrap()
    );
}

/// Two actions on one machine run one after the other, oldest first, while
/// another machine's work goes on beside them. Each has its own task, and the
/// queued one stays `pending` until the first is done.
#[tokio::test]
async fn actions_on_one_machine_queue_while_other_machines_run() {
    let release = Arc::new(Notify::new());
    let runtime = FakeRuntime {
        release: Some(release.clone()),
        ..FakeRuntime::new()
    };
    let calls = runtime.calls.clone();
    let (app, _) = app(runtime).await;
    let (status, alpha) = request(
        &app,
        Method::POST,
        "/virtual-machines",
        Some(json!({"request_id":"queue-alpha", "config":config("alpha")})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let alpha_id = alpha["id"].as_str().unwrap().to_owned();
    let create_alpha = alpha["task_id"].as_str().unwrap().to_owned();
    for _ in 0..100 {
        if calls.lock().await.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(*calls.lock().await, vec!["create"]);

    let (status, queued) = request(
        &app,
        Method::POST,
        &format!("/virtual-machines/{alpha_id}/actions"),
        Some(json!({"action":"stop"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let stop_alpha = queued["task_id"].as_str().unwrap().to_owned();
    assert_ne!(stop_alpha, create_alpha);
    // The record shows the operation executing, not the one waiting.
    assert_eq!(queued["operation"]["action"], "create");

    let (status, beta) = request(
        &app,
        Method::POST,
        "/virtual-machines",
        Some(json!({"request_id":"queue-beta", "config":config("beta")})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let create_beta = beta["task_id"].as_str().unwrap().to_owned();
    for _ in 0..100 {
        if calls.lock().await.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(*calls.lock().await, vec!["create", "create"]);
    let status_of = |events: &Value, id: &str| {
        events
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["id"] == id)
            .map(|event| event["status"].as_str().unwrap().to_owned())
            .unwrap()
    };
    let (_, events) = request(&app, Method::GET, "/events", None).await;
    assert_eq!(status_of(&events, &create_alpha), "running");
    assert_eq!(status_of(&events, &stop_alpha), "pending");
    assert_eq!(status_of(&events, &create_beta), "running");

    release.notify_one();
    release.notify_one();
    release.notify_one();
    let mut events = Value::Null;
    for _ in 0..200 {
        events = request(&app, Method::GET, "/events", None).await.1;
        if [&create_alpha, &stop_alpha, &create_beta]
            .iter()
            .all(|id| status_of(&events, id) == "completed")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(*calls.lock().await, vec!["create", "create", "stop"]);
    for id in [&create_alpha, &stop_alpha, &create_beta] {
        assert_eq!(status_of(&events, id), "completed", "{id}");
    }
    let (_, alpha) = request(
        &app,
        Method::GET,
        &format!("/virtual-machines/{alpha_id}"),
        None,
    )
    .await;
    assert_eq!(alpha["operation"]["action"], "stop");
    assert_eq!(alpha["operation"]["status"], "succeeded");
}
