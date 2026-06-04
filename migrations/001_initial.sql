CREATE TYPE invoice_state AS ENUM ('open', 'paying', 'paid', 'void', 'uncollectible');
CREATE TYPE payment_status AS ENUM ('processing', 'succeeded', 'failed', 'timed_out');
CREATE TYPE delivery_status AS ENUM ('pending', 'succeeded', 'failed');

CREATE TABLE businesses (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    name        TEXT NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE api_keys (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    business_id  UUID NOT NULL REFERENCES businesses(id),
    key_prefix   TEXT NOT NULL,
    key_hash     TEXT NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    revoked_at   TIMESTAMPTZ
);

CREATE INDEX api_keys_prefix_idx ON api_keys(key_prefix);

CREATE TABLE customers (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    business_id  UUID NOT NULL REFERENCES businesses(id),
    name         TEXT NOT NULL,
    email        TEXT NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE(business_id, email)
);

CREATE INDEX customers_business_idx ON customers(business_id);

CREATE TABLE invoices (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    business_id  UUID NOT NULL REFERENCES businesses(id),
    customer_id  UUID NOT NULL REFERENCES customers(id),
    state        invoice_state NOT NULL DEFAULT 'open',
    total_cents  BIGINT NOT NULL CHECK (total_cents >= 0),
    due_date     DATE NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX invoices_business_idx ON invoices(business_id);
CREATE INDEX invoices_business_state_idx ON invoices(business_id, state);

CREATE TABLE invoice_line_items (
    id                 UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    invoice_id         UUID NOT NULL REFERENCES invoices(id),
    description        TEXT NOT NULL,
    quantity           INTEGER NOT NULL CHECK (quantity > 0),
    unit_amount_cents  BIGINT NOT NULL CHECK (unit_amount_cents > 0),
    amount_cents       BIGINT NOT NULL
);

CREATE INDEX line_items_invoice_idx ON invoice_line_items(invoice_id);

CREATE TABLE payment_attempts (
    id               UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    invoice_id       UUID NOT NULL REFERENCES invoices(id),
    idempotency_key  TEXT NOT NULL,
    card_token       TEXT NOT NULL,
    status           payment_status NOT NULL DEFAULT 'processing',
    psp_reference    TEXT,
    failure_code     TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE(idempotency_key)
);

CREATE INDEX payment_attempts_invoice_idx ON payment_attempts(invoice_id);

CREATE TABLE webhook_endpoints (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    business_id     UUID NOT NULL REFERENCES businesses(id),
    url             TEXT NOT NULL,
    signing_secret  TEXT NOT NULL,
    is_active       BOOLEAN NOT NULL DEFAULT true,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX webhook_endpoints_business_idx ON webhook_endpoints(business_id);

CREATE TABLE webhook_deliveries (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    endpoint_id         UUID NOT NULL REFERENCES webhook_endpoints(id),
    event_type          TEXT NOT NULL,
    event_id            UUID NOT NULL,
    payload             JSONB NOT NULL,
    status              delivery_status NOT NULL DEFAULT 'pending',
    attempt_count       INTEGER NOT NULL DEFAULT 0,
    next_retry_at       TIMESTAMPTZ DEFAULT now(),
    last_attempted_at   TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Partial index: the worker only ever queries pending rows
CREATE INDEX webhook_deliveries_pending_idx
    ON webhook_deliveries(next_retry_at)
    WHERE status = 'pending';
