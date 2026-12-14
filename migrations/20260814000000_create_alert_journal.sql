CREATE TABLE alert_journal_state (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    cursor_key bytea NOT NULL DEFAULT (uuid_send(gen_random_uuid()) || uuid_send(gen_random_uuid())),
    lease_owner uuid,
    lease_until timestamptz,
    last_attempt timestamptz,
    last_source_at timestamptz,
    seeded boolean NOT NULL DEFAULT false,
    coverage_gap boolean NOT NULL DEFAULT false,
    sequence bigint NOT NULL DEFAULT 0
);

INSERT INTO alert_journal_state DEFAULT VALUES;

CREATE TABLE alert_journal_episodes (
    episode text PRIMARY KEY,
    alert jsonb NOT NULL,
    observed_at timestamptz NOT NULL,
    missing smallint NOT NULL CHECK (missing BETWEEN 0 AND 2),
    closed boolean NOT NULL
);

CREATE TABLE alert_journal_transitions (
    sequence bigint PRIMARY KEY,
    id uuid NOT NULL UNIQUE DEFAULT gen_random_uuid(),
    kind text NOT NULL,
    alert jsonb,
    observed_at timestamptz NOT NULL,
    recorded_at timestamptz NOT NULL,
    notify boolean NOT NULL
);

CREATE INDEX alert_journal_transition_episode
    ON alert_journal_transitions ((alert->>'episode'), sequence DESC)
    WHERE alert IS NOT NULL;
