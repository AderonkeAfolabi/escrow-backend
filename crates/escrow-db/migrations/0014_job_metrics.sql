-- Job run-time totals per kind and outcome, added to by every worker and read by any API instance (#346).
CREATE TABLE job_metrics (
    kind    TEXT   NOT NULL,
    outcome TEXT   NOT NULL,
    series  TEXT   NOT NULL,
    value   BIGINT NOT NULL,
    PRIMARY KEY (kind, outcome, series)
);
