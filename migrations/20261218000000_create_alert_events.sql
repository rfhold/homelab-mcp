-- Serializing the writers keeps cursor order identical to commit order.
CREATE TABLE homelab.event_state (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    head bigint NOT NULL DEFAULT 0,
    floor bigint NOT NULL DEFAULT 0,
    floor_received_at timestamptz,
    last_received_at timestamptz,
    CHECK (head >= floor AND floor >= 0)
);
INSERT INTO homelab.event_state DEFAULT VALUES;

CREATE TABLE homelab.grafana_deliveries (
    digest bytea PRIMARY KEY,
    sequence bigint GENERATED ALWAYS AS IDENTITY UNIQUE,
    received_at timestamptz NOT NULL,
    first_event bigint,
    notification jsonb NOT NULL
);
CREATE INDEX grafana_deliveries_age ON homelab.grafana_deliveries (received_at, first_event)
    WHERE first_event IS NOT NULL;

CREATE TABLE homelab.alert_events (
    id bigint PRIMARY KEY,
    delivery bytea NOT NULL REFERENCES homelab.grafana_deliveries(digest) ON DELETE CASCADE,
    identity bytea UNIQUE NOT NULL,
    alert jsonb NOT NULL
);
CREATE INDEX alert_events_delivery ON homelab.alert_events (delivery);
