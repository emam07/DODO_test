use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::{auth::AuthedBusiness, errors::AppError, models::WebhookEndpoint};

#[derive(Deserialize)]
pub struct CreateEndpointBody {
    pub url: String,
}

#[derive(Serialize)]
pub struct CreateEndpointResponse {
    pub id: Uuid,
    pub url: String,
    pub signing_secret: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

pub async fn create(
    State(pool): State<PgPool>,
    auth: AuthedBusiness,
    Json(body): Json<CreateEndpointBody>,
) -> Result<(StatusCode, Json<CreateEndpointResponse>), AppError> {
    if body.url.trim().is_empty() {
        return Err(AppError::BadRequest("url is required.".into()));
    }

    let mut secret_bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut secret_bytes);
    let signing_secret = hex::encode(secret_bytes);

    let row = sqlx::query(
        "INSERT INTO webhook_endpoints (id, business_id, url, signing_secret) \
         VALUES ($1, $2, $3, $4) \
         RETURNING id, url, created_at",
    )
    .bind(Uuid::now_v7())
    .bind(auth.business_id)
    .bind(body.url.trim())
    .bind(&signing_secret)
    .fetch_one(&pool)
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(CreateEndpointResponse {
            id: row.try_get("id")?,
            url: row.try_get("url")?,
            signing_secret,
            created_at: row.try_get("created_at")?,
        }),
    ))
}

pub async fn list(
    State(pool): State<PgPool>,
    auth: AuthedBusiness,
) -> Result<Json<Vec<WebhookEndpoint>>, AppError> {
    let endpoints = sqlx::query_as::<_, WebhookEndpoint>(
        "SELECT id, business_id, url, signing_secret, is_active, created_at \
         FROM webhook_endpoints WHERE business_id = $1 ORDER BY created_at DESC",
    )
    .bind(auth.business_id)
    .fetch_all(&pool)
    .await?;

    Ok(Json(endpoints))
}

pub async fn delete(
    State(pool): State<PgPool>,
    auth: AuthedBusiness,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    let rows = sqlx::query(
        "UPDATE webhook_endpoints SET is_active = false WHERE id = $1 AND business_id = $2",
    )
    .bind(id)
    .bind(auth.business_id)
    .execute(&pool)
    .await?
    .rows_affected();

    if rows == 0 {
        return Err(AppError::NotFound);
    }

    Ok(StatusCode::NO_CONTENT)
}
