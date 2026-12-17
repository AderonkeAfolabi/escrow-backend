-- Store audit chain verification results for operator visibility
CREATE TABLE audit_verification_results (
  id                BIGSERIAL PRIMARY KEY,
  verified_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
  status            TEXT NOT NULL CHECK (status IN ('ok', 'failed')),
  error_message     TEXT,
  details           JSONB NOT NULL DEFAULT '{}'
);

-- Keep only the most recent result for quick lookup
CREATE UNIQUE INDEX audit_verification_latest ON audit_verification_results ((true)) WHERE verified_at = (SELECT max(verified_at) FROM audit_verification_results);
