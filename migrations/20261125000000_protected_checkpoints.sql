-- A closed epoch never reopens. Only the trusted supervisor path can attach
-- an observation; a clean shutdown has its own, distinct terminal state.
CREATE TABLE checkpoint_runtime_epochs (
    epoch TEXT PRIMARY KEY,
    state TEXT NOT NULL CHECK (state IN ('active', 'orderly_excluded', 'supervisor_excluded')),
    registration TEXT,
    excluded_at TIMESTAMPTZ,
    CHECK ((state = 'active') = (excluded_at IS NULL)),
    CHECK (state <> 'supervisor_excluded' OR registration IS NOT NULL)
);

-- TEXT preserves the exact serialized protected source and checkpoint. The
-- checkpoint itself is embedded in data, so one insert commits both.
CREATE TABLE checkpoint_resume_envelopes (
    owner_key TEXT NOT NULL,
    source_run_id TEXT NOT NULL,
    checkpoint_id TEXT NOT NULL UNIQUE,
    source_epoch TEXT NOT NULL REFERENCES checkpoint_runtime_epochs (epoch),
    revision TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    data TEXT NOT NULL,
    cancelled BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (owner_key, source_run_id, checkpoint_id)
);

CREATE TABLE checkpoint_resume_claims (
    owner_key TEXT NOT NULL,
    source_run_id TEXT NOT NULL,
    checkpoint_id TEXT NOT NULL,
    executor_epoch TEXT NOT NULL REFERENCES checkpoint_runtime_epochs (epoch),
    data TEXT NOT NULL,
    PRIMARY KEY (owner_key, source_run_id),
    FOREIGN KEY (owner_key, source_run_id, checkpoint_id)
        REFERENCES checkpoint_resume_envelopes (owner_key, source_run_id, checkpoint_id)
);

CREATE TABLE supervisor_challenges (
    id TEXT PRIMARY KEY,
    epoch TEXT NOT NULL REFERENCES checkpoint_runtime_epochs (epoch),
    data TEXT NOT NULL,
    generation BIGINT NOT NULL DEFAULT 1,
    observation TEXT,
    consumed_at TIMESTAMPTZ,
    CHECK ((generation = 1 AND observation IS NULL AND consumed_at IS NULL)
        OR (generation = 2 AND observation IS NOT NULL AND consumed_at IS NOT NULL))
);
