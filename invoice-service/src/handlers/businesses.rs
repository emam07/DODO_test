use axum::{extract::State, http::StatusCode, Json};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    auth::{generate_api_key, hash_api_key, key_prefix},
    errors::AppError,
};

#[derive(Deserialize)]
pub struct CreateBusinessBody {
    pub name: String,
}

#[derive(Serialize)]
pub struct CreateBusinessResponse {
    pub business_id: Uuid,
    pub api_key: String,
}

pub async fn create(
    State(pool): State<PgPool>,
    Json(body): Json<CreateBusinessBody>,
) -> Result<(StatusCode, Json<CreateBusinessResponse>), AppError> {
    if body.name.trim().is_empty() {
        return Err(AppError::BadRequest("name is required.".into()));
    }

    let business_id = Uuid::now_v7();
    let raw_key = generate_api_key();
    let prefix = key_prefix(&raw_key).to_string();
    let hash = hash_api_key(&raw_key);

    let mut tx = pool.begin().await?;

    sqlx::query("INSERT INTO businesses (id, name) VALUES ($1, $2)")
        .bind(business_id)
        .bind(body.name.trim())
        .execute(&mut *tx)
        .await?;

    sqlx::query(
        "INSERT INTO api_keys (id, business_id, key_prefix, key_hash) VALUES ($1, $2, $3, $4)",
    )
    .bind(Uuid::now_v7())
    .bind(business_id)
    .bind(&prefix)
    .bind(&hash)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    tracing::info!(business_id = %business_id, name = %body.name, "business created");

    Ok((
        StatusCode::CREATED,
        Json(CreateBusinessResponse {
            business_id,
            api_key: raw_key,
        }),
    ))
}
