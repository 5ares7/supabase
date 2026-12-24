//! Reclaiming disk space left by interrupted work.
//!
//! A crash, or a commit whose reply was lost, can leave a file that no row
//! refers to. Telling such a file from one being written right now needs the
//! database, not the clock: see [`db::lock_files`].

use std::{collections::HashSet, time::Duration};

use uuid::Uuid;

use super::{db, files::Store, tus};
use crate::{
    AppState,
    db::{ServiceRole, begin_service},
    error::ApiError,
};

/// Abandoned uploads older than this are removed.
const STALE_UPLOAD_AGE: Duration = Duration::from_secs(24 * 3600);
/// Spares files that are still settling; correctness does not depend on it.
const ORPHAN_AGE: Duration = Duration::from_secs(3600);
/// How long an unreferenced file can still be recovered by an operator.
const QUARANTINE_AGE: Duration = Duration::from_secs(7 * 86_400);
const INTERVAL: Duration = Duration::from_secs(3600);
/// Uploads wait while a batch is checked, so batches stay small.
const BATCH: usize = 500;

#[derive(Debug, thiserror::Error)]
pub enum SweepError {
    #[error("file system: {0}")]
    Files(#[from] std::io::Error),
    #[error("database: {0}")]
    Database(#[from] ApiError),
    #[error("resumable uploads: {0}")]
    Uploads(String),
}

impl From<tokio_postgres::Error> for SweepError {
    fn from(err: tokio_postgres::Error) -> Self {
        Self::Database(err.into())
    }
}

/// Move to quarantine every version older than `min_age` that no object row
/// refers to. Returns how many were moved.
pub async fn collect_orphans(state: &AppState, min_age: Duration) -> Result<usize, SweepError> {
    let store = Store::new(&state.config.storage.root);
    // Listed before locking: whoever wrote one of these either holds the files
    // lock still, or has already committed or rolled back.
    let candidates = store.versions(min_age).await?;
    let mut moved = 0;
    for batch in candidates.chunks(BATCH) {
        let mut client = state.pool.get().await.map_err(ApiError::from)?;
        let tx = begin_service(&mut client, ServiceRole::Storage, state.config.statement_timeout).await?;
        tx.execute("select pg_advisory_xact_lock(hashtextextended($1, 0))", &[&db::FILES_LOCK]).await?;
        let ids: Vec<Uuid> = batch.iter().map(|(id, _)| *id).collect();
        let rows = tx.query("select id, version from storage.objects where id = any($1)", &[&ids]).await?;
        let live: HashSet<(Uuid, String)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
        for &(id, version) in batch {
            if !live.contains(&(id, version.to_string())) {
                store.quarantine(id, version).await?;
                moved += 1;
            }
        }
        tx.commit().await?;
    }
    Ok(moved)
}

async fn run(state: &AppState) -> Result<(), SweepError> {
    let store = Store::new(&state.config.storage.root);
    store.sweep(STALE_UPLOAD_AGE).await?;
    store.purge_quarantine(QUARANTINE_AGE).await?;
    tus::expire(state, &store).await.map_err(|err| SweepError::Uploads(err.message().to_owned()))?;
    let moved = collect_orphans(state, ORPHAN_AGE).await?;
    if moved > 0 {
        tracing::warn!(moved, "moved files without an object to quarantine");
    }
    Ok(())
}

/// Start the periodic clean up.
pub fn spawn(state: &AppState) {
    let state = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(INTERVAL);
        loop {
            tick.tick().await;
            if let Err(err) = run(&state).await {
                tracing::warn!(%err, "could not clean up storage files");
            }
        }
    });
}
