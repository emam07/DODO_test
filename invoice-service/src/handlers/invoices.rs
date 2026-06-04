use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::{
    auth::AuthedBusiness,
    errors::AppError,
    models::{Invoice, InvoiceState, LineItem},
    state_machine::{validate_uncollectible_transition, validate_void_transition},
    webhooks,
};

// ── Request / response shapes ─────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct LineItemInput {
    pub description: String,
    pub quantity: i32,
    pub unit_amount_cents: i64,
}

#[derive(Deserialize)]
pub struct CreateInvoiceBody {
    pub customer_id: Uuid,
    pub due_date: chrono::NaiveDate,
    pub line_items: Vec<LineItemInput>,
}

#[derive(Serialize)]
pub struct InvoiceDetail {
    pub invoice: Invoice,
    pub line_items: Vec<LineItem>,
}

#[derive(Deserialize)]
pub struct ListQuery {
    pub state: Option<String>,
}

// ── Handlers ──────────────────────────────────────────────────────────────────

pub async fn create(
    State(pool): State<PgPool>,
    auth: AuthedBusiness,
    Json(body): Json<CreateInvoiceBody>,
) -> Result<(StatusCode, Json<InvoiceDetail>), AppError> {
    if body.line_items.is_empty() {
        return Err(AppError::BadRequest("At least one line item is required.".into()));
    }
    for item in &body.line_items {
        if item.quantity <= 0 {
            return Err(AppError::BadRequest("quantity must be > 0".into()));
        }
        if item.unit_amount_cents <= 0 {
            return Err(AppError::BadRequest("unit_amount_cents must be > 0".into()));
        }
    }

    // Verify customer belongs to this business
    let row = sqlx::query(
        "SELECT EXISTS(SELECT 1 FROM customers WHERE id = $1 AND business_id = $2) AS exists",
    )
    .bind(body.customer_id)
    .bind(auth.business_id)
    .fetch_one(&pool)
    .await?;
    let exists: bool = row.try_get("exists").unwrap_or(false);
    if !exists {
        return Err(AppError::NotFound);
    }

    // Server-computed total — never trust client
    let total_cents: i64 = body
        .line_items
        .iter()
        .map(|li| li.quantity as i64 * li.unit_amount_cents)
        .sum();

    let invoice_id = Uuid::now_v7();
    let mut tx = pool.begin().await?;

    let invoice = sqlx::query_as::<_, Invoice>(
        "INSERT INTO invoices (id, business_id, customer_id, state, total_cents, due_date) \
         VALUES ($1, $2, $3, 'open', $4, $5) \
         RETURNING id, business_id, customer_id, state, total_cents, due_date, created_at, updated_at",
    )
    .bind(invoice_id)
    .bind(auth.business_id)
    .bind(body.customer_id)
    .bind(total_cents)
    .bind(body.due_date)
    .fetch_one(&mut *tx)
    .await?;

    let mut line_items = Vec::with_capacity(body.line_items.len());
    for li in &body.line_items {
        let item = sqlx::query_as::<_, LineItem>(
            "INSERT INTO invoice_line_items \
             (id, invoice_id, description, quantity, unit_amount_cents, amount_cents) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             RETURNING id, invoice_id, description, quantity, unit_amount_cents, amount_cents",
        )
        .bind(Uuid::now_v7())
        .bind(invoice_id)
        .bind(li.description.trim())
        .bind(li.quantity)
        .bind(li.unit_amount_cents)
        .bind(li.quantity as i64 * li.unit_amount_cents)
        .fetch_one(&mut *tx)
        .await?;
        line_items.push(item);
    }

    tx.commit().await?;

    let _ = webhooks::enqueue(
        &pool,
        auth.business_id,
        "invoice.created",
        invoice_id,
        "open",
        total_cents,
    )
    .await;

    Ok((StatusCode::CREATED, Json(InvoiceDetail { invoice, line_items })))
}

pub async fn get(
    State(pool): State<PgPool>,
    auth: AuthedBusiness,
    Path(id): Path<Uuid>,
) -> Result<Json<InvoiceDetail>, AppError> {
    let invoice = fetch_invoice(&pool, id, auth.business_id).await?;
    let line_items = fetch_line_items(&pool, id).await?;
    Ok(Json(InvoiceDetail { invoice, line_items }))
}

