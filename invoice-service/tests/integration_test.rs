/// Integration tests — require the full stack running:
///
///   docker compose up -d postgres mock-psp
///   docker exec -it <postgres-container-name> createdb -U postgres dodo_test
///
///   DATABASE_URL=postgres://postgres:postgres@localhost:5432/dodo_test \
///   PSP_BASE_URL=http://localhost:3001 \
///   cargo test -- --test-threads=1 --nocapture

use invoice_service::{create_router, psp_client::PspClient, AppState};
use reqwest::Client;
use serde_json::{json, Value};
use sqlx::{postgres::PgPoolOptions, PgPool, Row};
use std::net::SocketAddr;
use tokio::net::TcpListener;
use uuid::Uuid;

// ── Test helpers ──────────────────────────────────────────────────────────────

async fn setup() -> (String, PgPool, Client) {
    dotenvy::dotenv().ok();

    let db_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/dodo_test".into());
    let psp_url =
        std::env::var("PSP_BASE_URL").unwrap_or_else(|_| "http://localhost:3001".into());

    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&db_url)
        .await
        .expect("DB connection failed — run: docker compose up -d postgres");

    sqlx::migrate!("../migrations")
        .run(&pool)
        .await
        .expect("migrations failed");

    let state = AppState {
        db: pool.clone(),
        psp_client: PspClient::new(&psp_url),
    };

    let app = create_router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Client with 20s timeout — longer than PSP client timeout (10s) + headroom
    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .unwrap();

    (format!("http://{}", addr), pool, client)
}

