use super::tests::{
    assert_failed_unrouted, assert_running_services, call, deploy_blog, fail_pull, finished,
    image_update, setup,
};
use super::*;
use crate::docker::FakeDocker;
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn case_q_failed_variables_change_on_compose_keeps_serving_on_failed_pull() {
    let (_, state, mut docker) = setup().await;
    let id = deploy_blog(
        &state,
        &docker,
        "services:\n  web:\n    image: web:${TAG:-good}\n",
    )
    .await;
    let web = format!("sf-app-{id}-web");
    let before = docker.container_state(&web).await.unwrap().unwrap();
    docker.compose_failure = Some("manifest unknown".into());
    apps::change_env(&state.store, &docker, &id, "TAG", Some("missing"))
        .await
        .unwrap_err();
    docker.compose_failure = None;
    docker.pull_failure = Some("manifest unknown".into());
    fail_pull(
        &state,
        &docker,
        &id,
        apps::ApplicationUpdate {
            compose: Some("services:\n  web:\n    image: web:missing\n".into()),
            pull: true,
            ..Default::default()
        },
    )
    .await;
    let after = docker.container_state(&web).await.unwrap().unwrap();
    assert_eq!((after.id, after.started_at), (before.id, before.started_at));
    assert_running_services(&state, &id, &["web"]).await;
}

