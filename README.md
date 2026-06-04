# Invoice & Payment Service — Dodo Payments Take-Home

## Demo Video

📹 **Watch the demo:** https://drive.google.com/file/d/1D2lyKQAmlKHYVL864UXEhn7x05eZ1jH6/view?usp=sharing

Covers: architecture overview, live demo (success + failure paths), invoice state machine walkthrough, and the PSP timeout failure-mode walkthrough.

---

## Quick Start

```bash
git clone <your-repo>
cd DODO-payment-assignment
docker compose up --build
```

That's it. Three services start:
- `postgres:5432` — PostgreSQL 15 (migrations run automatically on startup)
- `mock-psp:3001` — Mock payment processor
- `invoice-service:3000` — The main API

Wait for the log line: `invoice-service listening on 0.0.0.0:3000`

---

## curl Examples

### Step 1 — Create a business (returns your API key — save it)

```bash
curl -s -X POST http://localhost:3000/businesses \
  -H "Content-Type: application/json" \
  -d '{"name": "Acme Corp"}' | jq .
```

Response:
```json
{
  "business_id": "...",
  "api_key": "dk_ABC..."
}
```

Export the key:
```bash
export API_KEY="dk_ABC..."
```

### Step 2 — Create a customer

```bash
curl -s -X POST http://localhost:3000/customers \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"name": "Alice Smith", "email": "alice@example.com"}' | jq .
```

Export the customer ID:
```bash
export CUSTOMER_ID="<id from response>"
```

### Step 3 — Create an invoice

```bash
curl -s -X POST http://localhost:3000/invoices \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d "{
    \"customer_id\": \"$CUSTOMER_ID\",
    \"due_date\": \"2025-12-31\",
    \"line_items\": [
      {\"description\": \"Widget A\", \"quantity\": 3, \"unit_amount_cents\": 2500},
      {\"description\": \"Widget B\", \"quantity\": 1, \"unit_amount_cents\": 5000}
    ]
  }" | jq .
```

Note: `total_cents` (12500) is computed server-side. Never trusted from client.

Export the invoice ID:
```bash
export INVOICE_ID="<id from response>"
```

### Step 4a — Successful payment

```bash
curl -s -X POST http://localhost:3000/invoices/$INVOICE_ID/pay \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: $(uuidgen)" \
  -d '{"card_token": "tok_success"}' | jq .
```

### Step 4b — Failed payment (create a new invoice first)

```bash
# Create another invoice
export INVOICE_ID2=$(curl -s -X POST http://localhost:3000/invoices \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d "{\"customer_id\": \"$CUSTOMER_ID\", \"due_date\": \"2025-12-31\", \"line_items\": [{\"description\": \"Test\", \"quantity\": 1, \"unit_amount_cents\": 1000}]}" \
  | jq -r '.invoice.id')

curl -s -X POST http://localhost:3000/invoices/$INVOICE_ID2/pay \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: $(uuidgen)" \
  -d '{"card_token": "tok_card_declined"}' | jq .
```

### Step 5 — Check invoice state

```bash
curl -s http://localhost:3000/invoices/$INVOICE_ID \
  -H "Authorization: Bearer $API_KEY" | jq .
```

### Step 6 — Register a webhook endpoint

```bash
curl -s -X POST http://localhost:3000/webhook-endpoints \
  -H "Authorization: Bearer $API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"url": "https://webhook.site/your-id"}' | jq .
```

---

## Mock PSP Tokens

| Token | Behaviour |
|---|---|
| `tok_success` | Succeeds after ~100ms |
| `tok_card_declined` | Fails with `card_declined` after ~100ms |
| `tok_insufficient_funds` | Fails with `insufficient_funds` after ~100ms |
| `tok_timeout` | Your service times out after 10s; invoice stays `open` |
| `tok_network_error` | PSP returns 500; invoice stays `open` |

---

## Running Tests

Tests require PostgreSQL and the mock PSP running:

```bash
# Terminal 1
docker compose up -d postgres mock-psp

# Terminal 2 — create test DB
docker exec -it dodo-payment-assignment-postgres-1 \
  createdb -U postgres dodo_test

# Run tests (--test-threads=1 avoids port conflicts between test servers)
DATABASE_URL=postgres://postgres:postgres@localhost:5432/dodo_test \
PSP_BASE_URL=http://localhost:3001 \
cargo test -- --test-threads=1 --nocapture
```

Three integration tests:
1. **Concurrent payments** — 10 simultaneous POST /pay requests, asserts exactly 1 succeeds
2. **Idempotency** — retry same request with same key, asserts same response returned
3. **PSP timeout** — tok_timeout, asserts invoice returns to `open` not stuck in `paying`

Note: the timeout test takes ~10 seconds by design (PSP client timeout).

---

## API Summary

All routes except `/health` and `/businesses` require `Authorization: Bearer <api_key>`.

| Method | Path | Description |
|---|---|---|
| GET | /health | Health check |
| POST | /businesses | Create business + API key (demo) |
| POST | /customers | Create customer |
| GET | /customers | List customers |
| GET | /customers/:id | Get customer |
| POST | /invoices | Create invoice with line items |
| GET | /invoices | List invoices (optional `?state=open`) |
| GET | /invoices/:id | Get invoice with line items |
| POST | /invoices/:id/pay | Pay invoice (requires `Idempotency-Key` header) |
| POST | /invoices/:id/void | Void invoice |
| POST | /invoices/:id/uncollectible | Mark as uncollectible |
| POST | /webhook-endpoints | Register webhook URL |
| GET | /webhook-endpoints | List webhook endpoints |
| DELETE | /webhook-endpoints/:id | Deactivate endpoint |

Full request/response shapes: see `openapi.yaml`.

---

## Architecture

```
Client → invoice-service:3000 → PostgreSQL:5432
                              → mock-psp:3001 (for POST /pay only)
invoice-service (background)  → webhook endpoints (HTTP POST, async)
```

- Migrations run automatically on startup via `sqlx::migrate!`
- Webhook delivery is fully async — a Tokio background task polls every 5 seconds
- No floats anywhere in the money path — all amounts are `BIGINT` cents in PostgreSQL and `i64` in Rust

---

## Video Demo Contents (required, 5-10 min)

1. Architecture overview — services, data model, request flow
2. Live demo — `docker compose up`, create customer, create invoice, successful payment, declined payment, webhook deliveries
3. State machine walkthrough — explain states and transitions in your own words
4. Failure-mode walkthrough — open `handlers/payments.rs`, walk through the tok_timeout handling
