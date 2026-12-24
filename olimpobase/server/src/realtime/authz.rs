//! Authorization of private channels, delegated to Row Level Security
//! policies on `realtime.messages`: `SELECT` allows receiving, `INSERT`
//! allows sending. Everything runs in a transaction that is rolled back.

use deadpool_postgres::Transaction;
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use crate::{AppState, auth::AuthContext, db, db::ServiceRole, error::ApiError};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Access {
    pub read: bool,
    pub write: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Permissions {
    pub broadcast: Access,
    pub presence: Access,
}

impl Permissions {
    /// Public channels need no policy.
    pub const PUBLIC: Self =
        Self { broadcast: Access { read: true, write: true }, presence: Access { read: true, write: true } };

    pub fn may_join(self) -> bool {
        self.broadcast.read || self.presence.read
    }
}

const INSERT: &str = "insert into realtime.messages (id, topic, extension, private) \
                      values ($1::text::uuid, $2, $3, true)";

pub async fn permissions(state: &AppState, auth: &AuthContext, topic: &str) -> Result<Permissions, ApiError> {
    let mut client = state.pool.get().await?;
    let mut tx = db::begin_service(&mut client, ServiceRole::Realtime, state.config.statement_timeout).await?;
    let probes = [("broadcast", Uuid::new_v4().to_string()), ("presence", Uuid::new_v4().to_string())];
    for (extension, id) in &probes {
        tx.execute(INSERT, &[id, &topic, extension]).await?;
    }
    tx.execute(
        "select set_config('role', $1, true), set_config('request.jwt.claims', $2, true), \
         set_config('realtime.topic', $3, true)",
        &[&auth.role, &auth.claims_json, &topic],
    )
    .await?;

    let [broadcast, presence] = probes;
    let permissions = Permissions {
        broadcast: access(&mut tx, topic, broadcast).await?,
        presence: access(&mut tx, topic, presence).await?,
    };
    tx.rollback().await?;
    Ok(permissions)
}

async fn access(tx: &mut Transaction<'_>, topic: &str, probe: (&str, String)) -> Result<Access, ApiError> {
    let (extension, id) = probe;
    let read =
        tx.query_one("select exists (select 1 from realtime.messages where id = $1::text::uuid)", &[&id]).await?.get(0);
    // A savepoint, because a rejected insert aborts the transaction.
    let attempt = tx.transaction().await?;
    let write = match attempt.execute(INSERT, &[&Uuid::new_v4().to_string(), &topic, &extension]).await {
        Ok(_) => true,
        Err(err) if err.code() == Some(&SqlState::INSUFFICIENT_PRIVILEGE) => false,
        Err(err) => return Err(err.into()),
    };
    attempt.rollback().await?;
    Ok(Access { read, write })
}
