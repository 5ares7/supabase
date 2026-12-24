//! The statements the panel sends, as written in `panel/src/pages`, through
//! the SQL API it uses.

mod common;
mod support;

use axum::http::{Method, StatusCode};
use olimpobase::config::Config;
use serde_json::{Value, json};

const DB: &str = "ob_test_panel_automation";

#[tokio::test]
async fn the_automation_page_works() {
    let config =
        Config { admin_database_url: Some(common::admin_url_for(DB)), sql_api_enabled: true, ..common::config(DB) };
    let app = common::router(DB, "create table public.sessions (id int primary key)", config).await;
    let service = support::token("service_role", None);
    let sql = |query: &'static str, parameters: Value| {
        let (app, service) = (app.clone(), service.clone());
        async move {
            let body = Some(json!({"query": query, "parameters": parameters}));
            let reply = support::send(&app, Method::POST, "/pg/query", &service, &[], body).await;
            assert_eq!(reply.status, StatusCode::OK, "{query}: {}", reply.text);
            reply.body
        }
    };

    sql("select cron.schedule('tidy', '0 6 * * *', 'delete from public.sessions;')", json!([])).await;
    let jobs = sql(
        "select j.jobid, j.jobname, j.schedule, j.command, j.active, d.start_time as last, d.status
    from cron.job j left join lateral (select start_time, status from cron.job_run_details d where d.jobid = j.jobid order by runid desc limit 1) d on true order by j.jobid",
        json!([]),
    )
    .await;
    assert_eq!(jobs[0]["jobname"], "tidy");
    assert_eq!(jobs[0]["status"], Value::Null);
    let id = jobs[0]["jobid"].clone();
    sql("update cron.job set active = $1 where jobid = $2", json!([false, id])).await;
    sql("select cron.alter_job(job_id := 1::bigint, schedule := '*/15 * * * *', command := 'select 1')", json!([]))
        .await;
    sql("select start_time, end_time, status, return_message from cron.job_run_details where jobid = 1 order by runid desc limit 50", json!([])).await;
    sql("select cron.unschedule(1::bigint)", json!([])).await;

    sql("select pgmq.create($1)", json!(["mail"])).await;
    sql("select pgmq.send('mail', '{}'::jsonb)", json!([])).await;
    let queues = sql(
        "select queue_name, queue_length, oldest_msg_age_sec, total_messages from pgmq.metrics_all() order by 1",
        json!([]),
    )
    .await;
    assert_eq!(queues[0]["queue_name"], "mail");
    assert_eq!(queues[0]["queue_length"], 1);
    let rows = sql(
        "select msg_id, read_ct, enqueued_at, vt, message from pgmq.\"q_mail\" order by msg_id limit 50",
        json!([]),
    )
    .await;
    assert_eq!(rows[0]["msg_id"], 1);
    sql("select pgmq.archive('mail', 1::bigint)", json!([])).await;
    sql("select pgmq.purge_queue($1)", json!(["mail"])).await;
    sql("select pgmq.drop_queue($1)", json!(["mail"])).await;

    sql("create trigger \"ping\" after insert or delete on public.sessions for each row
        execute function supabase_functions.http_request('http://127.0.0.1:1/', 'POST', '{\"Content-Type\":\"application/json\"}', '{}', '5000')", json!([])).await;
    let hooks = sql(
        "select n.nspname as schema, c.relname as table, t.tgname as name, t.tgenabled <> 'D' as enabled,
      concat_ws(', ', case when t.tgtype & 4 > 0 then 'agregar' end, case when t.tgtype & 16 > 0 then 'cambiar' end, case when t.tgtype & 8 > 0 then 'borrar' end) as events,
      (select json_agg(a) from unnest(string_to_array(encode(t.tgargs, 'escape'), '\\000')) with ordinality x(a, i) where i <= t.tgnargs) as args
    from pg_trigger t join pg_class c on c.oid = t.tgrelid join pg_namespace n on n.oid = c.relnamespace
    where t.tgfoid = to_regproc('supabase_functions.http_request') and not t.tgisinternal order by 1, 2, 3",
        json!([]),
    )
    .await;
    assert_eq!(hooks[0]["events"], "agregar, borrar");
    assert_eq!(hooks[0]["args"][0], "http://127.0.0.1:1/");
    sql("select id, status_code, error_msg, created from net._http_response order by id desc limit 30", json!([]))
        .await;
}
