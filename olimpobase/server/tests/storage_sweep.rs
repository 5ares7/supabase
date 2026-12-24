//! The orphan collector against a real Postgres. A binary of its own, because
//! it watches for blocked backends; owns `ob_test_storage_sweep`.

mod client;
mod common;

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use axum::{
    body::Body,
    http::{Method, StatusCode},
};
use client::{json as call, key, request, send};
use olimpobase::{AppState, storage::collect_orphans};
use serde_json::{Value, json};
use uuid::Uuid;

const DB: &str = "ob_test_storage_sweep";

/// Put a file where the server keeps version `version` of object `id`.
fn place(root: &Path, id: Uuid, version: Uuid) -> PathBuf {
    let shard = root.join("objects").join(&id.to_string()[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    let path = shard.join(format!("{id}.{version}"));
    std::fs::write(&path, "left behind").unwrap();
    path
}

#[tokio::test]
async fn orphaned_files_are_quarantined_but_live_and_in_flight_ones_stay() {
    let root = tempfile::tempdir().unwrap();
    let mut config = common::config(DB);
    config.storage.root = root.path().to_owned();
    let state: AppState = common::state(DB, "", config).await;
    let app = olimpobase::router(state.clone());
    let service = key("service_role");

    let bucket = "sweep";
    let r =
        call(&app, Method::POST, "/storage/v1/bucket", Some(&service), json!({ "id": bucket, "name": bucket })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let uri = format!("/storage/v1/object/{bucket}/kept.txt");
    let upload = request(Method::POST, &uri, Some(&service)).header("content-type", "text/plain");
    let r = send(&app, upload.body(Body::from("kept")).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);

    let orphan = place(root.path(), Uuid::new_v4(), Uuid::new_v4());
    // A fresh file is left alone.
    assert_eq!(collect_orphans(&state, Duration::from_secs(3600)).await.unwrap(), 0);
    assert!(orphan.exists());
    assert_eq!(collect_orphans(&state, Duration::ZERO).await.unwrap(), 1);
    assert!(!orphan.exists());
    assert!(root.path().join("quarantine").join(orphan.file_name().unwrap()).exists());
    let r = call(&app, Method::GET, &uri, Some(&service), Value::Null).await;
    assert_eq!((r.status, r.bytes.as_slice()), (StatusCode::OK, b"kept".as_slice()));

    // A writer that has placed its file but not committed its row yet.
    for commits in [true, false] {
        let writer = common::admin_client(&common::admin_url_for(DB)).await;
        writer
            .batch_execute("begin; select pg_advisory_xact_lock_shared(hashtextextended('storage:files', 0))")
            .await
            .unwrap();
        let (id, version) = (Uuid::new_v4(), Uuid::new_v4());
        let path = place(root.path(), id, version);
        let collecting = {
            let state = state.clone();
            tokio::spawn(async move { collect_orphans(&state, Duration::ZERO).await.unwrap() })
        };
        let observer = common::admin_client(&common::admin_url_for(DB)).await;
        client::wait_for_blocked(&observer, DB, 1).await;
        writer
            .execute(
                "insert into storage.objects (id, bucket_id, name, version) values ($1, $2, $3, $4)",
                &[&id, &bucket, &format!("late-{commits}"), &version.to_string()],
            )
            .await
            .unwrap();
        writer.batch_execute(if commits { "commit" } else { "rollback" }).await.unwrap();
        assert_eq!(collecting.await.unwrap(), usize::from(!commits));
        assert_eq!(path.exists(), commits);
    }
}
