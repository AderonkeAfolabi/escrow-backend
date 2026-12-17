//! Running totals of job run times, shared by every worker so any API instance can report them.
//!
//! One histogram per `(kind, outcome)`. A run adds to one bucket and to the sum, so the table holds at
//! most `kinds × outcomes × (buckets + 2)` rows however many jobs run.

use sqlx::PgExecutor;
use std::time::Duration;

/// Histogram upper bounds in milliseconds, up to beyond the job lease.
pub const BUCKETS_MS: [u64; 10] = [100, 500, 1_000, 5_000, 15_000, 30_000, 60_000, 120_000, 180_000, 300_000];
/// Runs slower than the last bound.
pub const SERIES_OVERFLOW: &str = "le_inf";
pub const SERIES_SUM_MICROS: &str = "sum_micros";

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Success,
    /// failed and was queued for another attempt
    Retry,
    /// failed and will never run again
    Dead,
}

impl Outcome {
    pub const ALL: [Self; 3] = [Self::Success, Self::Retry, Self::Dead];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Retry => "retry",
            Self::Dead => "dead",
        }
    }
}

/// `(kind, outcome, series, value)`
pub type Row = (String, String, String, i64);

pub fn bucket_series(upper_ms: u64) -> String {
    format!("le_{upper_ms}")
}

/// The series of the one bucket a run of this length falls in (buckets are made cumulative when rendered).
fn series_for(elapsed: Duration) -> String {
    BUCKETS_MS.into_iter().find(|&ms| elapsed <= Duration::from_millis(ms)).map_or_else(|| SERIES_OVERFLOW.to_string(), bucket_series)
}

/// Adds one run to the totals in a single atomic statement.
pub async fn observe<'e>(ex: impl PgExecutor<'e>, kind: &str, outcome: Outcome, elapsed: Duration) -> Result<(), sqlx::Error> {
    // every writer locks the bucket row before the sum row, so concurrent workers cannot deadlock
    sqlx::query(
        "INSERT INTO job_metrics (kind, outcome, series, value) VALUES ($1, $2, $3, 1), ($1, $2, $4, $5)
         ON CONFLICT (kind, outcome, series) DO UPDATE SET value = job_metrics.value + EXCLUDED.value",
    )
    .bind(kind)
    .bind(outcome.as_str())
    .bind(series_for(elapsed))
    .bind(SERIES_SUM_MICROS)
    .bind(i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX))
    .execute(ex)
    .await
    .map(|_| ())
}

pub async fn all<'e>(ex: impl PgExecutor<'e>) -> Result<Vec<Row>, sqlx::Error> {
    sqlx::query_as("SELECT kind, outcome, series, value FROM job_metrics").fetch_all(ex).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_lands_in_the_first_bucket_that_holds_it() {
        assert_eq!(series_for(Duration::ZERO), "le_100");
        assert_eq!(series_for(Duration::from_millis(100)), "le_100");
        assert_eq!(series_for(Duration::from_micros(100_001)), "le_500");
        assert_eq!(series_for(Duration::from_secs(300)), "le_300000");
        assert_eq!(series_for(Duration::from_secs(301)), SERIES_OVERFLOW);
    }
}
