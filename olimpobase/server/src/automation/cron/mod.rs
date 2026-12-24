//! Job scheduler. Once a second it looks for jobs whose slot (the minute, or
//! the interval of an `N seconds` job) has arrived and runs each one.
//!
//! Several servers may share a database: an advisory lock keeps one run of a
//! job at a time, and `cron.job_claim` gives each slot to one server only.

mod run;
mod schedule;

use std::{collections::HashMap, sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use deadpool_postgres::Pool;
use tokio::{sync::Semaphore, task::JoinHandle, time::MissedTickBehavior};

use self::schedule::Schedule;
use crate::error::ApiError;

/// Jobs running at once in one server.
const PARALLEL_JOBS: usize = 8;
const HISTORY: &str = "7 days";

pub struct Scheduler {
    pool: Pool,
    runner: Arc<run::Runner>,
    permits: Arc<Semaphore>,
    /// Last minute evaluated: a job only runs in minutes that start later.
    minute: i64,
    /// Last slot of each `N seconds` job, to avoid asking for it twice.
    intervals: HashMap<i64, i64>,
}

impl Scheduler {
    pub fn new(admin_url: &str, now: DateTime<Utc>) -> Result<Self, ApiError> {
        Ok(Self {
            pool: crate::build_pool(admin_url, 2)?,
            runner: Arc::new(run::Runner::new(admin_url)?),
            permits: Arc::new(Semaphore::new(PARALLEL_JOBS)),
            minute: now.timestamp().div_euclid(60),
            intervals: HashMap::new(),
        })
    }

    pub async fn run(mut self) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut pruned = None;
        loop {
            tick.tick().await;
            let now = Utc::now();
            if let Err(err) = self.tick(now).await {
                tracing::warn!(%err, "could not read scheduled jobs");
            }
            let hour = now.timestamp().div_euclid(3600);
            if pruned != Some(hour) {
                match self.prune().await {
                    Ok(()) => pruned = Some(hour),
                    Err(err) => tracing::warn!(%err, "could not prune the job history"),
                }
            }
        }
    }

    /// Start the jobs due at `now`. The handles finish when their run does.
    pub async fn tick(&mut self, now: DateTime<Utc>) -> Result<Vec<JoinHandle<()>>, ApiError> {
        let rows = self.pool.get().await?.query("select jobid, schedule from cron.job where active", &[]).await?;
        let seconds = now.timestamp();
        let minute = seconds.div_euclid(60);
        let new_minute = minute > self.minute;
        self.minute = self.minute.max(minute);
        let mut started = Vec::new();
        for row in rows {
            let jobid: i64 = row.get(0);
            let text: String = row.get(1);
            let slot = match Schedule::parse(&text) {
                Some(Schedule::Calendar(calendar)) => (new_minute && calendar.matches(now)).then_some(minute * 60),
                Some(Schedule::Seconds(every)) => {
                    let slot = seconds - seconds.rem_euclid(i64::from(every));
                    (self.intervals.insert(jobid, slot) != Some(slot)).then_some(slot)
                }
                None => {
                    tracing::error!(jobid, schedule = text, "stored schedule is not valid");
                    None
                }
            };
            let Some(slot) = slot.and_then(|s| DateTime::from_timestamp(s, 0)) else { continue };
            let (runner, permits) = (Arc::clone(&self.runner), Arc::clone(&self.permits));
            started.push(tokio::spawn(async move {
                // The semaphore is never closed.
                let Ok(_permit) = permits.acquire_owned().await else { return };
                if let Err(err) = runner.run(jobid, slot).await {
                    tracing::warn!(jobid, %err, "could not run scheduled job");
                }
            }));
        }
        Ok(started)
    }

    async fn prune(&self) -> Result<(), ApiError> {
        let sql = format!(
            "delete from cron.job_run_details where start_time < now() - interval '{HISTORY}' and status <> 'running'"
        );
        self.pool.get().await?.batch_execute(&sql).await?;
        Ok(())
    }
}
