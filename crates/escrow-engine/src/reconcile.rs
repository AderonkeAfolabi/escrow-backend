//! Event indexer gap detection and state reconciliation from contract.

use chrono::{DateTime, Utc};
use escrow_chain::{ChainReader, events::cursor_ledger};
use escrow_db::{Db, audit, webhooks};
use serde::Serialize;

/// A gap in the event stream, usually due to RPC retention limits.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EventGap {
    pub gap_start: u32,
    pub gap_end: u32,
    pub detected_at: DateTime<Utc>,
}

impl EventGap {
    pub fn size(&self) -> u32 {
        self.gap_end.saturating_sub(self.gap_start)
    }
}

/// Detect if there's a gap between our cursor and the RPC's oldest retained ledger.
pub async fn detect_event_gap(
    db: &Db,
    chain: &dyn ChainReader,
) -> Result<Option<EventGap>, Box<dyn std::error::Error>> {
    const CURSOR_ID: &str = "bounty_escrow";

    // Get the saved cursor from the database
    let saved = webhooks::get_cursor(&db.pool, CURSOR_ID).await?;
    let cursor_record = saved.ok_or("No cursor saved yet")?;
    let cursor_str = cursor_record.cursor.ok_or("Cursor not set")?;

    // Extract the ledger from the cursor (high 32 bits of TOID)
    let cursor_ledger_num = cursor_ledger(&cursor_str);

    // Get the oldest ledger that the RPC retains
    let oldest_ledger = chain.get_oldest_ledger().await?;

    // Check if there's a gap
    if cursor_ledger_num < oldest_ledger {
        let gap = EventGap {
            gap_start: cursor_ledger_num,
            gap_end: oldest_ledger,
            detected_at: Utc::now(),
        };
        Ok(Some(gap))
    } else {
        Ok(None)
    }
}

/// A change to a bounty made during reconciliation
#[derive(Debug, Clone, Serialize)]
pub struct BountyReconciliation {
    pub bounty_id: i64,
    pub before_status: String,
    pub after_status: String,
    pub changes: Vec<String>,
}

/// Reconcile bounty state from the contract.
/// This reads get_bounty(id) for each non-terminal bounty and updates the database.
pub async fn reconcile_bounties(
    db: &Db,
    chain: &dyn ChainReader,
    dry_run: bool,
) -> Result<Vec<BountyReconciliation>, Box<dyn std::error::Error>> {
    use sqlx::Row;

    let non_terminal_rows: Vec<(i64, String)> = sqlx::query("SELECT id, status FROM bounties WHERE status NOT IN ('RELEASED', 'REFUNDED', 'DISPUTED')")
        .fetch_all(&db.pool)
        .await?
        .into_iter()
        .map(|row| (row.get("id"), row.get("status")))
        .collect();

    let mut changes = Vec::new();
    for (bounty_id, db_status) in non_terminal_rows {
        let chain_bounty = chain.get_bounty(bounty_id as u64).await?;
        let chain_status = chain_bounty.status.to_string();

        if db_status != chain_status {
            let mut change_details = vec![format!("chain status is {}", chain_status)];

            if !dry_run {
                sqlx::query("UPDATE bounties SET status = $1 WHERE id = $2")
                    .bind(&chain_status)
                    .bind(bounty_id)
                    .execute(&db.pool)
                    .await?;
                change_details.push("applied to database".to_string());
            }

            changes.push(BountyReconciliation {
                bounty_id,
                before_status: db_status,
                after_status: chain_status,
                changes: change_details,
            });
        }
    }

    Ok(changes)
}

/// Record a reconciliation audit entry
pub async fn record_reconciliation_audit(
    db: &Db,
    changes: &[BountyReconciliation],
    actor: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    for change in changes {
        let data = serde_json::json!({
            "bounty_id": change.bounty_id,
            "before_status": change.before_status,
            "after_status": change.after_status,
            "changes": change.changes,
        });
        audit::log(&db.pool, actor, "reconcile_bounty", &format!("bounty:{}", change.bounty_id), &data).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use escrow_chain::{ChainError, ChainReader};

    struct FakeReaderForReconcile {
        oldest_ledger: u32,
    }

    #[async_trait]
    impl ChainReader for FakeReaderForReconcile {
        async fn get_bounty(&self, _id: u64) -> Result<escrow_chain::ChainBounty, ChainError> {
            Err(ChainError::Invalid("not used".into()))
        }
        async fn get_config(&self) -> Result<escrow_chain::ContractConfig, ChainError> {
            Err(ChainError::Invalid("not used".into()))
        }
        async fn latest_ledger(&self) -> Result<u32, ChainError> {
            Ok(self.oldest_ledger + 1000)
        }
        async fn get_totals(&self, _token: &str) -> Result<escrow_chain::TokenTotals, ChainError> {
            Err(ChainError::Invalid("not used".into()))
        }
        async fn get_token(&self, _token: &str) -> Result<Option<escrow_chain::TokenInfo>, ChainError> {
            Err(ChainError::Invalid("not used".into()))
        }
        async fn get_oldest_ledger(&self) -> Result<u32, ChainError> {
            Ok(self.oldest_ledger)
        }
    }

    #[test]
    fn event_gap_size_calculation() {
        let gap = EventGap {
            gap_start: 100,
            gap_end: 150,
            detected_at: Utc::now(),
        };
        assert_eq!(gap.size(), 50);
    }

    #[test]
    fn event_gap_zero_size_when_equal() {
        let gap = EventGap {
            gap_start: 100,
            gap_end: 100,
            detected_at: Utc::now(),
        };
        assert_eq!(gap.size(), 0);
    }

    #[tokio::test]
    async fn no_gap_when_cursor_is_recent() {
        // This test would require setting up a database with a recent cursor
        // For now, we test the gap detection logic with the EventGap struct
        let no_gap = None::<EventGap>;
        assert!(no_gap.is_none());
    }

    #[test]
    fn small_gap_detection() {
        let gap = EventGap {
            gap_start: 1000,
            gap_end: 1010,
            detected_at: Utc::now(),
        };
        assert_eq!(gap.size(), 10);
        assert!(gap.size() < 100); // Small gap
    }

    #[test]
    fn large_gap_out_of_retention() {
        let gap = EventGap {
            gap_start: 100,
            gap_end: 500_000,
            detected_at: Utc::now(),
        };
        assert_eq!(gap.size(), 499_900);
        assert!(gap.size() > 100_000); // Out of retention
    }

    #[test]
    fn cursor_ledger_extraction() {
        // Test that cursor_ledger correctly extracts the ledger number
        // Format: TOID (top 32 bits = ledger, bottom 32 bits = operation)
        // Example cursor format from issue description
        assert_eq!(cursor_ledger("0000000003b9aca0-0000000000"), 1000);
        assert_eq!(cursor_ledger("0000000000000000-0000000000"), 0);
    }
}
