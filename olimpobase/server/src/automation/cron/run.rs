//! One run of one job.
//!
//! A job must never have more rights than its `username`. `SET ROLE` on a
//! superuser session would not do that, because the command can `RESET ROLE`.
//! So jobs of ordinary roles run on a session that *authenticates* as a login
//! role holding only the membership of `username`: no statement can raise a
//! session above the role that authenticated it. That login role can log in
//! only while the server is opening the connection.

use std::{fmt::Write as _, time::Duration};

use chrono::{DateTime, Utc};
use rand::Rng;
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

use crate::{error::ApiError, sql::quote_ident};

/// First key of the advisory locks; the second is the job id.
const JOB_LOCK: i32 = 0x0b_c407;
/// Held while a login role is open.
const LOGIN_LOCK: i64 = 0x0b_c407_0000_0001;
const JOB_TIMEOUT: Duration = Duration::from_secs(3600);

pub struct Runner {
    admin: tokio_postgres::Config,
}

struct Job {
    command: String,
    username: String,
    database: String,
}

impl Runner {
    pub fn new(admin_url: &str) -> Result<Self, ApiError> {
        let admin = admin_url.parse().map_err(|err| {
            tracing::error!(error = %err, "invalid database connection string");
            ApiError::Internal
        })?;
        Ok(Self { admin })
    }

    /// Run the job unless it is already running or another server took the slot.
    pub async fn run(&self, jobid: i64, slot: DateTime<Utc>) -> Result<(), ApiError> {
        let control = connect(&self.admin).await?;
        // Job ids beyond 32 bits share a lock, which only delays a run.
        let key = jobid as i32;
        let locked: bool = control.query_one("select pg_try_advisory_lock($1, $2)", &[&JOB_LOCK, &key]).await?.get(0);
        if !locked {
            tracing::debug!(jobid, "previous run has not finished");
            return Ok(());
        }
        let result = self.run_locked(&control, jobid, slot).await;
        control.execute("select pg_advisory_unlock($1, $2)", &[&JOB_LOCK, &key]).await?;
        result
    }

    async fn run_locked(&self, control: &Client, jobid: i64, slot: DateTime<Utc>) -> Result<(), ApiError> {
        let claimed = control
            .execute(
                "insert into cron.job_claim (jobid, slot) select jobid, $2 from cron.job where jobid = $1 and active \
                 on conflict (jobid) do update set slot = excluded.slot where job_claim.slot < excluded.slot",
                &[&jobid, &slot],
            )
            .await?;
        if claimed == 0 {
            return Ok(());
        }
        // Holding the lock proves that no run is in progress.
        control
            .execute(
                "update cron.job_run_details set status = 'failed', end_time = now(), \
                 return_message = 'the server stopped during the run' where jobid = $1 and status = 'running'",
                &[&jobid],
            )
            .await?;
        let row =
            control.query_one("select command, username, database from cron.job where jobid = $1", &[&jobid]).await?;
        let job = Job { command: row.get(0), username: row.get(1), database: row.get(2) };
        let runid: i64 = control
            .query_one(
                "insert into cron.job_run_details (jobid, database, username, command, status) \
                 values ($1, $2, $3, $4, 'running') returning runid",
                &[&jobid, &job.database, &job.username, &job.command],
            )
            .await?
            .get(0);
        let (status, message) = match self.execute(control, runid, &job).await {
            Ok(message) => ("succeeded", message),
            Err(message) => ("failed", message),
        };
        control
            .execute(
                "update cron.job_run_details set status = $2, return_message = $3, end_time = clock_timestamp() \
                 where runid = $1",
                &[&runid, &status, &message],
            )
            .await?;
        Ok(())
    }

    /// The message recorded in the history: what ran, or why it did not.
    async fn execute(&self, control: &Client, runid: i64, job: &Job) -> Result<String, String> {
        let session = self.session_for(control, &job.username).await.map_err(describe)?;
        let pid: i32 = session.query_one("select pg_backend_pid()", &[]).await.map_err(|e| describe(e.into()))?.get(0);
        control
            .execute("update cron.job_run_details set job_pid = $2 where runid = $1", &[&runid, &pid])
            .await
            .map_err(|e| describe(e.into()))?;
        session
            .batch_execute(&format!("set role {}", quote_ident(&job.username)))
            .await
            .map_err(|e| describe(e.into()))?;
        let cancel = session.cancel_token();
        match tokio::time::timeout(JOB_TIMEOUT, session.simple_query(&job.command)).await {
            Ok(Ok(messages)) => {
                let rows = messages.iter().rev().find_map(|m| match m {
                    SimpleQueryMessage::CommandComplete(rows) => Some(*rows),
                    _ => None,
                });
                Ok(rows.map_or_else(String::new, |rows| format!("{rows} rows")))
            }
            Ok(Err(err)) => Err(describe(err.into())),
            Err(_) => {
                if let Err(err) = cancel.cancel_query(NoTls).await {
                    tracing::warn!(%err, "could not cancel a job that exceeded its time limit");
                }
                Err("the job exceeded its time limit".into())
            }
        }
    }

    async fn session_for(&self, control: &Client, username: &str) -> Result<Client, ApiError> {
        let superuser = control
            .query_opt("select rolsuper from pg_roles where rolname = $1", &[&username])
            .await?
            .ok_or_else(|| ApiError::BadRequest(format!("role \"{username}\" does not exist")))?
            .get::<_, bool>(0);
        if superuser {
            return connect(&self.admin).await;
        }
        control.execute("select pg_advisory_lock($1)", &[&LOGIN_LOCK]).await?;
        let session = self.restricted_session(control, username).await;
        control.execute("select pg_advisory_unlock($1)", &[&LOGIN_LOCK]).await?;
        session
    }

    async fn restricted_session(&self, control: &Client, username: &str) -> Result<Client, ApiError> {
        // Roles are shared by the whole cluster, so the name includes the database.
        let login: String = control
            .query_one("select 'olimpo_cron_' || md5(current_database() || '/' || $1)", &[&username])
            .await?
            .get(0);
        let exists = control.query_opt("select 1 from pg_roles where rolname = $1", &[&login]).await?.is_some();
        let role = quote_ident(&login);
        if !exists {
            control.batch_execute(&format!("create role {role} nologin inherit")).await?;
        }
        control.batch_execute(&format!("grant {} to {role}", quote_ident(username))).await?;
        let mut secret = [0_u8; 32];
        rand::rng().fill_bytes(&mut secret);
        let password = secret.iter().fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        });
        control.batch_execute(&format!("alter role {role} login password '{password}'")).await?;
        let mut config = self.admin.clone();
        config.user(&login).password(password);
        let session = connect(&config).await;
        control.batch_execute(&format!("alter role {role} nologin password null")).await?;
        session
    }
}

async fn connect(config: &tokio_postgres::Config) -> Result<Client, ApiError> {
    let (client, connection) = config.connect(NoTls).await?;
    tokio::spawn(async move {
        if let Err(err) = connection.await {
            tracing::warn!(%err, "job connection failed");
        }
    });
    Ok(client)
}

fn describe(err: ApiError) -> String {
    match err {
        ApiError::Database { message, .. } | ApiError::Api { message, .. } => format!("ERROR: {message}"),
        other => other.to_string(),
    }
}
