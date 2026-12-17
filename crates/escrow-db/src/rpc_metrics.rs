//! Running totals of Soroban RPC calls, shared by every process so any API instance can report them.

use sqlx::PgExecutor;

/// `(method, series, value)`
pub type Row = (String, String, i64);

/// Adds `rows` onto the stored totals in one atomic statement.
pub async fn add<'e>(ex: impl PgExecutor<'e>, rows: &[Row]) -> Result<(), sqlx::Error> {
    let methods: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    let series: Vec<&str> = rows.iter().map(|r| r.1.as_str()).collect();
    let values: Vec<i64> = rows.iter().map(|r| r.2).collect();
    // sorted, so two processes saving at once lock rows in the same order and cannot deadlock
    sqlx::query(
        "INSERT INTO rpc_metrics (method, series, value)
         SELECT * FROM UNNEST($1::text[], $2::text[], $3::bigint[]) ORDER BY 1, 2
         ON CONFLICT (method, series) DO UPDATE SET value = rpc_metrics.value + EXCLUDED.value",
    )
    .bind(methods)
    .bind(series)
    .bind(values)
    .execute(ex)
    .await
    .map(|_| ())
}

pub async fn all<'e>(ex: impl PgExecutor<'e>) -> Result<Vec<Row>, sqlx::Error> {
    sqlx::query_as("SELECT method, series, value FROM rpc_metrics").fetch_all(ex).await
}
