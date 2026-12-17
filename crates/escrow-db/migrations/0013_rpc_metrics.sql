-- Soroban RPC call totals, added to by the API and worker processes (#345).
CREATE TABLE rpc_metrics (
    method TEXT   NOT NULL,
    series TEXT   NOT NULL,
    value  BIGINT NOT NULL,
    PRIMARY KEY (method, series)
);
