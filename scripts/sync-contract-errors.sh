#!/usr/bin/env bash
# Vendors contracts/bounty_escrow/src/errors.rs from Soroban-escrow/escrow-contracts at a pinned commit.
# Usage: scripts/sync-contract-errors.sh [<ref>]   (branch, tag or commit; default: the head of the contracts repo)
# Prints how the contract's codes differ from CONTRACT_ERRORS. Then update the table in
# crates/escrow-core/src/contract_errors.rs and run:
#   cargo test -p escrow-core --test contract_errors_sync
set -euo pipefail

repo=Soroban-escrow/escrow-contracts
root="$(cd "$(dirname "$0")/.." && pwd)"
dir="$root/crates/escrow-core/tests/fixtures"
table="$root/crates/escrow-core/src/contract_errors.rs"
ref="${1:-HEAD}"

sha="$(gh api "repos/$repo/commits/$ref" -q .sha)"
[[ "$sha" =~ ^[0-9a-f]{40}$ ]] || { echo "could not resolve ref to a commit: $ref" >&2; exit 1; }

# download to a temporary file so a failed request leaves the fixtures untouched
tmp="$(mktemp)"
trap 'rm -f "$tmp"' EXIT
gh api -H "Accept: application/vnd.github.raw" "repos/$repo/contents/contracts/bounty_escrow/src/errors.rs?ref=$sha" >"$tmp"
cp "$tmp" "$dir/bounty_escrow_errors.rs.txt"
echo "$sha" >"$dir/bounty_escrow_errors.commit"
echo "Vendored errors.rs at $sha"

contract_codes() {
  sed -nE 's/^[[:space:]]*([A-Za-z0-9_]+)[[:space:]]*=[[:space:]]*([0-9]+),.*/\2 \1/p' "$tmp" | sort -n
}
table_codes() {
  tr -d '\r\n' <"$table" | grep -oE '\([[:space:]]*[0-9]+,[[:space:]]*"[A-Za-z0-9_]+"' |
    sed -E 's/\([[:space:]]*([0-9]+),[[:space:]]*"([^"]+)"/\1 \2/' | sort -n
}

echo "Differences (- CONTRACT_ERRORS, + contract):"
if diff -u <(table_codes) <(contract_codes) >"$tmp.diff"; then
  echo "  none"
else
  tail -n +3 "$tmp.diff"
fi
rm -f "$tmp.diff"
