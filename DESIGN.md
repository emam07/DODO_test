# DESIGN.md — Invoice & Payment Service

> This document is the primary design artifact for the Dodo Payments take-home. It is written
> before implementation begins and describes the exact system I built — the decisions I made,
> the things I ruled out, and why. Where I deliberated, I say so.

---

## Quick Orientation

The service is a minimal billing backend: businesses create invoices for their customers,
customers pay those invoices via a card token, and the business gets a signed webhook for
every meaningful state change. There is one currency (USD), one auth model (API keys), and one
external dependency (the mock PSP I also built).

**Stack:** Rust + Axum, PostgreSQL with SQLx, Tokio for async, Reqwest for PSP calls.
The mock PSP is a second binary in the same repo. Everything runs via `docker compose up`.

I chose Rust because the concurrency model maps well to what this service needs: async I/O
without shared mutable state, explicit error handling, and zero-cost abstractions for
the kind of tight data-layer code that payment systems live or die by. Axum specifically
because it composes well with Tower middleware and has the clearest extraction model for
typed request bodies and headers.

---

## 1. Data Model

### Tables

**`businesses`**
| Column | Type | Notes |
|---|---|---|
| `id` | UUID PK | v7 (time-ordered, index-friendly) |
| `name` | TEXT NOT NULL | Display name |
| `created_at` | TIMESTAMPTZ | |

**`api_keys`** — separate from businesses to support rotation
| Column | Type | Notes |
|---|---|---|
| `id` | UUID PK | |
| `business_id` | UUID FK → businesses | |
| `key_prefix` | CHAR(12) NOT NULL | First 12 chars of raw key, for fast lookup |
| `key_hash` | TEXT NOT NULL | Argon2id hash of full key |
| `created_at` | TIMESTAMPTZ | |
| `revoked_at` | TIMESTAMPTZ | NULL = active |

Index: `api_keys(key_prefix)` — auth is on every request, this lookup must be fast.

**`customers`**
| Column | Type | Notes |
|---|---|---|
| `id` | UUID PK | |
| `business_id` | UUID FK → businesses | |
| `name` | TEXT NOT NULL | |
| `email` | TEXT NOT NULL | |
| `created_at` | TIMESTAMPTZ | |

Unique: `(business_id, email)` — prevents duplicate customers within a business.
Index: `customers(business_id)` — all customer queries are scoped to a business.

**`invoices`**
| Column | Type | Notes |
|---|---|---|
| `id` | UUID PK | |
| `business_id` | UUID FK → businesses | Denormalized from customer for cheaper auth checks |
| `customer_id` | UUID FK → customers | |
| `state` | invoice_state ENUM | See state machine below |
| `total_cents` | BIGINT NOT NULL | Server-computed. Never from client. |
| `due_date` | DATE NOT NULL | |
| `created_at` | TIMESTAMPTZ | |
| `updated_at` | TIMESTAMPTZ | |

Indexes: `invoices(business_id)`, `invoices(business_id, state)` — list queries filter by both.

Why denormalize `business_id` onto invoices? Because every invoice API call needs to verify
the authenticated business owns the invoice. Joining through customers on every read is wasteful
when ownership almost never changes. The tradeoff is a second FK to keep consistent; worth it.

**`invoice_line_items`**
| Column | Type | Notes |
|---|---|---|
| `id` | UUID PK | |
| `invoice_id` | UUID FK → invoices | |
| `description` | TEXT NOT NULL | |
| `quantity` | INTEGER NOT NULL | CHECK > 0 |
| `unit_amount_cents` | BIGINT NOT NULL | CHECK > 0 |
| `amount_cents` | BIGINT NOT NULL | Stored as `quantity * unit_amount_cents` |

Storing `amount_cents` redundantly on line items avoids recomputing on every read. The server
computes it at insert time and the DB constraint ensures it is never wrong. The invoice
`total_cents` is the sum of all `line_items.amount_cents`, again computed server-side at
creation — the client never supplies a total.

**`payment_attempts`**
| Column | Type | Notes |
|---|---|---|
| `id` | UUID PK | |
| `invoice_id` | UUID FK → invoices | |
| `idempotency_key` | TEXT NOT NULL | Client-supplied, globally unique |
| `card_token` | TEXT NOT NULL | Passed to PSP |
| `status` | payment_status ENUM | `processing`, `succeeded`, `failed`, `timed_out` |
| `psp_reference` | TEXT | Returned by PSP on success |
| `failure_code` | TEXT | e.g., `insufficient_funds`, `psp_timeout` |
| `created_at` | TIMESTAMPTZ | |
| `updated_at` | TIMESTAMPTZ | |

