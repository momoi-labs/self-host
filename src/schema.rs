//! The shape of `platform.db`, and how an older file reaches it.
//!
//! One migration takes a database from version `i` to `i + 1`, inside its own
//! transaction. The list is append-only: a shipped migration is never edited,
//! and a mistake gets a new one. A file that declares a newer version than
//! this binary knows is refused with the path and both numbers, never guessed
//! at. Most changes need no migration at all: a new optional field on a serde
//! struct reads old bodies with `#[serde(default)]`, and that is the default
//! choice. A migration is for a new table, column or index, a field old rows
//! carry under another name, or data computed once for existing rows.

use std::path::Path;

use rusqlite::{Connection, Transaction};

use crate::store::StoreError;

/// The version this binary writes and the highest it reads.
pub const CURRENT: u32 = 3;

enum Migration {
    Sql(fn(&Transaction) -> rusqlite::Result<()>),
    Store(fn(&Transaction, &Path) -> Result<(), StoreError>),
}

/// Index `i` upgrades a database at version `i` to version `i + 1`.
const MIGRATIONS: &[Migration] = &[
    Migration::Sql(v1_initial),
    Migration::Sql(v2_scoped_keys),
    Migration::Store(v3_serving_applications),
];

/// Brings `conn` to [`CURRENT`], one migration and one transaction at a time.
pub fn migrate(conn: &mut Connection, path: &Path) -> Result<(), StoreError> {
    let io = |e: rusqlite::Error| StoreError::Io(path.to_path_buf(), e.to_string());
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);
         INSERT INTO schema_version (version)
             SELECT 0 WHERE NOT EXISTS (SELECT 1 FROM schema_version);",
    )
    .map_err(io)?;
    let found = current_version(conn).map_err(io)?;
    check(path, found)?;
    for (index, step) in MIGRATIONS.iter().enumerate().skip(found as usize) {
        let target = (index + 1) as u32;
        let tx = conn.transaction().map_err(io)?;
        let result = match step {
            Migration::Sql(f) => {
                f(&tx).map_err(|e| StoreError::Io(path.to_path_buf(), e.to_string()))
            }
            Migration::Store(f) => f(&tx, path),
        };
        result.map_err(|e| match e {
            StoreError::Io(_, msg) => StoreError::Io(
                path.to_path_buf(),
                format!("schema migration to version {target} failed: {msg}"),
            ),
            other => other,
        })?;
        tx.execute("UPDATE schema_version SET version = ?1", [target])
            .map_err(io)?;
        tx.commit().map_err(io)?;
    }
    Ok(())
}

/// Refuses a database written by a newer Platform. A reader that cannot
/// migrate calls this on its own.
pub fn check(path: &Path, found: u32) -> Result<(), StoreError> {
    if found > CURRENT {
        return Err(StoreError::UnsupportedVersion {
            path: path.to_path_buf(),
            found,
            supported: CURRENT,
        });
    }
    Ok(())
}

pub fn current_version(conn: &Connection) -> rusqlite::Result<u32> {
    conn.query_row("SELECT version FROM schema_version", [], |row| row.get(0))
}

fn v1_initial(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE settings (
             key   TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );
         CREATE TABLE api_keys (
             id         TEXT PRIMARY KEY,
             label      TEXT NOT NULL,
             created_at TEXT NOT NULL
         );
         CREATE TABLE records (
             kind       TEXT NOT NULL,
             id         TEXT NOT NULL,
             body       TEXT NOT NULL CHECK (json_valid(body)),
             updated_at TEXT NOT NULL,
             PRIMARY KEY (kind, id)
         );
         CREATE TABLE audit_events (
             id           TEXT PRIMARY KEY,
             status       TEXT NOT NULL,
             subject_kind TEXT NOT NULL,
             subject_id   TEXT NOT NULL,
             occurred_at  TEXT NOT NULL,
             updated_at   TEXT NOT NULL,
             body         TEXT NOT NULL CHECK (json_valid(body))
         );
         CREATE INDEX audit_events_updated_at ON audit_events (updated_at);",
    )
}

