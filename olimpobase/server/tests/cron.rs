//! `cron`: the SQL surface, the scheduler and the rights a job runs with.

mod common;

use chrono::{DateTime, TimeZone, Utc};
use olimpobase::automation::cron::Scheduler;
use tokio::sync::Mutex;
use tokio_postgres::Client;

const DB: &str = "ob_test_cron";
const FIXTURES: &str = include_str!("automation_fixtures.sql");

/// A tick runs every due job of the database, so tests take turns.
static TURN: Mutex<()> = Mutex::const_new(());

async fn database() -> Client {
    common::prepare(DB, FIXTURES);
    let client = common::admin_client(&common::admin_url_for(DB)).await;
    client.batch_execute("delete from cron.job; delete from cron.job_run_details; truncate cron_log").await.unwrap();
    client
}

fn at(day: u32, minute: u32, second: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2031, 1, day, 10, minute, second).unwrap()
}

async fn tick(now: DateTime<Utc>) {
    let mut scheduler = Scheduler::new(&common::admin_url_for(DB), now - chrono::Duration::minutes(1)).unwrap();
    for run in scheduler.tick(now).await.unwrap() {
        run.await.unwrap();
    }
}

/// Status and message of every run of `jobid`, oldest first.
async fn runs(client: &Client, jobid: i64) -> Vec<(String, String)> {
    client
        .query(
            "select status, coalesce(return_message, '') from cron.job_run_details where jobid = $1 order by runid",
            &[&jobid],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect()
}

/// Schedule a job as `role`, the way a client of that role would.
async fn schedule_as(client: &Client, role: &str, command: &str) -> i64 {
    client.batch_execute(&format!("set role {role}")).await.unwrap();
    let id = client.query_one("select cron.schedule('* * * * *', $1)", &[&command]).await.unwrap().get(0);
    client.batch_execute("reset role").await.unwrap();
    id
}

async fn error_of(client: &Client, role: &str, sql: &str) -> String {
    client.batch_execute(&format!("set role {role}")).await.unwrap();
    let err = client.batch_execute(sql).await.expect_err(sql);
    client.batch_execute("reset role").await.unwrap();
    err.as_db_error().unwrap().code().code().to_owned()
}

#[tokio::test]
async fn the_database_accepts_the_same_schedules_as_the_server() {
    let _turn = TURN.lock().await;
    let client = database().await;
    let valid = |s: &'static str| {
        let client = &client;
        async move { client.query_one("select cron.is_valid_schedule($1)", &[&s]).await.unwrap().get::<_, bool>(0) }
    };
    for good in ["1 seconds", "59 second", "* * * * *", "0-59/5 0,12 1,$ jan-dec 0-7", " 5 4 3 2 1 ", "0 0 $ * *"] {
        assert!(valid(good).await, "{good}");
    }
    for bad in [
        "",
        "* * * *",
        "* * * * * *",
        "60 * * * *",
        "* 24 * * *",
        "* * 0 * *",
        "* * * 13 *",
        "* * * * 8",
        "5/2 * * * *",
        "*/0 * * * *",
        "5-1 * * * *",
        "1,,2 * * * *",
        "0 seconds",
        "60 seconds",
        "* * $, * *",
    ] {
        assert!(!valid(bad).await, "{bad}");
    }
}

#[tokio::test]
async fn jobs_are_created_replaced_altered_and_removed() {
    let _turn = TURN.lock().await;
    let client = database().await;
    let schedule = |name: &'static str, at: &'static str, command: &'static str| {
        let client = &client;
        async move { client.query_one("select cron.schedule($1, $2, $3)", &[&name, &at, &command]).await }
    };
    let first: i64 = schedule("nightly", "0 3 * * *", "select 1").await.unwrap().get(0);
    let again: i64 = schedule("nightly", "0 4 * * *", "select 2").await.unwrap().get(0);
    assert_eq!(first, again, "the same name replaces the job");
    assert!(schedule("broken", "every day", "select 1").await.is_err());

    client
        .batch_execute(&format!("select cron.alter_job(job_id := {first}, command := 'select 3', active := false)"))
        .await
        .unwrap();
    let row = client.query_one("select schedule, command, active, username from cron.job", &[]).await.unwrap();
    assert_eq!(row.get::<_, String>(0), "0 4 * * *");
    assert_eq!(row.get::<_, String>(1), "select 3");
    assert!(!row.get::<_, bool>(2));
    assert_eq!(row.get::<_, String>(3), "postgres");
    assert!(client.batch_execute(&format!("select cron.alter_job({first}, schedule := 'x')")).await.is_err());

    client.batch_execute("select cron.unschedule('nightly')").await.unwrap();
    assert!(client.batch_execute(&format!("select cron.unschedule({first}::bigint)")).await.is_err());
}

#[tokio::test]
async fn only_superusers_touch_jobs_of_other_roles() {
    let _turn = TURN.lock().await;
    let client = database().await;
    let owned: i64 = client.query_one("select cron.schedule('* * * * *', 'select 1')", &[]).await.unwrap().get(0);
    for sql in [
        format!("update cron.job set command = 'select 2' where jobid = {owned}"),
        format!("delete from cron.job where jobid = {owned}"),
        format!("select cron.alter_job({owned}, command := 'select 2')"),
        format!("select cron.unschedule({owned}::bigint)"),
        "insert into cron.job (schedule, command, username) values ('* * * * *', 'select 1', 'postgres')".into(),
    ] {
        assert_eq!(error_of(&client, "service_role", &sql).await, "42501", "{sql}");
    }
    let own = schedule_as(&client, "service_role", "select 1").await;
    let sql = format!("select cron.alter_job({own}, username := 'postgres')");
    assert_eq!(error_of(&client, "service_role", &sql).await, "42501");
    for role in ["anon", "authenticated"] {
        for sql in ["select * from cron.job", "select cron.schedule('* * * * *', 'select 1')"] {
            assert_eq!(error_of(&client, role, sql).await, "42501", "{role}: {sql}");
        }
    }
}

