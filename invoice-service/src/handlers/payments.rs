use axum::{
    extract::{Path, State},
    http::HeaderMap,
    Json,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    auth::AuthedBusiness,
    errors::AppError,
    handlers::invoices::fetch_invoice,
    models::{InvoiceState, PaymentAttempt, PaymentStatus},
    psp_client::{PspError, PspOutcome},
    state_machine::validate_pay_transition,
    webhooks,
    AppState,
};

#[derive(Deserialize)]
pub struct PayBody {
    pub card_token: String,
}

#[derive(Serialize)]
pub struct PayResponse {
    pub attempt_id: Uuid,
    pub status: PaymentStatus,
    pub psp_reference: Option<String>,
    pub failure_code: Option<String>,
    pub message: String,
}

pub async fn pay(
    State(state): State<AppState>,
    auth: AuthedBusiness,
    Path(invoice_id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<PayBody>,
) -> Result<Json<PayResponse>, AppError> {
    let pool = &state.db;

    // ── 1. Require Idempotency-Key ────────────────────────────────────────────
    let idempotency_key = headers
        .get("Idempotency-Key")
        .ok_or(AppError::BadRequest("Idempotency-Key header is required.".into()))?
        .to_str()
        .map_err(|_| AppError::BadRequest("Idempotency-Key must be valid UTF-8.".into()))?
        .to_string();

    // ── 2. Load invoice & verify ownership ───────────────────────────────────
    let invoice = fetch_invoice(pool, invoice_id, auth.business_id).await?;

    // ── 3. Idempotency check ─────────────────────────────────────────────────
    //
    // If this key was used before, return the cached result — no PSP call.
    // If the key is reused with a different card_token, that's a contract violation.
    if let Some(existing) = find_attempt(pool, &idempotency_key).await? {
        if existing.card_token != body.card_token {
            return Err(AppError::IdempotencyMismatch);
        }
        let message = match existing.status {
            PaymentStatus::Succeeded => "Payment already succeeded (idempotent replay).",
            PaymentStatus::Failed => "Payment already failed (idempotent replay).",
            PaymentStatus::TimedOut => "Previous attempt timed out. Invoice is open — use a new Idempotency-Key to retry.",
            PaymentStatus::Processing => "Payment is already in progress.",
        }
        .to_string();
        return Ok(Json(PayResponse {
            attempt_id: existing.id,
            status: existing.status,
            psp_reference: existing.psp_reference,
            failure_code: existing.failure_code,
            message,
        }));
    }

    // ── 4. Pre-flight state check ─────────────────────────────────────────────
    validate_pay_transition(&invoice.state)?;

    // ── 5. Atomic transition: open → paying + insert attempt ─────────────────
    //
    // Both in one transaction. PostgreSQL serialises concurrent UPDATE on same row.
    // Exactly one concurrent request wins; the others get 0 rows and hit the
    // Conflict error below. The lock is released immediately on commit — we do NOT
    // hold it across the PSP call.
    let attempt_id = Uuid::now_v7();
    let mut tx = pool.begin().await?;

    let rows_changed = sqlx::query(
        "UPDATE invoices SET state = 'paying', updated_at = now() \
         WHERE id = $1 AND state = 'open'",
    )
    .bind(invoice_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if rows_changed == 0 {
        tx.rollback().await?;
        let current = fetch_invoice(pool, invoice_id, auth.business_id).await?;
        return Err(match current.state {
            InvoiceState::Paying => AppError::Conflict("A payment is already in progress.".into()),
            InvoiceState::Paid => AppError::Conflict("Invoice is already paid.".into()),
            InvoiceState::Void => AppError::Conflict("Invoice is void.".into()),
            InvoiceState::Uncollectible => AppError::Conflict("Invoice is uncollectible.".into()),
            InvoiceState::Open => AppError::Internal,
        });
    }

    sqlx::query(
        "INSERT INTO payment_attempts (id, invoice_id, idempotency_key, card_token, status) \
         VALUES ($1, $2, $3, $4, 'processing')",
    )
    .bind(attempt_id)
    .bind(invoice_id)
    .bind(&idempotency_key)
    .bind(&body.card_token)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    // Lock released here. Invoice is in 'paying'. Concurrent requests get Conflict.

    // ── 6. PSP call ──────────────────────────────────────────────────────────
    // Intentionally outside any transaction — never hold a DB lock across network I/O.
    let psp_result = state.psp_client.charge(&body.card_token).await;

    // ── 7. Persist outcome (second short transaction) ─────────────────────────
    match psp_result {
        Ok(PspOutcome::Succeeded { psp_reference }) => {
            let mut tx2 = pool.begin().await?;
            sqlx::query(
                "UPDATE payment_attempts \
                 SET status = 'succeeded', psp_reference = $1, updated_at = now() \
                 WHERE id = $2",
            )
            .bind(&psp_reference)
            .bind(attempt_id)
            .execute(&mut *tx2)
            .await?;
            sqlx::query(
                "UPDATE invoices SET state = 'paid', updated_at = now() \
                 WHERE id = $1 AND state = 'paying'",
            )
            .bind(invoice_id)
            .execute(&mut *tx2)
            .await?;
            tx2.commit().await?;

            let _ = webhooks::enqueue(pool, auth.business_id, "invoice.paid", invoice_id, "paid", invoice.total_cents).await;
            tracing::info!(invoice_id = %invoice_id, psp_ref = %psp_reference, "payment succeeded");

            Ok(Json(PayResponse {
                attempt_id,
                status: PaymentStatus::Succeeded,
                psp_reference: Some(psp_reference),
                failure_code: None,
                message: "Payment succeeded.".into(),
            }))
        }

        Ok(PspOutcome::Failed { code }) => {
            let mut tx2 = pool.begin().await?;
            sqlx::query(
                "UPDATE payment_attempts \
                 SET status = 'failed', failure_code = $1, updated_at = now() WHERE id = $2",
            )
            .bind(&code)
            .bind(attempt_id)
            .execute(&mut *tx2)
            .await?;
            sqlx::query(
                "UPDATE invoices SET state = 'open', updated_at = now() \
                 WHERE id = $1 AND state = 'paying'",
            )
            .bind(invoice_id)
            .execute(&mut *tx2)
            .await?;
            tx2.commit().await?;

            let _ = webhooks::enqueue(pool, auth.business_id, "invoice.payment_failed", invoice_id, "open", invoice.total_cents).await;
            tracing::info!(invoice_id = %invoice_id, code = %code, "payment failed (card)");

            Ok(Json(PayResponse {
                attempt_id,
                status: PaymentStatus::Failed,
                psp_reference: None,
                failure_code: Some(code.clone()),
                message: format!("Payment failed: {}.", code),
            }))
        }

        // tok_timeout — PSP didn't respond within 10 s.
        // Invoice returns to 'open'. Caller retries with a new Idempotency-Key.
        Err(PspError::Timeout) => {
            let mut tx2 = pool.begin().await?;
            sqlx::query(
                "UPDATE payment_attempts \
                 SET status = 'timed_out', failure_code = 'psp_timeout', updated_at = now() \
                 WHERE id = $1",
            )
            .bind(attempt_id)
            .execute(&mut *tx2)
            .await?;
            sqlx::query(
                "UPDATE invoices SET state = 'open', updated_at = now() \
                 WHERE id = $1 AND state = 'paying'",
            )
            .bind(invoice_id)
            .execute(&mut *tx2)
            .await?;
            tx2.commit().await?;

            let _ = webhooks::enqueue(pool, auth.business_id, "invoice.payment_failed", invoice_id, "open", invoice.total_cents).await;
            tracing::warn!(invoice_id = %invoice_id, "PSP timed out — invoice back to open");

            Err(AppError::PspTimeout)
        }

        // tok_network_error — PSP returned 5xx or dropped the connection.
        Err(PspError::Network(msg)) => {
            let mut tx2 = pool.begin().await?;
            sqlx::query(
                "UPDATE payment_attempts \
                 SET status = 'failed', failure_code = 'psp_network_error', updated_at = now() \
                 WHERE id = $1",
            )
            .bind(attempt_id)
            .execute(&mut *tx2)
            .await?;
            sqlx::query(
                "UPDATE invoices SET state = 'open', updated_at = now() \
                 WHERE id = $1 AND state = 'paying'",
            )
            .bind(invoice_id)
            .execute(&mut *tx2)
            .await?;
            tx2.commit().await?;

            let _ = webhooks::enqueue(pool, auth.business_id, "invoice.payment_failed", invoice_id, "open", invoice.total_cents).await;
            tracing::warn!(invoice_id = %invoice_id, error = %msg, "PSP network error — invoice back to open");

            Err(AppError::PspError(msg))
        }
    }
}

async fn find_attempt(pool: &PgPool, key: &str) -> Result<Option<PaymentAttempt>, AppError> {
    Ok(sqlx::query_as::<_, PaymentAttempt>(
        "SELECT id, invoice_id, idempotency_key, card_token, status, \
                psp_reference, failure_code, created_at, updated_at \
         FROM payment_attempts WHERE idempotency_key = $1",
    )
    .bind(key)
    .fetch_optional(pool)
    .await?)
}