fn v2_scoped_keys(tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute_batch(
        "ALTER TABLE api_keys ADD COLUMN kind TEXT NOT NULL DEFAULT 'human';
         ALTER TABLE api_keys ADD COLUMN scopes TEXT CHECK (scopes IS NULL OR json_valid(scopes));
         ALTER TABLE api_keys ADD COLUMN expires_at TEXT;
         ALTER TABLE api_keys ADD COLUMN node_id TEXT;
         ALTER TABLE api_keys ADD COLUMN last_used_at TEXT;
         ALTER TABLE api_keys ADD COLUMN revoked_at TEXT;",
    )
}

fn v3_serving_applications(tx: &Transaction, db_path: &Path) -> Result<(), StoreError> {
    let io = |e: rusqlite::Error| StoreError::Io(db_path.to_path_buf(), e.to_string());
    let rows: Vec<(String, String, String)> = {
        let mut statement = tx
            .prepare(
                "SELECT id, body, updated_at FROM records
                 WHERE kind = ?1
                   AND id NOT IN (SELECT id FROM records WHERE kind = ?2)",
            )
            .map_err(io)?;
        let iter = statement
            .query_map(
                [
                    crate::file_store::APPLICATION_KIND,
                    crate::postgres::DATABASE_KIND,
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .map_err(io)?;
        iter.collect::<rusqlite::Result<Vec<_>>>().map_err(io)?
    };
    for (id, raw, updated_at) in rows {
        let record = match crate::file_store::serving_record_from_row(db_path, &raw) {
            Ok(Some(record)) => record,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!("skipping serving record migration for Application {id}: {error}");
                continue;
            }
        };
        let json = serde_json::to_string(&record).map_err(|e| {
            StoreError::Serialize(format!("serving Application {}: {e}", record.id))
        })?;
        tx.execute(
            "INSERT OR IGNORE INTO records (kind, id, body, updated_at) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![crate::apps::SERVING_KIND, record.id, json, updated_at],
        )
        .map_err(io)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_database_reaches_the_current_version() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, Path::new("memory")).unwrap();
        assert_eq!(current_version(&conn).unwrap(), CURRENT);
        // Running again is a no-op.
        migrate(&mut conn, Path::new("memory")).unwrap();
        assert_eq!(current_version(&conn).unwrap(), CURRENT);
    }

    #[test]
    fn a_newer_database_is_refused_rather_than_guessed_at() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, Path::new("memory")).unwrap();
        conn.execute("UPDATE schema_version SET version = ?1", [CURRENT + 1])
            .unwrap();
        let error = migrate(&mut conn, Path::new("memory")).unwrap_err();
        assert!(
            matches!(error, StoreError::UnsupportedVersion { found, supported, .. }
                if found == CURRENT + 1 && supported == CURRENT),
            "{error}"
        );
    }

    #[tokio::test]
    async fn v3_migration_seeds_running_container_applications_once() {
        use crate::{
            apps,
            docker::FakeDocker,
            error::ErrorReport,
            file_store::{DB_FILE, FileStateStore},
            routes::{FakeRoutes, RouteStore},
            store::{
                ApplicationRecord, ExternalDefinition, NativeDefinition, NetworkPolicy,
                Publication, Runtime, StateStore, VariableDelivery,
            },
        };
        use serde_json::json;

        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let root = std::env::temp_dir().join(format!(
            "sf-v3-migration-test-{:032x}",
            rand::random::<u128>()
        ));
        let _cleanup = Cleanup(root.clone());
        let mut docker = FakeDocker::new();
        let initial_routes = FakeRoutes::new();
        let compose_yaml = "services:\n  web: {image: web:v1}\n  db: {image: db:v1}\n";

        let (
            running_img,
            running_compose,
            running_git,
            running_with_error,
            pending_app,
            stopped_app,
            stopped_with_error,
            failed_app,
            native_app,
            external_app,
        ) = {
            let store = FileStateStore::open(root.clone()).unwrap();
            store
                .store_state("dns_suffix", "example.invalid")
                .await
                .unwrap();
            store
                .store_state("deployment_health_timeout_seconds", "1")
                .await
                .unwrap();

            let pending = apps::prepare_deploy_from_image(
                &store,
                "img-run",
                "blog:v1",
                None,
                Default::default(),
            )
            .await
            .unwrap();
            let running_img = apps::finish_deploy(&store, &docker, &initial_routes, pending)
                .await
                .unwrap();

            let pending = apps::prepare_deploy_from_compose(
                &store,
                "cmp-run",
                compose_yaml,
                Some("web"),
                Some(80),
                Default::default(),
            )
            .await
            .unwrap();
            let running_compose = apps::finish_deploy(&store, &docker, &initial_routes, pending)
                .await
                .unwrap();
            store
                .set_env(&running_compose.id, "SECRET", "top-secret")
                .await
                .unwrap();

            let pending = apps::prepare_deploy_from_image(
                &store,
                "err-run",
                "errored:v1",
                None,
                Default::default(),
            )
            .await
            .unwrap();
            let running_with_error = apps::finish_deploy(&store, &docker, &initial_routes, pending)
                .await
                .unwrap();
            store
                .set_application_outcome(
                    &running_with_error.id,
                    apps::STATUS_RUNNING,
                    Some(ErrorReport::plain("previous failure")),
                )
                .await
                .unwrap();

            let make_row = |id: &str, name: &str, source: &str, status: &str| ApplicationRecord {
                id: id.into(),
                name: name.into(),
                hostname: format!("{name}.example.invalid"),
                aliases: Vec::new(),
                image: format!("{name}:v1"),
                status: status.into(),
                source: source.into(),
                git: None,
                git_build: None,
                last_error: None,
                compose: None,
                web_service: None,
                web_port: None,
                web_target_port: None,
                development: None,
                runtime: Runtime::Container,
                publication: Publication::Web,
                variable_delivery: VariableDelivery::Broadcast,
                route_rules: Vec::new(),
                redirects: Vec::new(),
                rewrite_host: None,
                network_policy: NetworkPolicy::Shared,
            };

            let mut running_git = make_row(
                "gitrun000001",
                "git-run",
                apps::SOURCE_GIT,
                apps::STATUS_RUNNING,
            );
            running_git.git = Some(
                serde_json::from_value(json!({
                    "repository": "https://code.example.invalid/fixture.git",
                    "git_ref": "main"
                }))
                .unwrap(),
            );
            store.insert_application(&running_git).await.unwrap();

            let pending_app = make_row(
                "pend00000001",
                "pend-app",
                apps::SOURCE_IMAGE,
                apps::STATUS_PENDING,
            );
            store.insert_application(&pending_app).await.unwrap();

            let stopped_app = make_row(
                "stop00000001",
                "stop-app",
                apps::SOURCE_IMAGE,
                apps::STATUS_STOPPED,
            );
            store.insert_application(&stopped_app).await.unwrap();

            let mut stopped_with_error = make_row(
                "stop00000002",
                "stop-err",
                apps::SOURCE_IMAGE,
                apps::STATUS_STOPPED,
            );
            stopped_with_error.last_error = Some(ErrorReport::plain("stopped after error"));
            store.insert_application(&stopped_with_error).await.unwrap();

            let mut failed_app = make_row(
                "fail00000001",
                "fail-app",
                apps::SOURCE_IMAGE,
                apps::STATUS_FAILED,
            );
            failed_app.last_error = Some(ErrorReport::plain("failed deploy"));
            store.insert_application(&failed_app).await.unwrap();

            let mut native_app = make_row(
                "nat000000001",
                "nat-app",
                apps::SOURCE_NATIVE,
                apps::STATUS_RUNNING,
            );
            native_app.image.clear();
            native_app.runtime = Runtime::Native(NativeDefinition {
                account: "demo".into(),
                command: vec!["/bin/true".into()],
                build: Vec::new(),
                worker: None,
                working_dir: None,
                port: Some(8080),
                replicas: 1,
                limits: Default::default(),
                recipe: Default::default(),
            });
            store.insert_application(&native_app).await.unwrap();

            let mut external_app = make_row(
                "ext000000001",
                "ext-app",
                apps::SOURCE_EXTERNAL,
                apps::STATUS_RUNNING,
            );
            external_app.image.clear();
            external_app.runtime = Runtime::External(ExternalDefinition {
                upstream: "https://upstream.example.invalid".into(),
                pin: None,
            });
            store.insert_application(&external_app).await.unwrap();

            (
                running_img,
                running_compose,
                running_git,
                running_with_error,
                pending_app,
                stopped_app,
                stopped_with_error,
                failed_app,
                native_app,
                external_app,
            )
        };

        {
            let conn = Connection::open(root.join(DB_FILE)).unwrap();
            conn.execute("DELETE FROM records WHERE kind = 'serving-application'", [])
                .unwrap();
            conn.execute("UPDATE schema_version SET version = 2", [])
                .unwrap();
        }

        let store = FileStateStore::open(root.clone()).unwrap();
        {
            let conn = Connection::open(root.join(DB_FILE)).unwrap();
            assert_eq!(current_version(&conn).unwrap(), 3);
        }

        let img_serving = store
            .get_record("serving-application", &running_img.id)
            .await
            .unwrap()
            .expect("running image app should have a serving record");
        let parsed_img: ApplicationRecord = serde_json::from_str(&img_serving).unwrap();
        assert_eq!(parsed_img.image, "blog:v1");
        assert_eq!(parsed_img.status, apps::STATUS_RUNNING);
        assert!(parsed_img.last_error.is_none());

        let cmp_serving = store
            .get_record("serving-application", &running_compose.id)
            .await
            .unwrap()
            .expect("running compose app should have a serving record");
        assert!(!cmp_serving.contains("top-secret"));
        let parsed_cmp: ApplicationRecord = serde_json::from_str(&cmp_serving).unwrap();
        assert_eq!(parsed_cmp.compose.as_deref(), Some(compose_yaml));
        assert_eq!(parsed_cmp.web_service.as_deref(), Some("web"));
        assert_eq!(parsed_cmp.status, apps::STATUS_RUNNING);
        assert!(parsed_cmp.last_error.is_none());

        let git_serving = store
            .get_record("serving-application", &running_git.id)
            .await
            .unwrap()
            .expect("running git container app should have a serving record");
        let parsed_git: ApplicationRecord = serde_json::from_str(&git_serving).unwrap();
        assert_eq!(parsed_git.source, apps::SOURCE_GIT);

        let stopped_serving = store
            .get_record("serving-application", &stopped_app.id)
            .await
            .unwrap()
            .expect("stopped container app without last_error should have a serving record");
        let parsed_stopped: ApplicationRecord = serde_json::from_str(&stopped_serving).unwrap();
        assert_eq!(parsed_stopped.image, "stop-app:v1");
        assert_eq!(parsed_stopped.status, apps::STATUS_STOPPED);
        assert!(parsed_stopped.last_error.is_none());

        for skipped in [
            &running_with_error.id,
            &pending_app.id,
            &stopped_with_error.id,
            &failed_app.id,
            &native_app.id,
            &external_app.id,
        ] {
            assert!(
                store
                    .get_record("serving-application", skipped)
                    .await
                    .unwrap()
                    .is_none(),
                "unexpected serving record for {skipped}"
            );
        }

        let routes = FakeRoutes::new();
        apps::reconcile(&store, &docker, &routes).await.unwrap();
        assert!(routes.is_published(&running_img.id));
        assert!(routes.is_published(&running_compose.id));
        assert!(routes.is_published(&running_with_error.id));

        docker.pull_failure = Some("manifest unknown".into());

        let err = apps::update_application(
            &store,
            &docker,
            &routes,
            &running_img.id,
            apps::ApplicationUpdate {
                image: Some("blog:missing".into()),
                pull: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            ErrorReport::new(&err)
                .to_string()
                .contains("manifest unknown")
        );
        let saved_img = apps::get_application(&store, &running_img.id)
            .await
            .unwrap();
        assert_eq!(saved_img.status, apps::STATUS_RUNNING);
        assert!(saved_img.last_error.is_some());
        assert!(routes.is_published(&running_img.id));

        let err = apps::update_application(
            &store,
            &docker,
            &routes,
            &running_compose.id,
            apps::ApplicationUpdate {
                compose: Some(
                    "services:\n  web: {image: web:missing}\n  db: {image: db:v1}\n".into(),
                ),
                pull: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            ErrorReport::new(&err)
                .to_string()
                .contains("manifest unknown")
        );
        let saved_cmp = apps::get_application(&store, &running_compose.id)
            .await
            .unwrap();
        assert_eq!(saved_cmp.status, apps::STATUS_RUNNING);
        assert!(saved_cmp.last_error.is_some());
        assert!(routes.is_published(&running_compose.id));

        let err = apps::update_application(
            &store,
            &docker,
            &routes,
            &running_with_error.id,
            apps::ApplicationUpdate {
                image: Some("errored:missing".into()),
                pull: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            ErrorReport::new(&err)
                .to_string()
                .contains("manifest unknown")
        );
        let saved_err = apps::get_application(&store, &running_with_error.id)
            .await
            .unwrap();
        assert_eq!(saved_err.status, apps::STATUS_FAILED);
        assert!(!routes.is_published(&running_with_error.id));

        apps::clear_serving(&store, &running_git.id).await.unwrap();
        drop(store);
        let reopened = FileStateStore::open(root).unwrap();
        assert!(
            reopened
                .get_record("serving-application", &running_git.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn v3_migration_stopped_app_start_and_failed_pull() {
        use crate::{
            apps,
            docker::FakeDocker,
            error::ErrorReport,
            file_store::{DB_FILE, FileStateStore},
            routes::{FakeRoutes, RouteStore},
            store::StateStore,
        };

        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let root = std::env::temp_dir().join(format!(
            "sf-v3-stopped-test-{:032x}",
            rand::random::<u128>()
        ));
        let _cleanup = Cleanup(root.clone());
        let mut docker = FakeDocker::new();
        let initial_routes = FakeRoutes::new();

        let id = {
            let store = FileStateStore::open(root.clone()).unwrap();
            store
                .store_state("dns_suffix", "example.invalid")
                .await
                .unwrap();
            store
                .store_state("deployment_health_timeout_seconds", "1")
                .await
                .unwrap();
            let pending = apps::prepare_deploy_from_image(
                &store,
                "blog",
                "blog:v1",
                None,
                Default::default(),
            )
            .await
            .unwrap();
            let app = apps::finish_deploy(&store, &docker, &initial_routes, pending)
                .await
                .unwrap();
            apps::stop_application(&store, &docker, &initial_routes, &app.id)
                .await
                .unwrap();
            app.id
        };

        {
            let conn = Connection::open(root.join(DB_FILE)).unwrap();
            conn.execute("DELETE FROM records WHERE kind = 'serving-application'", [])
                .unwrap();
            conn.execute("UPDATE schema_version SET version = 2", [])
                .unwrap();
        }

        let store = FileStateStore::open(root).unwrap();
        assert!(
            store
                .get_record("serving-application", &id)
                .await
                .unwrap()
                .is_some()
        );
        let routes = FakeRoutes::new();
        apps::reconcile(&store, &docker, &routes).await.unwrap();
        assert!(!routes.is_published(&id));
        apps::start_application(&store, &docker, &routes, &id)
            .await
            .unwrap();
        assert!(routes.is_published(&id));
        docker.pull_failure = Some("manifest unknown".into());
        let err = apps::update_application(
            &store,
            &docker,
            &routes,
            &id,
            apps::ApplicationUpdate {
                image: Some("blog:missing".into()),
                pull: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            ErrorReport::new(&err)
                .to_string()
                .contains("manifest unknown")
        );
        let saved = apps::get_application(&store, &id).await.unwrap();
        assert_eq!(saved.status, apps::STATUS_RUNNING);
        assert!(saved.last_error.is_some());
        assert!(routes.is_published(&id));
    }

    #[tokio::test]
    async fn v3_migration_skips_unreadable_compose_row_and_seeds_good_row() {
        use crate::{
            apps,
            docker::FakeDocker,
            file_store::{DB_FILE, FileStateStore},
            routes::FakeRoutes,
            store::StateStore,
        };

        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let root = std::env::temp_dir().join(format!(
            "sf-v3-unreadable-test-{:032x}",
            rand::random::<u128>()
        ));
        let _cleanup = Cleanup(root.clone());
        let docker = FakeDocker::new();
        let routes = FakeRoutes::new();

        let (broken_id, good_id, pg_id) = {
            let store = FileStateStore::open(root.clone()).unwrap();
            store
                .store_state("dns_suffix", "example.invalid")
                .await
                .unwrap();
            store
                .store_state("deployment_health_timeout_seconds", "1")
                .await
                .unwrap();
            let broken = apps::prepare_deploy_from_compose(
                &store,
                "broken",
                "services:\n  web: {image: web:v1}\n",
                Some("web"),
                Some(80),
                Default::default(),
            )
            .await
            .unwrap();
            let broken = apps::finish_deploy(&store, &docker, &routes, broken)
                .await
                .unwrap();
            let good = apps::prepare_deploy_from_image(
                &store,
                "good",
                "good:v1",
                None,
                Default::default(),
            )
            .await
            .unwrap();
            let good = apps::finish_deploy(&store, &docker, &routes, good)
                .await
                .unwrap();
            let pg = apps::prepare_deploy_from_compose(
                &store,
                "pgmain",
                &crate::postgres::template(17).unwrap(),
                None,
                None,
                apps::DeployOptions {
                    publication: Some(crate::store::Publication::Unpublished),
                    variable_delivery: Some(crate::store::VariableDelivery::Referenced),
                    network_policy: Some(crate::store::NetworkPolicy::private()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let pg_id = pg.record.id.clone();
            store
                .set_env(&pg_id, "SF_POSTGRES_PASSWORD", "secret")
                .await
                .unwrap();
            crate::postgres::DATABASES
                .upsert(
                    &store,
                    &crate::postgres::Database {
                        application_id: pg_id.clone(),
                        major: 17,
                        volume: format!("{}_data", apps::project_name_for(&pg_id)),
                        native_port: None,
                        custom_image: None,
                    },
                )
                .await
                .unwrap();
            store
                .set_application_outcome(&pg_id, apps::STATUS_RUNNING, None)
                .await
                .unwrap();
            (broken.id, good.id, pg_id)
        };

        std::fs::remove_dir_all(root.join("applications").join(&broken_id)).unwrap();
        {
            let conn = Connection::open(root.join(DB_FILE)).unwrap();
            conn.execute("DELETE FROM records WHERE kind = 'serving-application'", [])
                .unwrap();
            conn.execute("UPDATE schema_version SET version = 2", [])
                .unwrap();
        }

        let store = FileStateStore::open(root).unwrap();
        assert!(
            store
                .get_record("serving-application", &good_id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .get_record("serving-application", &broken_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_record("serving-application", &pg_id)
                .await
                .unwrap()
                .is_none()
        );
    }
}
