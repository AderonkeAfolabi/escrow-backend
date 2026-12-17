//! Soroban RPC over JSON-RPC 2.0: the wire shapes and a small client.

use crate::{error::ChainError, events::decode_scval};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use stellar_xdr::{Limits, ReadXdr, ScVal, SorobanAuthorizationEntry, SorobanTransactionData};

// ---- call statistics ----

/// Upper bounds of the latency histogram, in milliseconds.
pub const LATENCY_BUCKETS_MS: [u64; 9] = [50, 100, 250, 500, 1_000, 2_500, 5_000, 10_000, 30_000];
pub const SERIES_SUCCESS: &str = "success";
pub const SERIES_ERROR: &str = "error";
pub const SERIES_SUM_MICROS: &str = "sum_micros";

pub fn bucket_series(upper_ms: u64) -> String {
    format!("le_{upper_ms}")
}

/// Calls to one RPC method that have not been persisted yet.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MethodStats {
    pub successes: u64,
    pub errors: u64,
    pub sum_micros: u64,
    /// per bucket, not cumulative; a call slower than every bound is only in `successes`/`errors`
    pub buckets: [u64; LATENCY_BUCKETS_MS.len()],
}

impl MethodStats {
    fn observe(&mut self, ok: bool, took: Duration) {
        *if ok { &mut self.successes } else { &mut self.errors } += 1;
        self.sum_micros += took.as_micros() as u64;
        if let Some(slot) = self.buckets.get_mut(LATENCY_BUCKETS_MS.partition_point(|&ms| Duration::from_millis(ms) < took)) {
            *slot += 1;
        }
    }

    fn merge(&mut self, other: &Self) {
        self.successes += other.successes;
        self.errors += other.errors;
        self.sum_micros += other.sum_micros;
        self.buckets.iter_mut().zip(other.buckets).for_each(|(a, b)| *a += b);
    }
}

/// Process-wide, keyed by method name (a handful of literals), so memory is constant.
static STATS: Mutex<BTreeMap<String, MethodStats>> = Mutex::new(BTreeMap::new());

fn stats() -> MutexGuard<'static, BTreeMap<String, MethodStats>> {
    // counters stay usable even if a holder panicked
    STATS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Hands over everything recorded since the last call.
pub fn take_stats() -> BTreeMap<String, MethodStats> {
    std::mem::take(&mut *stats())
}