Unique: `idempotency_key` — enforced at the DB level so no race condition can insert two
attempts with the same key even if two requests arrive simultaneously.

Index: `payment_attempts(invoice_id)`.

**`webhook_endpoints`**
| Column | Type | Notes |
|---|---|---|
| `id` | UUID PK | |
| `business_id` | UUID FK → businesses | |
| `url` | TEXT NOT NULL | Must be HTTPS in production |
| `signing_secret` | TEXT NOT NULL | Random 32-byte hex, stored plaintext (explained below) |
| `is_active` | BOOLEAN DEFAULT true | |
| `created_at` | TIMESTAMPTZ | |

**`webhook_deliveries`**
| Column | Type | Notes |
|---|---|---|
| `id` | UUID PK | |
| `endpoint_id` | UUID FK → webhook_endpoints | |
| `event_type` | TEXT NOT NULL | e.g., `invoice.paid` |
| `event_id` | UUID NOT NULL | Stable across retries for receiver deduplication |
| `payload` | JSONB NOT NULL | Full event body |
| `status` | delivery_status ENUM | `pending`, `succeeded`, `failed` |
| `attempt_count` | INTEGER DEFAULT 0 | |
| `next_retry_at` | TIMESTAMPTZ | NULL = no more retries |
| `last_attempted_at` | TIMESTAMPTZ | |
| `created_at` | TIMESTAMPTZ | |

Index: `webhook_deliveries(status, next_retry_at)` — the background worker polls this
constantly. Without this index it does a full table scan on every tick.

### Primary Key Strategy

I use UUID v7 everywhere. It is time-ordered (first 48 bits are a millisecond timestamp),
which means new rows cluster near the end of the index — same insert performance as a
serial integer, but globally unique without a sequence, and safe to generate in application
code without a DB round-trip. UUID v4 would cause index fragmentation at scale; auto-increment
integers leak cardinality and don't work across shards.

### At 100x Scale

At 100x load the pain points are obvious:
- **`invoices` and `payment_attempts`** grow unbounded. I would partition `invoices` by
  `business_id` range (or hash) and add time-based archival for old paid invoices.
- **`webhook_deliveries`** is the hottest table (high write/update rate from the background
  worker). I would move it to a proper job queue (PostgreSQL `SKIP LOCKED`, or outbox to
  Kafka/Redis Streams) and purge delivered rows after 90 days.
- **Auth lookups** (`api_keys` by prefix) are on every request. At scale, this moves to an
  in-process LRU cache with a short TTL — auth tokens change rarely.
- The `SELECT FOR UPDATE` on invoice state (explained in section 3) becomes a hot lock at
  scale. Partitioning by `business_id` distributes that contention across shards.

---

## 2. Invoice State Machine

### States

| State | Meaning | Terminal? |
|---|---|---|
| `open` | Invoice is finalized and awaiting payment | No |
| `paying` | A payment attempt is actively in-flight | No |
| `paid` | Successfully collected | **Yes** |
| `void` | Cancelled by the business | **Yes** |
| `uncollectible` | Business wrote it off as bad debt | **Yes** |

**Why no `draft`?** I deliberately cut it (see Section 6). Invoices are created directly
as `open` because the create endpoint is the finalization step. Draft-then-finalize would
add a second API call and a second state for no gain at this scope.

### Transition Diagram

```
                     POST /invoices
                          │
                          ▼
                        open ◄──────────────────────┐
                        │  │                         │
            POST /pay   │  │ DELETE /invoices/:id    │ PSP fails /
   (atomic UPDATE)      │  ▼                         │ timeout
                        │ void (terminal)             │
                        │                             │
                        ▼                             │
                     paying ────────────────────────►─┘
                        │
                        │ PSP succeeds
                        ▼
                       paid (terminal)

              open ──► uncollectible (terminal)
              (POST /invoices/:id/uncollectible)
```

### Valid Transitions

| From | To | Trigger | Reversible? |
|---|---|---|---|
| `open` | `paying` | `POST /invoices/:id/pay` — atomic DB update | No |
| `paying` | `paid` | PSP returns `succeeded` | No |
| `paying` | `open` | PSP returns failure or times out | Yes (back to open for retry) |
| `open` | `void` | `DELETE /invoices/:id` | No |
| `open` | `uncollectible` | `POST /invoices/:id/uncollectible` | No |

### How Invalid Transitions Are Rejected