async fn api_create_business(base: &str, client: &Client) -> String {
    let resp = client
        .post(format!("{}/businesses", base))
        .json(&json!({ "name": format!("Test Biz {}", Uuid::new_v4()) }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let body: Value = resp.json().await.unwrap();
    body["api_key"].as_str().unwrap().to_string()
}

async fn api_create_customer(base: &str, client: &Client, api_key: &str) -> Uuid {
    let resp = client
        .post(format!("{}/customers", base))
        .bearer_auth(api_key)
        .json(&json!({
            "name": "Alice",
            "email": format!("alice+{}@test.com", Uuid::new_v4())
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let body: Value = resp.json().await.unwrap();
    Uuid::parse_str(body["id"].as_str().unwrap()).unwrap()
}

async fn api_create_invoice(base: &str, client: &Client, api_key: &str, customer_id: Uuid) -> Uuid {
    let resp = client
        .post(format!("{}/invoices", base))
        .bearer_auth(api_key)
        .json(&json!({
            "customer_id": customer_id,
            "due_date": "2099-12-31",
            "line_items": [
                { "description": "Widget", "quantity": 1, "unit_amount_cents": 2000 }
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "create invoice failed");
    let body: Value = resp.json().await.unwrap();
    Uuid::parse_str(body["invoice"]["id"].as_str().unwrap()).unwrap()
}

// ── Test 1: Concurrent payments ───────────────────────────────────────────────
//
// 10 concurrent POST /pay requests for the same invoice, each with a different
// Idempotency-Key. PostgreSQL's atomic conditional UPDATE guarantees exactly one
// wins the open→paying transition. The other 9 must be rejected.
// Final state must be 'paid' with exactly one 'succeeded' attempt in the DB.
#[tokio::test]
async fn test_concurrent_payments_only_one_succeeds() {
    let (base, pool, client) = setup().await;

    let api_key = api_create_business(&base, &client).await;
    let customer_id = api_create_customer(&base, &client, &api_key).await;
    let invoice_id = api_create_invoice(&base, &client, &api_key, customer_id).await;

    let handles: Vec<_> = (0..10)
        .map(|_| {
            let client = client.clone();
            let url = format!("{}/invoices/{}/pay", base, invoice_id);
            let key = api_key.clone();
            tokio::spawn(async move {
                client
                    .post(&url)
                    .bearer_auth(&key)
                    .header("Idempotency-Key", Uuid::new_v4().to_string())
                    .json(&json!({ "card_token": "tok_success" }))
                    .send()
                    .await
                    .map(|r| r.status().as_u16())
            })
        })
        .collect();

    let mut success_count = 0u32;
    for handle in handles {
        if let Ok(Ok(200)) = handle.await {
            success_count += 1;
        }
    }

    assert_eq!(success_count, 1, "exactly one payment should succeed");

    // Invoice must be 'paid'
    let inv: Value = client
        .get(format!("{}/invoices/{}", base, invoice_id))
        .bearer_auth(&api_key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(inv["invoice"]["state"].as_str().unwrap(), "paid");

    // Exactly one 'succeeded' attempt in the DB (no double-charge)
    let row = sqlx::query(
        "SELECT COUNT(*) AS cnt FROM payment_attempts \
         WHERE invoice_id = $1 AND status = 'succeeded'",
    )
    .bind(invoice_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let cnt: i64 = row.try_get("cnt").unwrap();
    assert_eq!(cnt, 1, "exactly one succeeded attempt in DB");
}

// ── Test 2: Idempotency ───────────────────────────────────────────────────────
//
// Retry the same POST /pay with the same Idempotency-Key.
// Both calls must return the same attempt_id. Only one DB row should exist.
// This proves the PSP was not called twice.
#[tokio::test]
async fn test_idempotent_payment_retry() {
    let (base, pool, client) = setup().await;

    let api_key = api_create_business(&base, &client).await;
    let customer_id = api_create_customer(&base, &client, &api_key).await;
    let invoice_id = api_create_invoice(&base, &client, &api_key, customer_id).await;

    let idem_key = Uuid::new_v4().to_string();

    let r1: Value = client
        .post(format!("{}/invoices/{}/pay", base, invoice_id))
        .bearer_auth(&api_key)
        .header("Idempotency-Key", &idem_key)
        .json(&json!({ "card_token": "tok_success" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(r1["status"].as_str().unwrap(), "succeeded");

    // Second call with the same key
    let r2: Value = client
        .post(format!("{}/invoices/{}/pay", base, invoice_id))
        .bearer_auth(&api_key)
        .header("Idempotency-Key", &idem_key)
        .json(&json!({ "card_token": "tok_success" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(
        r1["attempt_id"], r2["attempt_id"],
        "idempotent retry must return the same attempt"
    );
    assert_eq!(r1["status"], r2["status"]);

    // Only one DB row for this invoice — proves no second PSP call
    let row = sqlx::query(
        "SELECT COUNT(*) AS cnt FROM payment_attempts WHERE invoice_id = $1",
    )
    .bind(invoice_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let cnt: i64 = row.try_get("cnt").unwrap();
    assert_eq!(cnt, 1, "only one payment_attempt row should exist");
}

// ── Test 3: PSP timeout — invoice must not be stuck in 'paying' ───────────────
//
// tok_timeout causes the mock PSP to sleep 30s. Our PSP client times out at 10s.
// The API must return 504. The invoice must be back in 'open' state.
// The payment_attempt must be 'timed_out' — never 'processing'.
#[tokio::test]
async fn test_psp_timeout_invoice_returns_to_open() {
    let (base, pool, client) = setup().await;

    let api_key = api_create_business(&base, &client).await;
    let customer_id = api_create_customer(&base, &client, &api_key).await;
    let invoice_id = api_create_invoice(&base, &client, &api_key, customer_id).await;

    // This call takes ~10s (PSP client timeout)
    let resp = client
        .post(format!("{}/invoices/{}/pay", base, invoice_id))
        .bearer_auth(&api_key)
        .header("Idempotency-Key", Uuid::new_v4().to_string())
        .json(&json!({ "card_token": "tok_timeout" }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 504, "expected 504 on PSP timeout");

    // Invoice must be 'open' — NOT stuck in 'paying'
    let inv: Value = client
        .get(format!("{}/invoices/{}", base, invoice_id))
        .bearer_auth(&api_key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        inv["invoice"]["state"].as_str().unwrap(),
        "open",
        "invoice must be 'open' after PSP timeout, not stuck in 'paying'"
    );

    // Attempt must be 'timed_out' in the DB
    let row = sqlx::query(
        "SELECT status::text AS status FROM payment_attempts \
         WHERE invoice_id = $1 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(invoice_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let status: String = row.try_get("status").unwrap();
    assert_eq!(status, "timed_out");
}
