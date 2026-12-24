//! Per-request database transactions.
//!
//! Each API request runs inside its own transaction, with the role and JWT
//! claims applied through transaction-local settings. Row Level Security
//! policies can therefore use `auth.uid()`, `auth.role()` and
//! `auth.jwt()`. Nothing leaks between requests because every setting is
//! `is_local = true` and is discarded at commit or rollback.

use std::time::Duration;

use deadpool_postgres::{Object, Transaction};

use crate::{auth::AuthContext, error::ApiError};

pub async fn begin<'a>(
    client: &'a mut Object,
    auth: &AuthContext,
    read_only: bool,
    statement_timeout: Duration,
) -> Result<Transaction<'a>, ApiError> {
    let tx = client.build_transaction().read_only(read_only).start().await?;
    let timeout = format!("{}ms", statement_timeout.as_millis());
    tx.execute(
        "select set_config('role', $1, true), set_config('request.jwt.claims', $2, true), \
         set_config('statement_timeout', $3, true)",
        &[&auth.role, &auth.claims_json, &timeout],
    )
    .await?;
    Ok(tx)
}

/// Internal roles the server may assume. Never selectable from a token.
#[derive(Clone, Copy, Debug)]
pub enum ServiceRole {
    Auth,
    Storage,
    Realtime,
}

impl ServiceRole {
    fn name(self) -> &'static str {
        match self {
            Self::Auth => "supabase_auth_admin",
            Self::Storage => "supabase_storage_admin",
            Self::Realtime => "supabase_realtime_admin",
        }
    }
}

/// Transaction for the platform's own bookkeeping (users, buckets, ...).
pub async fn begin_service<'a>(
    client: &'a mut Object,
    role: ServiceRole,
    statement_timeout: Duration,
) -> Result<Transaction<'a>, ApiError> {
    let tx = client.build_transaction().start().await?;
    let timeout = format!("{}ms", statement_timeout.as_millis());
    tx.execute(
        "select set_config('role', $1, true), set_config('statement_timeout', $2, true)",
        &[&role.name(), &timeout],
    )
    .await?;
    Ok(tx)
}