/// Puts back what [`take_stats`] returned when it could not be persisted.
pub fn restore_stats(taken: BTreeMap<String, MethodStats>) {
    let mut current = stats();
    for (method, s) in taken {
        current.entry(method).or_default().merge(&s);
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_retries: usize,
    pub initial_delay: Duration,
}

impl RetryPolicy {
    pub const DEFAULT_READ: Self = Self { max_retries: 2, initial_delay: Duration::from_millis(100) };
}

#[derive(Clone)]
pub struct RpcClient {
    http: reqwest::Client,
    url: String,
}

#[derive(Deserialize)]
struct Reply<T> {
    result: Option<T>,
    error: Option<RpcFault>,
}

#[derive(Deserialize)]
struct RpcFault {
    code: i64,
    message: String,
}

impl RpcClient {
    pub fn new(url: &str, timeout: Duration) -> Result<Self, ChainError> {
        let http = reqwest::Client::builder().timeout(timeout).user_agent(escrow_core::USER_AGENT).build().map_err(ChainError::from)?;
        Ok(Self { http, url: url.to_string() })
    }

    pub async fn call<T: DeserializeOwned>(&self, method: &str, params: Value, retry: Option<RetryPolicy>) -> Result<T, ChainError> {
        let max_retries = retry.map_or(0, |p| p.max_retries);
        let mut delay = retry.map_or(Duration::ZERO, |p| p.initial_delay);
        let mut attempt = 0usize;
        loop {
            match self.call_once(method, &params).await {
                Ok(v) => return Ok(v),
                Err(e) if e.is_transient() && attempt < max_retries => {
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Every attempt is counted, retries included: that is what shows a struggling RPC.
    async fn call_once<T: DeserializeOwned>(&self, method: &str, params: &Value) -> Result<T, ChainError> {
        let started = Instant::now();
        let result = self.send(method, params).await;
        stats().entry(method.to_string()).or_default().observe(result.is_ok(), started.elapsed());
        result
    }

    async fn send<T: DeserializeOwned>(&self, method: &str, params: &Value) -> Result<T, ChainError> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let resp = self.http.post(&self.url).json(&body).send().await?;
        let status = resp.status();
        let text = resp.text().await?;
        let reply: Reply<T> =
            serde_json::from_str(&text).map_err(|_| ChainError::Http(format!("{method}: unexpected response (HTTP {status})")))?;
        if let Some(f) = reply.error {
            return Err(ChainError::Rpc { code: f.code, message: f.message });
        }
        reply.result.ok_or_else(|| ChainError::Decode(format!("{method}: empty result")))
    }
}

// ---- wire types ----

#[derive(Deserialize)]
pub struct LatestLedgerWire {
    pub sequence: u32,
}

#[derive(Deserialize)]
pub struct HealthWire {
    #[serde(rename = "protocolVersion")]
    pub protocol_version: u32,
    #[serde(rename = "oldestLedger")]
    pub oldest_ledger: u32,
    #[serde(rename = "latestLedger")]
    pub latest_ledger: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventsWire {
    #[serde(default)]
    pub events: Vec<EventWire>,
    pub cursor: Option<String>,
    pub latest_ledger: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventWire {
    pub id: String,
    pub ledger: u32,
    #[serde(default)]
    pub ledger_closed_at: String,
    #[serde(default)]
    pub tx_hash: String,
    #[serde(default)]
    pub topic: Vec<String>,
    pub value: String,
    #[serde(default = "yes")]
    pub in_successful_contract_call: bool,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimulateWire {
    pub error: Option<String>,
    pub transaction_data: Option<String>,
    pub min_resource_fee: Option<String>,
    pub results: Option<Vec<SimResultWire>>,
    pub restore_preamble: Option<Value>,
}

#[derive(Deserialize)]
pub struct SimResultWire {
    pub auth: Option<Vec<String>>,
    pub xdr: Option<String>,
}

/// A simulation that succeeded, decoded.
#[derive(Debug, Clone)]
pub struct SimulationOk {
    pub transaction_data: SorobanTransactionData,
    pub min_resource_fee: i64,
    pub auth: Vec<SorobanAuthorizationEntry>,
    /// the call's return value (read-only calls use this)
    pub result: Option<ScVal>,
}

/// What the RPC asks us to restore before a call can run: some contract state has been archived.
pub struct RestorePreamble {
    pub transaction_data: SorobanTransactionData,
    pub min_resource_fee: i64,
}

impl SimulateWire {
    /// The restore the simulation asks for, decoded, if any.
    pub fn restore_preamble(&self) -> Result<Option<RestorePreamble>, ChainError> {
        let Some(v) = &self.restore_preamble else { return Ok(None) };
        let data = v
            .get("transactionData")
            .and_then(Value::as_str)
            .ok_or_else(|| ChainError::Decode("restorePreamble has no transactionData".into()))?;
        let fee = v
            .get("minResourceFee")
            .and_then(Value::as_str)
            .unwrap_or("0")
            .parse::<i64>()
            .map_err(|_| ChainError::Decode("bad restore fee".into()))?;
        Ok(Some(RestorePreamble {
            transaction_data: SorobanTransactionData::from_xdr_base64(data, Limits::none())?,
            min_resource_fee: fee,
        }))
    }

    pub fn into_ok(self) -> Result<SimulationOk, ChainError> {
        if let Some(e) = self.error {
            return Err(ChainError::Simulation(e));
        }
        if self.restore_preamble.is_some() {
            return Err(ChainError::Archived);
        }
        let data = self.transaction_data.ok_or_else(|| ChainError::Decode("simulation had no transactionData".into()))?;
        let transaction_data = SorobanTransactionData::from_xdr_base64(data, Limits::none())?;
        let min_resource_fee =
            self.min_resource_fee.as_deref().unwrap_or("0").parse::<i64>().map_err(|_| ChainError::Decode("bad minResourceFee".into()))?;
        let first = self.results.and_then(|r| r.into_iter().next());
        let auth = first
            .as_ref()
            .and_then(|r| r.auth.as_ref())
            .map(|a| {
                a.iter()
                    .map(|x| SorobanAuthorizationEntry::from_xdr_base64(x, Limits::none()).map_err(ChainError::from))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        let result = first.and_then(|r| r.xdr).map(|x| decode_scval(&x)).transpose()?;
        Ok(SimulationOk { transaction_data, min_resource_fee, auth, result })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendWire {
    pub status: String,
    #[serde(default)]
    pub hash: String,
    pub error_result_xdr: Option<String>,
}

#[derive(Deserialize)]
pub struct GetTxWire {
    pub status: String,
}

#[derive(Deserialize)]
pub struct LedgerEntriesWire {
    pub entries: Option<Vec<LedgerEntryWire>>,
}

#[derive(Deserialize)]
pub struct LedgerEntryWire {
    pub xdr: String,
}

/// Human-readable reason from a `TransactionResult` (e.g. `TxBadSeq`), when it can be decoded.
pub fn describe_tx_error(error_result_b64: Option<&str>) -> String {
    let Some(b64) = error_result_b64 else {
        return "rejected".into();
    };
    STANDARD
        .decode(b64)
        .ok()
        .and_then(|b| stellar_xdr::TransactionResult::from_xdr(b, Limits::none()).ok())
        .map_or_else(|| "rejected".into(), |r| r.result.name().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use stellar_xdr::WriteXdr;

    fn b64<T: WriteXdr>(v: &T) -> String {
        v.to_xdr_base64(Limits::none()).unwrap()
    }

    #[test]
    fn a_failed_simulation_keeps_the_contract_error() {
        let w: SimulateWire = serde_json::from_value(json!({ "error": "HostError: Error(Contract, #9)" })).unwrap();
        let e = w.into_ok().unwrap_err();
        assert_eq!(e.contract_error(), Some("IssueAlreadyFunded"));
    }

    #[test]
    fn archived_state_is_reported_not_papered_over() {
        let w: SimulateWire = serde_json::from_value(json!({ "restorePreamble": { "minResourceFee": "1" } })).unwrap();
        assert!(matches!(w.into_ok(), Err(ChainError::Archived)));
    }

    #[test]
    fn a_good_simulation_decodes_data_fee_auth_and_result() {
        let data = SorobanTransactionData::default();
        let w: SimulateWire = serde_json::from_value(json!({
            "transactionData": b64(&data),
            "minResourceFee": "58181",
            "results": [{ "auth": [], "xdr": b64(&ScVal::U64(7)) }]
        }))
        .unwrap();
        let ok = w.into_ok().unwrap();
        assert_eq!(ok.min_resource_fee, 58181);
        assert_eq!(ok.result, Some(ScVal::U64(7)));
        assert!(ok.auth.is_empty());
    }

    #[test]
    fn corrupt_simulation_data_is_an_error() {
        let w: SimulateWire = serde_json::from_value(json!({ "transactionData": "!!!", "minResourceFee": "1" })).unwrap();
        assert!(w.into_ok().is_err());
        let w: SimulateWire = serde_json::from_value(json!({})).unwrap();
        assert!(w.into_ok().is_err());
    }

    #[test]
    fn events_wire_tolerates_missing_optional_fields() {
        let w: EventsWire = serde_json::from_value(json!({
            "latestLedger": 10, "cursor": "c",
            "events": [{ "id": "1-1", "ledger": 5, "value": "AAAA" }]
        }))
        .unwrap();
        assert!(w.events[0].in_successful_contract_call);
        assert!(w.events[0].topic.is_empty());
        let none: EventsWire = serde_json::from_value(json!({ "latestLedger": 1 })).unwrap();
        assert!(none.events.is_empty() && none.cursor.is_none());
    }

    #[test]
    fn call_statistics_bucket_by_latency_and_survive_a_failed_save() {
        let mut s = MethodStats::default();
        s.observe(true, Duration::from_millis(50));
        s.observe(false, Duration::from_millis(51));
        s.observe(true, Duration::from_secs(60));
        assert_eq!((s.successes, s.errors), (2, 1));
        assert_eq!(s.buckets[..3], [1, 1, 0], "a bound is inclusive");
        assert_eq!(s.buckets.iter().sum::<u64>(), 2, "slower than every bound is only in +Inf");

        restore_stats(BTreeMap::from([("test.method".to_string(), s.clone())]));
        assert_eq!(take_stats().remove("test.method"), Some(s));
    }

    #[test]
    fn describes_known_and_unknown_tx_errors() {
        assert_eq!(describe_tx_error(None), "rejected");
        assert_eq!(describe_tx_error(Some("not base64 xdr")), "rejected");
        let r = stellar_xdr::TransactionResult {
            fee_charged: 100,
            result: stellar_xdr::TransactionResultResult::TxBadSeq,
            ext: stellar_xdr::TransactionResultExt::V0,
        };
        assert_eq!(describe_tx_error(Some(&b64(&r))), "TxBadSeq");
    }
}