The state machine is a Rust `enum` with a `transition()` method that returns
`Result<InvoiceState, AppError>`. Every state-changing DB operation uses a conditional
UPDATE:

```sql
UPDATE invoices
SET state = $new_state, updated_at = now()
WHERE id = $id AND state = $expected_current_state
RETURNING id
```

If 0 rows are returned, the current state was not what we expected — we return
`409 Conflict` with a body like:

```json
{
  "error": {
    "code": "invalid_state_transition",
    "message": "Cannot pay an invoice in 'paid' state."
  }
}
```

This pattern means no separate lock is needed for the state check — the UPDATE itself is
atomic at the row level in PostgreSQL.

---

## 3. Payment Correctness & Failure Modes

This is the section I spent the most time on. Here is exactly what happens in each scenario.

### The Core Concurrency Mechanism

The key primitive is the `paying` intermediate state combined with a conditional UPDATE:

```sql
UPDATE invoices
SET state = 'paying', updated_at = now()
WHERE id = $id AND state = 'open'
RETURNING id
```

PostgreSQL serializes concurrent updates to the same row. Exactly one transaction wins
this UPDATE (gets a row back). Every other concurrent request gets 0 rows and knows to
back off. This is a **status-conditional update** — no explicit lock held, no serializable
isolation required, no advisory lock. It is the simplest mechanism that is provably correct
for this access pattern.

Why this over alternatives?
- **`SELECT FOR UPDATE`**: Holds a row lock while we call the PSP (up to 10s+). A lock held
  across a network call is dangerous — it blocks all concurrent reads and writes on that row.
- **Optimistic concurrency with version counter**: Works, but requires a retry loop in the
  application. The status-conditional UPDATE already IS optimistic concurrency, just cleaner.
- **Serializable isolation**: Correct, but overkill — serializable adds overhead to every
  read in the transaction, not just the writes. Our conflict window is tiny.

---

### (a) Two clients POST /pay at the same instant

Both arrive. Both read the invoice as `open`. Both attempt:

```sql
UPDATE invoices SET state = 'paying' WHERE id = $id AND state = 'open'
```

PostgreSQL queues the second UPDATE behind the first. When the first commits, `state`
is now `paying`. The second UPDATE matches 0 rows. The second request returns:

```json
{ "error": { "code": "invalid_state_transition", "message": "Invoice payment already in progress." } }
```

The first request proceeds to call the PSP. **Only one PSP call ever happens for a
given payment attempt window.** No double-charge is possible via concurrent API calls.

---

### (b) PSP times out (tok_timeout, 30 seconds)

I set a **10-second timeout** on the Reqwest HTTP client for PSP calls. When `tok_timeout`
fires, the PSP sleeps 30 seconds — we hit our timeout at 10 seconds and get a timeout error.

What happens step by step:
1. Invoice transitions from `open` → `paying` (atomic UPDATE, succeeded)
2. PSP call starts, times out after 10 seconds
3. We catch the timeout error
4. We record a `payment_attempt` with `status = 'timed_out'`, `failure_code = 'psp_timeout'`
5. Invoice transitions from `paying` → `open` (conditional UPDATE)
6. We return `504 Gateway Timeout` to the caller with:

```json
{
  "error": {
    "code": "psp_timeout",
    "message": "Payment processor did not respond in time. The invoice is open and you may retry."
  }
}
```

The invoice is back to `open`. The caller can retry with a fresh `Idempotency-Key`. The
timed-out attempt is permanently recorded as `timed_out` — we do not attempt to recover it.

**What about the PSP eventually processing it?** In the real world this is a genuine risk:
the PSP might process a request we timed out on and charge the customer. The correct
production fix is PSP-level idempotency keys — you send a stable key per attempt to the PSP
and it guarantees at-most-once processing. Our mock PSP doesn't implement this, so I document
it here as a known gap. In production: every PSP call includes a UUID idempotency key derived
from the `payment_attempt.id`.

---

### (c) PSP returns success, service crashes before persisting

This is the scariest scenario. The PSP has charged the card. We haven't written `status = succeeded`.
On retry:

1. The caller retries with the **same `Idempotency-Key`**
2. We look up the existing `payment_attempt` by idempotency key
3. We find it in `processing` state (we wrote it before calling PSP)
4. We cannot know if the PSP succeeded — our mock PSP has no "query status" endpoint

**Decision I made:** Mark the `processing` attempt as `failed` with code `unknown_outcome`
and transition the invoice back to `open`. We surface this to the caller:

```json
{
  "error": {
    "code": "unknown_outcome",
    "message": "A previous attempt had an unknown outcome. The invoice is open. Check with your payment processor before retrying."
  }
}
```