#[tokio::test]
async fn case_q_failed_variables_change_on_git_keeps_serving_on_failed_checkout() {
    let (api, state, mut docker) = setup().await;
    let id = deploy_blog(
        &state,
        &docker,
        "services:\n  web:\n    image: web:${TAG:-good}\n",
    )
    .await;
    let mut release = apps::get_application(&state.store, &id).await.unwrap();
    release.source = apps::SOURCE_GIT.into();
    release.git = Some(
        serde_json::from_value(
            json!({"repository":"https://code.example.invalid/fixture.git", "git_ref":"main"}),
        )
        .unwrap(),
    );
    state.store.insert_application(&release).await.unwrap();
    docker.compose_failure = Some("manifest unknown".into());
    apps::change_env(&state.store, &docker, &id, "TAG", Some("missing"))
        .await
        .unwrap_err();
    docker.compose_failure = None;
    let path = format!("/apps/id/{id}");
    let (status, update) = call(
        &api,
        "PUT",
        &path,
        json!({
            "git":{"repository":"https://code.example.invalid/fixture.git", "git_ref":"next", "credential_id":"missing"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let task = finished(&state.store, update["task_id"].as_str().unwrap()).await;
    assert_eq!(task.status, "failed");
    assert_running_services(&state, &id, &["web"]).await;
}

#[tokio::test]
async fn case_q_failed_variables_change_after_container_replacement_fails_next_deploy() {
    let (_, state, docker) = setup().await;
    let id = deploy_blog(
        &state,
        &docker,
        "services:\n  web:\n    image: web:${TAG:-good}\n  db:\n    image: db:v1\n",
    )
    .await;
    let web = format!("sf-app-{id}-web");
    let pause = Arc::new(crate::docker::FakeImageLookupPause::default());
    let mut replacing_docker = FakeDocker {
        compose_up_pause: Some(pause.clone()),
        compose_failure: Some("bind source path does not exist".into()),
        ..docker.clone()
    };
    let store = state.store.clone();
    let app_id = id.clone();
    let env_docker = replacing_docker.clone();
    let change = tokio::spawn(async move {
        apps::change_env(&store, &env_docker, &app_id, "TAG", Some("next")).await
    });
    tokio::time::timeout(Duration::from_secs(1), pause.entered.notified())
        .await
        .unwrap();
    *docker.instances.lock().unwrap().get_mut(&web).unwrap() += 1;
    pause.release.notify_one();
    change.await.unwrap().unwrap_err();
    assert!(
        state
            .store
            .get_record(apps::SERVING_KIND, &id)
            .await
            .unwrap()
            .is_none()
    );
    replacing_docker.compose_up_pause = None;
    replacing_docker.compose_failure = None;
    replacing_docker.pull_failure = Some("manifest unknown".into());
    fail_pull(
        &state,
        &replacing_docker,
        &id,
        apps::ApplicationUpdate {
            compose: Some(
                "services:\n  web:\n    image: web:missing\n  db:\n    image: db:v1\n".into(),
            ),
            pull: true,
            ..Default::default()
        },
    )
    .await;
    assert_failed_unrouted(&state, &id).await;
}

#[tokio::test]
async fn case_r_unpublished_starting_timeout_image_stays_failed_on_failed_pull() {
    let (_, state, mut docker) = setup().await;
    let pending = apps::prepare_deploy_from_image(
        &state.store,
        "worker",
        "worker:v1",
        None,
        apps::DeployOptions {
            publication: Some(crate::store::Publication::Unpublished),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let id = pending.record.id.clone();
    docker
        .health
        .lock()
        .unwrap()
        .insert(apps::container_name_for(&id), "starting".into());
    apps::finish_deploy(&state.store, &docker, state.routes.as_ref(), pending)
        .await
        .unwrap_err();
    assert_eq!(
        apps::get_application(&state.store, &id)
            .await
            .unwrap()
            .status,
        apps::STATUS_FAILED
    );
    docker.pull_failure = Some("manifest unknown".into());
    fail_pull(&state, &docker, &id, image_update("worker:missing")).await;
    let saved = apps::get_application(&state.store, &id).await.unwrap();
    assert_eq!(saved.status, apps::STATUS_FAILED);
    assert!(saved.last_error.is_some());
}

#[tokio::test]
async fn case_r_unpublished_starting_timeout_compose_stays_failed_on_failed_pull() {
    let (_, state, mut docker) = setup().await;
    let pending = apps::prepare_deploy_from_compose(
        &state.store,
        "worker-stack",
        "services:\n  worker: {image: worker:v1}\n",
        None,
        None,
        apps::DeployOptions {
            publication: Some(crate::store::Publication::Unpublished),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let id = pending.record.id.clone();
    docker
        .health
        .lock()
        .unwrap()
        .insert(format!("sf-app-{id}-worker"), "starting".into());
    apps::finish_deploy(&state.store, &docker, state.routes.as_ref(), pending)
        .await
        .unwrap_err();
    assert_eq!(
        apps::get_application(&state.store, &id)
            .await
            .unwrap()
            .status,
        apps::STATUS_FAILED
    );
    docker.pull_failure = Some("manifest unknown".into());
    fail_pull(
        &state,
        &docker,
        &id,
        apps::ApplicationUpdate {
            compose: Some("services:\n  worker: {image: worker:missing}\n".into()),
            pull: true,
            ..Default::default()
        },
    )
    .await;
    let saved = apps::get_application(&state.store, &id).await.unwrap();
    assert_eq!(saved.status, apps::STATUS_FAILED);
    assert!(saved.last_error.is_some());
}

#[tokio::test]
async fn case_r_unpublished_interrupted_deploy_and_recover_stays_failed_on_failed_pull() {
    let (_, state, mut docker) = setup().await;
    let pending = apps::prepare_deploy_from_image(
        &state.store,
        "interrupted-worker",
        "worker:v1",
        None,
        apps::DeployOptions {
            publication: Some(crate::store::Publication::Unpublished),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let id = pending.record.id.clone();
    let container = apps::container_name_for(&id);
    docker
        .health
        .lock()
        .unwrap()
        .insert(container.clone(), "starting".into());
    let store = state.store.clone();
    let run_docker = docker.clone();
    let routes = state.routes.clone();
    let deploy = tokio::spawn(async move {
        apps::finish_deploy(&store, &run_docker, routes.as_ref(), pending).await
    });
    for _ in 0..100 {
        if docker.container_state(&container).await.unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(docker.container_state(&container).await.unwrap().is_some());
    deploy.abort();
    let _ = deploy.await;
    crate::deployments::recover(&state.store).await.unwrap();
    assert_eq!(
        apps::get_application(&state.store, &id)
            .await
            .unwrap()
            .status,
        apps::STATUS_FAILED
    );
    docker.health.lock().unwrap().clear();
    docker.pull_failure = Some("manifest unknown".into());
    fail_pull(&state, &docker, &id, image_update("worker:missing")).await;
    let saved = apps::get_application(&state.store, &id).await.unwrap();
    assert_eq!(saved.status, apps::STATUS_FAILED);
    assert!(saved.last_error.is_some());
}

#[tokio::test]
async fn case_r_failed_managed_postgres_start_failure_before_docker_stays_failed() {
    let (_, state, docker) = setup().await;
    let pending = apps::prepare_deploy_from_compose(
        &state.store,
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
    let id = pending.record.id.clone();
    state
        .store
        .set_env(&id, "SF_POSTGRES_PASSWORD", "secret")
        .await
        .unwrap();
    crate::postgres::DATABASES
        .upsert(
            &state.store,
            &crate::postgres::Database {
                application_id: id.clone(),
                major: 17,
                volume: format!("{}_data", apps::project_name_for(&id)),
                native_port: None,
                custom_image: None,
            },
        )
        .await
        .unwrap();
    apps::finish_deploy(&state.store, &docker, state.routes.as_ref(), pending)
        .await
        .unwrap();
    state
        .store
        .set_application_outcome(
            &id,
            apps::STATUS_FAILED,
            Some(ErrorReport::plain("postgres did not become ready")),
        )
        .await
        .unwrap();
    state
        .store
        .unset_env(&id, "SF_POSTGRES_PASSWORD")
        .await
        .unwrap();
    apps::start_application(&state.store, &docker, state.routes.as_ref(), &id)
        .await
        .unwrap_err();
    let saved = apps::get_application(&state.store, &id).await.unwrap();
    assert_eq!(saved.status, apps::STATUS_FAILED);
    assert!(saved.last_error.is_some());
}

#[tokio::test]
async fn case_r_healthy_unpublished_stays_running_across_two_failed_pulls() {
    let (_, state, mut docker) = setup().await;
    let pending = apps::prepare_deploy_from_image(
        &state.store,
        "healthy-worker",
        "worker:v1",
        None,
        apps::DeployOptions {
            publication: Some(crate::store::Publication::Unpublished),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let id = apps::finish_deploy(&state.store, &docker, state.routes.as_ref(), pending)
        .await
        .unwrap()
        .id;
    let before = docker
        .container_state(&apps::container_name_for(&id))
        .await
        .unwrap()
        .unwrap();
    docker.pull_failure = Some("manifest unknown".into());
    for tag in ["worker:missing1", "worker:missing2"] {
        fail_pull(&state, &docker, &id, image_update(tag)).await;
        let saved = apps::get_application(&state.store, &id).await.unwrap();
        assert_eq!(saved.status, apps::STATUS_RUNNING);
        assert!(saved.last_error.is_some());
        let after = docker
            .container_state(&apps::container_name_for(&id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (after.id, after.started_at),
            (before.id.clone(), before.started_at.clone())
        );
    }
}
