//! Reading rows of a relation, or of the result of a function.

use axum::{
    extract::{Path, RawQuery, State},
    http::{HeaderMap, Method},
    response::Response,
};
use deadpool_postgres::Transaction;

use super::{
    headers::{self, Count, Media, Prefer},
    query::{self, Query},
    render::Renderer,
    respond::{self, Page},
};
use crate::{AppState, db, error::ApiError, schema::Relation, sql::qualified};

/// Where the rows of a read come from.
pub struct Source<'a> {
    pub relation: &'a Relation,
    /// Relation name, or the name of a common table expression in `with`.
    pub from: String,
    pub with: Vec<String>,
    /// Planner estimates are only meaningful for stored relations.
    pub estimable: bool,
}

/// Everything about a request that shapes the page it returns.
#[derive(Clone, Copy)]
pub struct PageRequest {
    pub prefer: Prefer,
    pub media: Media,
    pub offset: i64,
    pub limit: i64,
}

impl PageRequest {
    pub fn new(headers: &HeaderMap, query: &Query, max_rows: i64) -> Self {
        let root = query.root();
        let range = headers::range(headers);
        let offset = root.offset.or(range.map(|r| r.0)).unwrap_or(0);
        let limit = root.limit.or(range.and_then(|r| r.1)).map_or(max_rows, |l| l.min(max_rows));
        Self { prefer: Prefer::from_headers(headers), media: Media::from_headers(headers), offset, limit }
    }
}

/// Run the read described by the renderer's query over `source`.
pub async fn fetch(
    tx: &Transaction<'_>,
    mut renderer: Renderer<'_>,
    source: Source<'_>,
    request: PageRequest,
) -> Result<Page, ApiError> {
    renderer.check_levels()?;
    let query = renderer.query;
    let (relation, from) = (source.relation, source.from.as_str());
    let level = query.root();
    let projection = renderer.projection(relation, "_t0", &query.select, &[])?;
    let filters = renderer.filters(relation, "_t0", &[], &query.select, &[], &level)?;
    let order = renderer.order(relation, "_t0", &level.order)?;
    let page = format!(
        "_page as (select {} from {from} as _t0{}{filters}{order} limit {} offset {})",
        projection.columns(),
        projection.joins,
        request.limit,
        request.offset,
    );
    let estimate = source.estimable && matches!(request.prefer.count, Count::Planned | Count::Estimated);
    let total = if request.prefer.count == Count::None || estimate {
        "null::int8".to_owned()
    } else {
        let filters = renderer.filters(relation, "_t0", &[], &query.select, &[], &level)?;
        format!("(select count(*) from {from} as _t0{filters})")
    };
    let mut with = source.with.clone();
    with.push(page);
    let sql = format!("with {} select {}, {total}", with.join(", "), respond::aggregate(request.media));
    let row = tx.query_one(&sql, &renderer.binds.as_sql()).await?;
    let mut page = Page { body: row.get(0), returned: row.get(1), total: row.get(2) };
    if estimate {
        page.total = Some(estimated_total(tx, renderer, &source, request.prefer.count).await?);
    }
    Ok(page)
}

/// `count=planned` asks the planner; `count=estimated` counts exactly up to
/// the row cap and only then trusts the planner.
async fn estimated_total(
    tx: &Transaction<'_>,
    renderer: Renderer<'_>,
    source: &Source<'_>,
    count: Count,
) -> Result<i64, ApiError> {
    let (schema, query, max_rows) = (renderer.schema, renderer.query, renderer.max_rows);
    let level = query.root();
    let mut exact = 0;
    if count == Count::Estimated {
        let mut renderer = Renderer::new(schema, query, max_rows);
        let filters = renderer.filters(source.relation, "_t0", &[], &query.select, &[], &level)?;
        let sql = format!(
            "select count(*) from (select 1 from {} as _t0{filters} limit {}) as _c",
            source.from,
            max_rows.saturating_add(1)
        );
        exact = tx.query_one(&sql, &renderer.binds.as_sql()).await?.get(0);
        if exact <= max_rows {
            return Ok(exact);
        }
    }
    let mut renderer = Renderer::new(schema, query, max_rows);
    let filters = renderer.filters(source.relation, "_t0", &[], &query.select, &[], &level)?;
    let sql = format!("explain (format json) select 1 from {} as _t0{filters}", source.from);
    let plan: serde_json::Value = tx.query_one(&sql, &renderer.binds.as_sql()).await?.get(0);
    let planned = plan[0]["Plan"]["Plan Rows"].as_f64().unwrap_or_default();
    // The planner reports whole rows; the cast cannot lose a meaningful part.
    #[allow(clippy::cast_possible_truncation, reason = "row estimates are far below 2^63")]
    let planned = planned as i64;
    Ok(planned.max(exact))
}

pub async fn read(
    State(state): State<AppState>,
    Path(relation): Path<String>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let auth = state.verifier.authenticate(&headers)?;
    let cache = state.schema();
    let schema = cache.profile(headers::profile(&Method::GET, &headers))?;
    let relation = cache.relation(schema, &relation)?;
    let query = Query::parse(&query::pairs(raw.as_deref()))?;
    let request = PageRequest::new(&headers, &query, state.config.max_rows);
    let renderer = Renderer::new(&cache, &query, state.config.max_rows);
    let source =
        Source { relation, from: qualified(&relation.schema, &relation.name), with: Vec::new(), estimable: true };

    let mut client = state.pool.get().await?;
    let tx = db::begin(&mut client, &auth, true, state.config.statement_timeout).await?;
    let page = fetch(&tx, renderer, source, request).await?;
    tx.commit().await?;
    respond::page(request.media, page, request.offset)
}