This is conservative: the customer *might* have been charged. We don't silently retry (which
risks a double charge). We put the ball in the business's court to reconcile via the PSP dashboard.

**In production:** Solve this with PSP idempotency keys + a reconciliation job that queries
the PSP for the outcome of any `processing` attempt older than 30 seconds. Our mock doesn't
support that endpoint, so this is the pragmatic fallback.

---

### (d) Idempotency key reused with a different request body

When a payment attempt is created, we store the `card_token` alongside the `idempotency_key`.
On a retry, we compare the incoming `card_token` against the stored one:

- Same token → return the cached response (success or failure)
- Different token → return `422 Unprocessable Entity`:

```json
{
  "error": {
    "code": "idempotency_key_mismatch",
    "message": "This idempotency key was already used with different parameters."
  }
}
```

We do not process the new request. The idempotency key is a contract: same key means same
request, always.

---

### (e) Invoice in `paid` state receives POST /pay

The conditional UPDATE `WHERE state = 'open'` returns 0 rows. We detect the current state
is `paid` and return:

```json
{
  "error": {
    "code": "invalid_state_transition",
    "message": "Invoice is already paid."
  }
}
```

HTTP 409 Conflict. No PSP call. No database write beyond the failed UPDATE attempt.

---

## 4. Webhook Design

### Signing Scheme

Each webhook endpoint has a `signing_secret` — 32 random bytes stored as hex. When we
deliver a webhook, we compute:

```
timestamp  = Unix seconds (integer)
payload    = JSON body as UTF-8 bytes
signed_str = "<timestamp>.<payload>"
signature  = HMAC-SHA256(key=signing_secret, message=signed_str)
```

We send the header:
```
X-Dodo-Signature: t=<timestamp>,v1=<hex(signature)>
```

The receiver reconstructs `signed_str` using the timestamp from the header and their copy
of the payload, then verifies the HMAC matches. **Replay protection:** the receiver rejects
requests where the timestamp is more than 5 minutes old.

Why HMAC-SHA256 over asymmetric signing (RSA/Ed25519)? Because the receiver needs the key to
verify anyway, and for webhooks the signing key is a shared secret by design — there is no
benefit to asymmetric crypto here. HMAC is faster and simpler.

The signing secret is stored plaintext in the DB because it must be readable to sign each
delivery. This is different from user passwords or API keys (which are hashed because we only
need to verify, never retrieve the original). The secret is never returned to the business
after initial registration — they see it once at endpoint creation.

### Retry Policy

| Attempt | Delay after previous failure |
|---|---|
| 1 (immediate) | 0 s |
| 2 | 30 s |
| 3 | 5 min |
| 4 | 30 min |
| 5 | 2 hr |
| 6 (final) | 6 hr |

Total retry window: ~8.5 hours from first failure. After 6 failed attempts, the delivery
is marked `failed` permanently and `next_retry_at` is set to NULL.

**What happens to exhausted deliveries?** They stay in the DB, queryable via
`GET /webhook-endpoints/:id/deliveries?status=failed`. Businesses can replay individual
failed deliveries via `POST /webhook-deliveries/:id/retry`. The event payload is stored
in full, so replay is always possible.

**How does a business reconcile missed events?** Two mechanisms:
1. Failed delivery log queryable via API (above)
2. Every event carries a stable `event_id` UUID — if a business wants full replay they can
   request re-delivery of all events for an invoice via `POST /invoices/:id/replay-events`
   (documented as a future addition — not built, see Section 6)

### Why Decoupled from API Response

The API response returns as soon as the invoice state is updated and the webhook delivery row
is inserted into `webhook_deliveries`. A **background Tokio task** wakes every 5 seconds,
queries `WHERE status = 'pending' AND next_retry_at <= now()` (using the index), and delivers
pending webhooks. `SKIP LOCKED` prevents two worker instances from picking up the same row.

If webhook delivery were synchronous, a slow or down receiver would hold the API response
open. From the business's perspective, their `POST /pay` would hang. That is unacceptable.
The outbox pattern (write delivery to DB, deliver asynchronously) is the standard solution.

---

## 5. API Key Model

### Generation

```
raw_key = "dk_" + base64url(random_bytes(32))
```

This produces a key like `dk_4xK2mN8pQrT...` — 46 characters total, URL-safe, hard to
guess (256 bits of entropy).

### Storage

We never store the raw key. We store:
- `key_prefix`: first 12 characters of the raw key (e.g., `dk_4xK2mN8pQ`) — for lookup
- `key_hash`: Argon2id hash of the full raw key

