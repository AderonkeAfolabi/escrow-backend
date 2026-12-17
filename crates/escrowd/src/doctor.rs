//! `escrowd doctor`: every dependency, checked, with what to do about a problem.

use crate::runtime;
use anyhow::Result;
use escrow_chain::{ChainError, ChainReader, ReleaseSigner, TokenInfo};
use escrow_core::config::{Config, GithubAppConfig, Network};
use escrow_db::webhooks;
use escrow_github::{GithubApi, GithubClient, GithubClientConfig};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok,
    Warn,
    Fail,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }

    fn mark(self) -> &'static str {
        match self {
            Self::Ok => "  ok  ",
            Self::Warn => " warn ",
            Self::Fail => " FAIL ",
        }
    }
}

struct Check {
    status: Status,
    name: String,
    detail: String,
    fix: Option<String>,
}

struct Report {
    checks: Vec<Check>,
}

impl Report {
    fn new() -> Self {
        Self { checks: Vec::new() }
    }

    fn ok(&mut self, name: &str, detail: impl Into<String>) {
        self.checks.push(Check { status: Status::Ok, name: name.into(), detail: detail.into(), fix: None });
    }

    fn add(&mut self, status: Status, name: &str, detail: impl Into<String>, fix: Option<impl Into<String>>) {
        self.checks.push(Check { status, name: name.into(), detail: detail.into(), fix: fix.map(Into::into) });
    }

    fn failed_count(&self) -> usize {
        self.checks.iter().filter(|c| c.status == Status::Fail).count()
    }

    fn to_json_value(&self) -> Value {
        Value::Array(
            self.checks
                .iter()
                .map(|c| {
                    json!({
                        "name": c.name,
                        "status": c.status.as_str(),
                        "detail": c.detail,
                        "fix": c.fix,
                    })
                })
                .collect(),
        )
    }

    fn format_human(&self) -> String {
        let mut out = String::new();
        for c in &self.checks {
            let mark = c.status.mark();
            match &c.fix {
                Some(fix) => out.push_str(&format!("[{mark}] {:<14} {} — {fix}\n", c.name, c.detail)),
                None => out.push_str(&format!("[{mark}] {:<14} {}\n", c.name, c.detail)),
            }
        }
        out
    }

    fn format_json(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(&self.to_json_value())?)
    }
}

fn check_metrics(r: &mut Report, token: Option<&str>) {
    match token {
        Some(_) => r.ok("metrics", "METRICS_TOKEN set: /metrics requires a bearer token"),
        None => r.add(
            Status::Warn,
            "metrics",
            "METRICS_TOKEN unset: /metrics is public and exposes bounty, payout and job counts",
            Some("Set METRICS_TOKEN to require Authorization: Bearer <token> on /metrics."),
        ),
    }
}

/// `lookup` is the contract's answer for this token, or `None` when the contract could not be read at all.
fn check_token(r: &mut Report, symbol: &str, id: &str, lookup: Option<Result<Option<TokenInfo>, ChainError>>) {
    let name = format!("{symbol} token");
    let short = &id[..id.len().min(8)];
    match lookup {
        _ if id.is_empty() => r.add(
            Status::Warn,
            &name,
            format!("TOKEN_{symbol}_CONTRACT_ID is not set: `/bounty … {symbol}` is refused"),
            Some(format!("Set TOKEN_{symbol}_CONTRACT_ID.")),
        ),
        None => r.add(Status::Warn, &name, format!("{short}… not verified: the contract was not read"), None::<String>),
        Some(Ok(Some(_))) => r.ok(&name, format!("{short}… allowlisted on the contract")),
        Some(Ok(None)) => r.add(
            Status::Warn,
            &name,
            format!("{short}… is not allowlisted on the contract: funding with it will be rejected"),
            Some(format!("Fix TOKEN_{symbol}_CONTRACT_ID or allowlist the token (set_token).")),
        ),
        Some(Err(e)) => r.add(
            Status::Warn,
            &name,
            format!("{short}… could not be checked: {e}"),
            Some("Check that the contract is up to date and Stellar RPC is healthy."),
        ),
    }
}