pub async fn list(
    State(pool): State<PgPool>,
    auth: AuthedBusiness,
    Query(q): Query<ListQuery>,
) -> Result<Json<Vec<Invoice>>, AppError> {
    let invoices = match q.state {
        Some(ref s) => {
            let state = parse_state(s)?;
            let state_str = state_to_str(&state);
            sqlx::query_as::<_, Invoice>(
                "SELECT id, business_id, customer_id, state, total_cents, due_date, created_at, updated_at \
                 FROM invoices WHERE business_id = $1 AND state = $2::invoice_state \
                 ORDER BY created_at DESC",
            )
            .bind(auth.business_id)
            .bind(state_str)
            .fetch_all(&pool)
            .await?
        }
        None => {
            sqlx::query_as::<_, Invoice>(
                "SELECT id, business_id, customer_id, state, total_cents, due_date, created_at, updated_at \
                 FROM invoices WHERE business_id = $1 ORDER BY created_at DESC",
            )
            .bind(auth.business_id)
            .fetch_all(&pool)
            .await?
        }
    };

    Ok(Json(invoices))
}

pub async fn void(
    State(pool): State<PgPool>,
    auth: AuthedBusiness,
    Path(id): Path<Uuid>,
) -> Result<Json<Invoice>, AppError> {
    let invoice = fetch_invoice(&pool, id, auth.business_id).await?;
    validate_void_transition(&invoice.state)?;

    let updated = sqlx::query_as::<_, Invoice>(
        "UPDATE invoices SET state = 'void', updated_at = now() \
         WHERE id = $1 AND state = 'open' \
         RETURNING id, business_id, customer_id, state, total_cents, due_date, created_at, updated_at",
    )
    .bind(id)
    .fetch_optional(&pool)
    .await?
    .ok_or_else(|| AppError::Conflict("Invoice state changed — void rejected.".into()))?;

    Ok(Json(updated))
}

pub async fn mark_uncollectible(
    State(pool): State<PgPool>,
    auth: AuthedBusiness,
    Path(id): Path<Uuid>,
) -> Result<Json<Invoice>, AppError> {
    let invoice = fetch_invoice(&pool, id, auth.business_id).await?;
    validate_uncollectible_transition(&invoice.state)?;

    let updated = sqlx::query_as::<_, Invoice>(
        "UPDATE invoices SET state = 'uncollectible', updated_at = now() \
         WHERE id = $1 AND state = 'open' \
         RETURNING id, business_id, customer_id, state, total_cents, due_date, created_at, updated_at",
    )
    .bind(id)
    .fetch_optional(&pool)
    .await?
    .ok_or_else(|| AppError::Conflict("Invoice state changed — update rejected.".into()))?;

    Ok(Json(updated))
}

// ── Helpers (pub so payments.rs can reuse fetch_invoice) ─────────────────────

pub async fn fetch_invoice(pool: &PgPool, id: Uuid, business_id: Uuid) -> Result<Invoice, AppError> {
    sqlx::query_as::<_, Invoice>(
        "SELECT id, business_id, customer_id, state, total_cents, due_date, created_at, updated_at \
         FROM invoices WHERE id = $1 AND business_id = $2",
    )
    .bind(id)
    .bind(business_id)
    .fetch_optional(pool)
    .await?
    .ok_or(AppError::NotFound)
}

pub async fn fetch_line_items(pool: &PgPool, invoice_id: Uuid) -> Result<Vec<LineItem>, AppError> {
    Ok(sqlx::query_as::<_, LineItem>(
        "SELECT id, invoice_id, description, quantity, unit_amount_cents, amount_cents \
         FROM invoice_line_items WHERE invoice_id = $1",
    )
    .bind(invoice_id)
    .fetch_all(pool)
    .await?)
}

fn parse_state(s: &str) -> Result<InvoiceState, AppError> {
    match s {
        "open" => Ok(InvoiceState::Open),
        "paying" => Ok(InvoiceState::Paying),
        "paid" => Ok(InvoiceState::Paid),
        "void" => Ok(InvoiceState::Void),
        "uncollectible" => Ok(InvoiceState::Uncollectible),
        _ => Err(AppError::BadRequest(format!(
            "Unknown state '{}'. Valid: open, paying, paid, void, uncollectible.",
            s
        ))),
    }
}

fn state_to_str(s: &InvoiceState) -> &'static str {
    match s {
        InvoiceState::Open => "open",
        InvoiceState::Paying => "paying",
        InvoiceState::Paid => "paid",
        InvoiceState::Void => "void",
        InvoiceState::Uncollectible => "uncollectible",
    }
}
