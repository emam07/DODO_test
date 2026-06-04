use chrono::Utc;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use sqlx::{PgPool, Row};
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

// ── Signing ──────────────────────────────────────────────────────────────────

pub fn sign(secret: &str, timestamp: i64, body: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC key error");
    mac.update(format!("{}.{}", timestamp, body).as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

// ── Enqueue ──────────────────────────────────────────────────────────────────

pub async fn enqueue(
    pool: &PgPool,
    business_id: Uuid,
    event_type: &str,
    invoice_id: Uuid,
    invoice_state: &str,
    total_cents: i64,
) -> Result<(), sqlx::Error> {
    let endpoints = sqlx::query(
        "SELECT id, signing_secret FROM webhook_endpoints WHERE business_id = $1 AND is_active = true",
    )
    .bind(business_id)
    .fetch_all(pool)
    .await?;

    if endpoints.is_empty() {
        return Ok(());
    }

    let event_id = Uuid::now_v7();
    let payload = serde_json::json!({
        "id": event_id,
        "type": event_type,
        "created": Utc::now().timestamp(),
        "data": {
            "invoice": {
                "id": invoice_id,
                "state": invoice_state,
                "total_cents": total_cents,
            }
        }
    });

    for ep in endpoints {
        let ep_id: Uuid = ep.try_get("id")?;
        sqlx::query(
            "INSERT INTO webhook_deliveries \
             (id, endpoint_id, event_type, event_id, payload, status, next_retry_at) \
             VALUES ($1, $2, $3, $4, $5, 'pending', now())",
        )
        .bind(Uuid::now_v7())
        .bind(ep_id)
        .bind(event_type)
        .bind(event_id)
        .bind(&payload)
        .execute(pool)
        .await?;
    }

    Ok(())
}

// ── Background worker ─────────────────────────────────────────────────────────

pub async fn run_worker(pool: PgPool) {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .expect("webhook http client build failed");

    loop {
        // 1. Recover crashed payment attempts (invoices stuck in 'paying')
        if let Err(e) = recover_stuck_payments(&pool).await {
            tracing::error!(error = %e, "stuck-payment recovery failed");
        }

        // 2. Deliver pending webhooks
        if let Err(e) = tick(&pool, &http).await {
            tracing::error!(error = %e, "webhook worker tick failed");
        }

        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

/// Reaper for crash recovery: if a payment_attempt has been 'processing' for
/// more than 60 s, the service crashed between writing the attempt and resolving
/// the PSP outcome. Mark it failed and unwedge the invoice. The 60 s threshold
/// is comfortably longer than the 10 s PSP timeout, so it never trips for an
/// in-flight handler — only true orphans.
async fn recover_stuck_payments(pool: &PgPool) -> Result<(), sqlx::Error> {
    let result = sqlx::query(
        "WITH orphaned AS (
             UPDATE payment_attempts
             SET status = 'failed', failure_code = 'orphaned_attempt', updated_at = now()
             WHERE status = 'processing' AND created_at < now() - interval '60 seconds'
             RETURNING invoice_id
         )
         UPDATE invoices
         SET state = 'open', updated_at = now()
         FROM orphaned
         WHERE invoices.id = orphaned.invoice_id AND invoices.state = 'paying'",
    )
    .execute(pool)
    .await?;

    if result.rows_affected() > 0 {
        tracing::warn!(
            recovered = result.rows_affected(),
            "recovered stuck 'paying' invoices"
        );
    }
    Ok(())
}

/// Atomically claim up to 10 due deliveries and push their `next_retry_at`
/// 2 minutes into the future. This prevents the next tick from re-picking
/// rows that are still being delivered (race fix). If we crash mid-delivery,
/// the 2-minute window expires and the row becomes eligible again.
async fn tick(pool: &PgPool, http: &reqwest::Client) -> Result<(), sqlx::Error> {
    let rows = sqlx::query(
        "UPDATE webhook_deliveries d
         SET next_retry_at = now() + interval '2 minutes'
         FROM webhook_endpoints e
         WHERE d.endpoint_id = e.id
           AND d.id IN (
             SELECT id FROM webhook_deliveries
             WHERE status = 'pending' AND next_retry_at <= now()
             ORDER BY next_retry_at
             LIMIT 10
             FOR UPDATE SKIP LOCKED
           )
         RETURNING d.id, d.attempt_count, d.payload, d.event_type, e.url, e.signing_secret",
    )
    .fetch_all(pool)
    .await?;

    for row in rows {
        let id: Uuid = row.try_get("id")?;
        let attempt_count: i32 = row.try_get("attempt_count")?;
        let payload: serde_json::Value = row.try_get("payload")?;
        let event_type: String = row.try_get("event_type")?;
        let url: String = row.try_get("url")?;
        let signing_secret: String = row.try_get("signing_secret")?;

        if let Err(e) = deliver(
            pool,
            http,
            id,
            attempt_count,
            &payload,
            &event_type,
            &url,
            &signing_secret,
        )
        .await
        {
            tracing::warn!(error = %e, webhook_id = %id, "webhook delivery error");
        }
    }

    Ok(())
}

async fn deliver(
    pool: &PgPool,
    http: &reqwest::Client,
    id: Uuid,
    attempt_count: i32,
    payload: &serde_json::Value,
    event_type: &str,
    url: &str,
    signing_secret: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let body = payload.to_string();
    let ts = Utc::now().timestamp();
    let sig = sign(signing_secret, ts, &body);

    let result = http
        .post(url)
        .header("Content-Type", "application/json")
        .header("X-Dodo-Signature", format!("t={},v1={}", ts, sig))
        .body(body)
        .send()
        .await;

    let success = result.map(|r| r.status().is_success()).unwrap_or(false);
    let new_count = attempt_count + 1;

    if success {
        sqlx::query(
            "UPDATE webhook_deliveries \
             SET status = 'succeeded', attempt_count = $1, last_attempted_at = now(), next_retry_at = NULL \
             WHERE id = $2",
        )
        .bind(new_count)
        .bind(id)
        .execute(pool)
        .await?;
        tracing::info!(webhook_id = %id, event = %event_type, "webhook delivered");
    } else if new_count >= 6 {
        sqlx::query(
            "UPDATE webhook_deliveries \
             SET status = 'failed', attempt_count = $1, last_attempted_at = now(), next_retry_at = NULL \
             WHERE id = $2",
        )
        .bind(new_count)
        .bind(id)
        .execute(pool)
        .await?;
        tracing::warn!(webhook_id = %id, "webhook exhausted retries");
    } else {
        let delay: i64 = retry_delay(new_count) as i64;
        // Overwrites the 2-minute placeholder pushed by `tick`.
        sqlx::query(
            "UPDATE webhook_deliveries \
             SET attempt_count = $1, last_attempted_at = now(), \
                 next_retry_at = now() + ($2 * interval '1 second') \
             WHERE id = $3",
        )
        .bind(new_count)
        .bind(delay)
        .bind(id)
        .execute(pool)
        .await?;
        tracing::info!(webhook_id = %id, retry_in = delay, "webhook scheduled for retry");
    }

    Ok(())
}

fn retry_delay(attempt: i32) -> u64 {
    match attempt {
        1 => 30,
        2 => 300,
        3 => 1_800,
        4 => 7_200,
        5 => 21_600,
        _ => 21_600,
    }
}