#[tokio::test]
async fn each_slot_runs_once_even_with_two_servers() {
    let _turn = TURN.lock().await;
    let client = database().await;
    let job: i64 = client
        .query_one("select cron.schedule('7 * * * *', $$insert into cron_log (who) values (current_user)$$)", &[])
        .await
        .unwrap()
        .get(0);
    tokio::join!(tick(at(1, 7, 0)), tick(at(1, 7, 1)));
    tick(at(1, 7, 30)).await;
    tick(at(1, 8, 0)).await;
    assert_eq!(runs(&client, job).await, [("succeeded".into(), "1 rows".into())]);
    tick(at(2, 7, 0)).await;
    assert_eq!(runs(&client, job).await.len(), 2);
}

#[tokio::test]
async fn seconds_schedules_run_once_per_interval() {
    let _turn = TURN.lock().await;
    let client = database().await;
    let job: i64 = client.query_one("select cron.schedule('10 seconds', 'select 1')", &[]).await.unwrap().get(0);
    tick(at(3, 0, 1)).await;
    tick(at(3, 0, 9)).await;
    tick(at(3, 0, 10)).await;
    assert_eq!(runs(&client, job).await.len(), 2);
}

#[tokio::test]
async fn a_running_job_is_not_started_again() {
    let _turn = TURN.lock().await;
    let client = database().await;
    let job: i64 =
        client.query_one("select cron.schedule('* * * * *', 'select pg_sleep(1)')", &[]).await.unwrap().get(0);
    let slow = tokio::spawn(tick(at(4, 1, 0)));
    while runs(&client, job).await.is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tick(at(4, 2, 0)).await;
    assert_eq!(runs(&client, job).await, [("running".into(), String::new())]);
    slow.await.unwrap();
    assert_eq!(runs(&client, job).await, [("succeeded".into(), "1 rows".into())]);
}

#[tokio::test]
async fn failures_and_interrupted_runs_are_recorded() {
    let _turn = TURN.lock().await;
    let client = database().await;
    let job: i64 = client.query_one("select cron.schedule('* * * * *', 'select 1/0')", &[]).await.unwrap().get(0);
    client.execute("insert into cron.job_run_details (jobid, status) values ($1, 'running')", &[&job]).await.unwrap();
    tick(at(5, 1, 0)).await;
    let history = runs(&client, job).await;
    assert_eq!(history[0], ("failed".into(), "the server stopped during the run".into()));
    assert_eq!(history[1], ("failed".into(), "ERROR: division by zero".into()));
}

#[tokio::test]
async fn a_job_cannot_rise_above_its_role() {
    let _turn = TURN.lock().await;
    let client = database().await;
    let honest = schedule_as(&client, "service_role", "insert into cron_log (who) values (current_user)").await;
    let mut attacks = Vec::new();
    for attempt in [
        "reset role; create role cron_escape superuser",
        "reset session authorization; create role cron_escape superuser",
        "set role postgres",
        "set session authorization postgres",
        "set role supabase_auth_admin",
        "reset all; reset role; alter role service_role superuser",
        // Deferred work runs at commit time; it must not run as someone else.
        "create temp table t (x int); \
         create function pg_temp.f() returns trigger language plpgsql as \
           $f$ begin reset role; alter role service_role superuser; return null; end $f$; \
         create constraint trigger d after insert on t deferrable initially deferred \
           for each row execute function pg_temp.f(); \
         insert into t values (1)",
    ] {
        attacks.push((schedule_as(&client, "service_role", attempt).await, attempt));
    }
    tick(at(6, 1, 0)).await;

    assert_eq!(runs(&client, honest).await[0].0, "succeeded");
    let who: String = client.query_one("select who from cron_log", &[]).await.unwrap().get(0);
    assert_eq!(who, "service_role");
    for (job, attempt) in attacks {
        let history = runs(&client, job).await;
        // `reset role` itself is harmless: it returns to the login role.
        assert_eq!(history[0].0, "failed", "{attempt}: {history:?}");
    }
    let superusers: i64 = client
        .query_one("select count(*) from pg_roles where rolname in ('cron_escape', 'service_role') and rolsuper", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(superusers, 0);
    let open: i64 = client
        .query_one(
            "select count(*) from pg_authid where rolname ~ '^olimpo_cron_' and (rolcanlogin or rolpassword is not null)",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(open, 0, "login roles are closed again");
}

#[tokio::test]
async fn the_spawned_workers_run_jobs_and_send_requests() {
    let _turn = TURN.lock().await;
    let client = database().await;
    client.batch_execute("delete from net._http_response").await.unwrap();
    // Nothing listens on port 1: the answer is a recorded failure.
    client
        .batch_execute("select cron.schedule('1 seconds', $$select net.http_get('http://127.0.0.1:1/')$$)")
        .await
        .unwrap();
    let mut config = common::config(DB);
    config.admin_database_url = Some(common::admin_url_for(DB));
    let state = common::state(DB, FIXTURES, config).await;
    olimpobase::automation::spawn(&state);
    for _ in 0..300 {
        let answered = client.query_one("select count(*) from net._http_response where error_msg is not null", &[]);
        if answered.await.unwrap().get::<_, i64>(0) > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the workers did not deliver");
}
