//! Background work behind the `cron` and `net` schemas: the server does what
//! `pg_cron` and `pg_net` do inside Postgres.
//!
//! Both need the superuser connection (they read queues no API role owns) and
//! both are safe to run in several servers over one database.

pub mod cron;
pub mod net;

use crate::AppState;

/// Start the job scheduler and the HTTP worker.
pub fn spawn(state: &AppState) {
    let Some(url) = state.config.admin_database_url.clone() else {
        tracing::warn!("OB_ADMIN_DATABASE_URL is not set: scheduled jobs and outgoing requests are disabled");
        return;
    };
    match cron::Scheduler::new(&url, chrono::Utc::now()) {
        Ok(scheduler) => drop(tokio::spawn(scheduler.run())),
        Err(err) => tracing::error!(%err, "could not start the job scheduler"),
    }
    match net::Worker::new(&url) {
        Ok(worker) => drop(tokio::spawn(worker.run(url))),
        Err(err) => tracing::error!(%err, "could not start the HTTP worker"),
    }
}