/// Proves the App ID and private key work. Only the slug, permissions and counts are reported, never a token.
async fn check_github(r: &mut Report, app: &GithubAppConfig) {
    let fix = Some("Check GITHUB_APP_ID and GITHUB_APP_PRIVATE_KEY.");
    let gh = match GithubClient::new(GithubClientConfig::new(&app.app_id, &app.private_key)) {
        Ok(gh) => gh,
        Err(e) => return r.add(Status::Fail, "github app", e.to_string(), fix),
    };
    let info = match gh.app().await {
        Ok(info) => info,
        Err(e) => return r.add(Status::Fail, "github app", e.to_string(), fix),
    };
    let permissions = info.permissions.iter().map(|(k, v)| format!("{k}:{v}")).collect::<Vec<_>>().join(", ");
    match gh.list_installations().await {
        Ok(i) => {
            r.ok("github app", format!("authenticated as {}; permissions [{permissions}]; installed on {} account(s)", info.slug, i.len()))
        }
        Err(e) => r.add(Status::Fail, "github app", e.to_string(), fix),
    }
}

pub async fn run(cfg: Config, as_json: bool) -> Result<()> {
    let mut r = Report::new();
    r.ok("configuration", format!("valid ({:?}, contract {}…)", cfg.network, &cfg.contract_id[..8]));
    r.ok("log level", cfg.log_level.to_string());
    r.ok("log format", cfg.log_format.as_str());
    check_metrics(&mut r, cfg.metrics_token.as_deref());

    // Show configuration warnings
    for warning in &cfg.warnings {
        r.add(Status::Warn, "configuration", warning.clone(), None::<String>);
    }

    let mut chain = None;
    // The GitHub App is checked on its own below, so a bad key is not reported as a database failure.
    match runtime::connect(Config { github: None, ..cfg.clone() }, false).await {
        Err(e) => r.add(Status::Fail, "database", format!("{e:#}"), Some("Check DATABASE_URL and that Postgres is running.")),
        Ok(rt) => {
            let migrated: Result<i64, _> =
                sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE success").fetch_one(&rt.db.pool).await;
            match migrated {
                Ok(n) if n > 0 => r.ok("database", format!("connected, {n} migration(s) applied")),
                _ => r.add(
                    Status::Warn,
                    "database",
                    "connected, but no migrations applied yet",
                    Some("Run `escrowd migrate` (or start with AUTO_MIGRATE on)."),
                ),
            }

            match rt.chain.latest_ledger().await {
                Err(e) => r.add(Status::Fail, "stellar rpc", format!("{e}"), Some("Check STELLAR_RPC_URL.")),
                Ok(tip) => {
                    r.ok("stellar rpc", format!("reachable, ledger {tip}"));
                    match rt.chain.get_config().await {
                        Err(e) => r.add(
                            Status::Fail,
                            "contract",
                            format!("cannot read the contract: {e}"),
                            Some("Check that BOUNTY_CONTRACT_ID is right for this network."),
                        ),
                        Ok(c) => {
                            chain = Some(rt.chain.clone());
                            // there is no local arbiter setting to compare with: the arbiter signs in their own wallet
                            let detail = format!(
                                "fee {:.2}%, refund grace {} h, arbiter {}, relayer {}",
                                f64::from(c.fee_bps) / 100.0,
                                c.grace_secs / 3600,
                                c.arbiter,
                                c.relayer
                            );
                            if c.paused {
                                r.add(
                                    Status::Warn,
                                    "contract",
                                    format!("{detail} — PAUSED: new funding is blocked"),
                                    Some("Unpause the contract to resume new funding."),
                                );
                            } else {
                                r.ok("contract", detail);
                            }
                            match &rt.relayer {
                                None => r.add(
                                    Status::Warn,
                                    "relayer",
                                    format!(
                                        "no RELAYER_SECRET to compare with the contract's relayer {}: automatic payouts are off",
                                        c.relayer
                                    ),
                                    Some("Set RELAYER_SECRET to enable automatic payouts."),
                                ),
                                Some(rel) => {
                                    let (addr, bal) = (rel.address(), rel.balance_xlm().await);
                                    if addr != c.relayer {
                                        r.add(
                                            Status::Fail,
                                            "relayer",
                                            format!(
                                                "{addr} is not the relayer registered in the contract ({}). Payouts would be rejected.",
                                                c.relayer
                                            ),
                                            Some("Update RELAYER_SECRET or register this address in the contract."),
                                        );
                                    } else {
                                        match bal {
                                            Ok(b) if b >= cfg.relayer_min_xlm_alert => {
                                                r.ok("relayer", format!("{}… matches the contract, balance {b:.2} XLM", &addr[..8]))
                                            }
                                            Ok(b) => r.add(
                                                Status::Warn,
                                                "relayer",
                                                format!(
                                                    "{}…, balance {b:.2} XLM is below the alert level ({})",
                                                    &addr[..8],
                                                    cfg.relayer_min_xlm_alert
                                                ),
                                                Some("Top up the relayer account with XLM."),
                                            ),
                                            Err(e) => r.add(
                                                Status::Fail,
                                                "relayer",
                                                format!("registered, but its account cannot be read: {e}"),
                                                Some("Fund the relayer account on Stellar."),
                                            ),
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if let Ok(Some(cur)) = webhooks::get_cursor(&rt.db.pool, escrow_engine::indexer::CURSOR_ID).await {
                        let lag = i64::from(tip) - i64::from(cur.ledger);
                        if lag <= 60 {
                            r.ok("indexer", format!("at ledger {} ({lag} behind)", cur.ledger));
                        } else {
                            r.add(
                                Status::Warn,
                                "indexer",
                                format!("at ledger {} ({lag} behind)", cur.ledger),
                                Some("Check that the worker is running and Stellar RPC is healthy."),
                            );
                        }
                    } else {
                        r.add(
                            Status::Warn,
                            "indexer",
                            "has not run yet (no cursor)",
                            Some("Start the worker (`escrowd worker` or `escrowd all`)."),
                        );
                    }
                }
            }

            if cfg.github.is_none() {
                let waiting = match escrow_engine::jobs::count_waiting_for_github(&rt.db.pool).await {
                    Ok(n) => format!("; {n} job(s) waiting for it"),
                    Err(_) => String::new(),
                };
                r.add(
                    Status::Warn,
                    "github app",
                    format!("not configured: no webhooks, comments or sign-in{waiting}"),
                    Some("See docs/GITHUB_APP.md."),
                );
            }
        }
    }

    if let Some(app) = &cfg.github {
        check_github(&mut r, app).await;
    }
    for (symbol, id) in [("USDC", &cfg.token_usdc), ("XLM", &cfg.token_xlm)] {
        let lookup = match &chain {
            Some(chain) if !id.is_empty() => Some(chain.get_token(id).await),
            _ => None,
        };
        check_token(&mut r, symbol, id, lookup);
    }
    if cfg.anthropic_api_key.is_some() {
        r.ok("ai review", format!("enabled ({})", cfg.ai_model));
    } else {
        r.add(
            Status::Warn,
            "ai review",
            "off: no ANTHROPIC_API_KEY (reviews are optional and never affect payouts)",
            Some("Set ANTHROPIC_API_KEY to enable optional AI reviews."),
        );
    }
    if cfg.network == Network::Mainnet && !cfg.api_public_url.starts_with("https://") {
        r.add(
            Status::Fail,
            "urls",
            "mainnet needs an https API_PUBLIC_URL (cookies must be Secure)",
            Some("Set API_PUBLIC_URL to an https:// URL."),
        );
    } else if !cfg.api_public_url.starts_with("https://") && !cfg.api_public_url.contains("localhost") {
        r.add(
            Status::Warn,
            "urls",
            "API_PUBLIC_URL is plain http on a public host: sessions are not protected in transit",
            Some("Serve the API over https:// and update API_PUBLIC_URL."),
        );
    } else {
        r.ok("urls", format!("{} / {}", cfg.api_public_url, cfg.web_public_url));
    }
    if cfg.admin_github_ids.is_empty() {
        r.add(
            Status::Warn,
            "admins",
            "ADMIN_GITHUB_IDS is empty: nobody can use the dispute/admin tools",
            Some("Set ADMIN_GITHUB_IDS to at least one GitHub user ID."),
        );
    }

    if as_json {
        println!("{}", r.format_json()?);
    } else {
        print!("{}", r.format_human());
    }
    let failed = r.failed_count();
    if failed > 0 {
        anyhow::bail!("{failed} check(s) failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_output_has_one_object_per_check_with_expected_keys() {
        let mut r = Report::new();
        r.ok("configuration", "valid (Testnet, contract CABC1234…)");
        r.add(Status::Warn, "admins", "ADMIN_GITHUB_IDS is empty", Some("Set ADMIN_GITHUB_IDS."));
        r.add(Status::Fail, "database", "connection refused", Some("Check DATABASE_URL."));

        let raw = r.format_json().unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        let arr = parsed.as_array().expect("doctor --json must output a JSON array");
        assert_eq!(arr.len(), 3);

        for item in arr {
            let obj = item.as_object().expect("each check must be a JSON object");
            assert_eq!(obj.len(), 4);
            assert!(obj.contains_key("name"));
            assert!(obj.contains_key("status"));
            assert!(obj.contains_key("detail"));
            assert!(obj.contains_key("fix"));
        }

        assert_eq!(
            arr[0],
            json!({ "name": "configuration", "status": "ok", "detail": "valid (Testnet, contract CABC1234…)", "fix": null })
        );
        assert_eq!(
            arr[1],
            json!({ "name": "admins", "status": "warn", "detail": "ADMIN_GITHUB_IDS is empty", "fix": "Set ADMIN_GITHUB_IDS." })
        );
        assert_eq!(arr[2], json!({ "name": "database", "status": "fail", "detail": "connection refused", "fix": "Check DATABASE_URL." }));
        assert_eq!(r.failed_count(), 1);
    }

    #[test]
    fn tokens_are_warned_about_unless_the_contract_allowlists_them() {
        let mut r = Report::new();
        let limits = TokenInfo { min_amount: 1, max_amount: 2, fee_bps: None };
        check_token(&mut r, "XLM", "CDLZFC3SXXXX", Some(Ok(Some(limits))));
        check_token(&mut r, "USDC", "CUNKNOWNXXXX", Some(Ok(None)));
        check_token(&mut r, "USDC", "CUNKNOWNXXXX", Some(Err(ChainError::Busy)));
        check_token(&mut r, "USDC", "CUNKNOWNXXXX", None);
        check_token(&mut r, "USDC", "", None);
        let statuses: Vec<_> = r.checks.iter().map(|c| c.status).collect();
        assert_eq!(statuses, [Status::Ok, Status::Warn, Status::Warn, Status::Warn, Status::Warn]);
        assert!(r.checks[1].detail.contains("not allowlisted"));
        assert!(r.checks[4].detail.contains("is not set"));
    }

    #[tokio::test]
    async fn a_malformed_app_key_fails_the_github_check_without_echoing_it() {
        let app = GithubAppConfig {
            app_id: "1".into(),
            slug: "app".into(),
            private_key: "LEAKkey".into(),
            client_id: "id".into(),
            client_secret: "secret".into(),
        };
        let mut r = Report::new();
        check_github(&mut r, &app).await;
        assert_eq!((r.checks[0].status, r.checks[0].name.as_str()), (Status::Fail, "github app"));
        assert!(!r.format_human().contains("LEAK"));
    }

    #[test]
    fn public_metrics_are_warned_about() {
        let mut public = Report::new();
        check_metrics(&mut public, None);
        let row = &public.checks[0];
        assert_eq!((row.status, row.name.as_str()), (Status::Warn, "metrics"));
        assert!(row.detail.contains("/metrics is public"));
        assert_eq!(public.failed_count(), 0);

        let mut private = Report::new();
        check_metrics(&mut private, Some("secret"));
        assert_eq!((private.checks[0].status, private.checks[0].name.as_str()), (Status::Ok, "metrics"));
    }
}