On every authenticated request:
1. Extract the `Authorization: Bearer <key>` header
2. Grab the prefix (first 12 chars) → query `api_keys WHERE key_prefix = $prefix`
3. Argon2id verify the candidate row's hash against the incoming key
4. If valid and `revoked_at IS NULL` → authenticated

Why Argon2id over bcrypt? More resistant to GPU cracking, and the memory-hardness parameter
means a compromised DB dump is significantly more expensive to attack. The trade-off is
slightly slower verification (~50-100ms) — acceptable for an auth call that happens once
per request and can be cached.

### Transmission

`Authorization: Bearer dk_...` — standard Bearer token. Always over HTTPS in production.

### Rotation

Issue a new key (new row in `api_keys`). The old key stays active. Both work simultaneously
during the rotation window. Business explicitly revokes the old key via `DELETE /api-keys/:id`
once they've updated their systems.

### Revocation

`PATCH /api-keys/:id/revoke` sets `revoked_at = now()`. The auth check rejects any key
where `revoked_at IS NOT NULL`. Immediate effect — no cache TTL problem.

### Blast Radius if Leaked

A leaked key is scoped to one business — it cannot access other businesses' data. Revocation
is immediate. The key prefix in the DB means we can identify which key was leaked from partial
information (e.g., a leaked log line). I do not log full keys anywhere — only prefixes appear
in logs.

---

## 6. What I Cut and Why

### Draft State

Invoice drafts (create but don't yet finalize) are a real feature in billing products. I cut
them because they add an extra API call and extra state complexity for no payoff at this scope.
Invoices are created as `open`. If I were building this for production, drafts would be the
first thing I'd add — they're important for previewing totals before sending to a customer.

### Webhook Replay Endpoint

I'd want `POST /invoices/:id/replay-events` so businesses can trigger re-delivery of all
events for a given invoice. The delivery records are there and the infra supports it. I cut
it to stay within time scope. The failed-delivery query endpoint (`GET /webhook-endpoints/:id/deliveries`)
covers the reconciliation use case for now.

### Partial Payments / Overpayment Handling

An invoice is either paid or not. Real billing systems handle partial payments (customer
pays half now, half later) and overpayments (refund the delta). Both require a more complex
state machine and a credit/balance ledger. Explicitly out of scope per spec, but worth
noting: the data model is designed so `payment_attempts` records could be summed and compared
to `invoices.total_cents` to support partial payments later without a schema change.

### Rate Limiting

No rate limiting on any endpoint. In production: rate limit at the gateway layer (Nginx,
Cloudflare, or API Gateway) per API key, not in the application. Application-level rate
limiting (e.g., per-IP) is fragile at scale and better handled by infrastructure. The design
for this would be a sliding-window counter in Redis keyed by `api_key_id`.

### Audit Log

Every state change, payment attempt, and webhook delivery should be written to an immutable
audit log for compliance and debugging. I have the `updated_at` timestamps and the full
`webhook_deliveries` history, but a purpose-built append-only audit table would be the right
move for production. Cut for time — the data is there, the table is not.

---

## 7. Production Readiness Gap

If this shipped tomorrow, the top three things I would fix:

### 1. Observability

There is structured logging (tracing + JSON format) but no metrics export and no distributed
tracing. In production I would add:
- Prometheus metrics on every endpoint (latency, error rate, payment success/failure rate)
- OpenTelemetry spans for the PSP call specifically — PSP latency is the number I would
  watch most closely
- Alerting on `payment_attempts` with `status = 'timed_out'` spiking above baseline

Without these, debugging a payment failure at 2am is archaeology.

### 2. Idempotency on PSP Calls (Double-Charge Prevention)

As described in Section 3c, if our service crashes between a successful PSP response and
persisting it, we have a potential double-charge on retry. The fix requires the PSP to support
idempotency keys on their side (which all major PSPs do). We would send `X-Idempotency-Key: <attempt_id>`
to the PSP so they guarantee at-most-once charging even if we retry. The mock PSP doesn't
implement this, so it's documented but not built.

### 3. Secret Management

The signing secrets for webhooks and the Argon2 parameters for API key hashing are currently
configured via environment variables baked into Docker. In production, secrets should come
from Vault, AWS Secrets Manager, or equivalent — never from environment variables in a Docker
Compose file. The DB password, PSP base URL, and webhook signing secrets are all in the
same category.

---

*DESIGN.md written before implementation. If any section diverges from the code, the code
is wrong, not this document.*
