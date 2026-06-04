pub mod auth;
pub mod config;
pub mod errors;
pub mod handlers;
pub mod models;
pub mod psp_client;
pub mod state_machine;
pub mod webhooks;

use axum::{
    routing::{delete, get, post},
    Router,
};
use sqlx::PgPool;

use crate::psp_client::PspClient;

#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub psp_client: PspClient,
}

pub fn create_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/businesses", post(handlers::businesses::create))
        .route(
            "/customers",
            post(handlers::customers::create).get(handlers::customers::list),
        )
        .route("/customers/:id", get(handlers::customers::get))
        .route(
            "/invoices",
            post(handlers::invoices::create).get(handlers::invoices::list),
        )
        .route("/invoices/:id", get(handlers::invoices::get))
        .route("/invoices/:id/pay", post(handlers::payments::pay))
        .route("/invoices/:id/void", post(handlers::invoices::void))
        .route(
            "/invoices/:id/uncollectible",
            post(handlers::invoices::mark_uncollectible),
        )
        .route(
            "/webhook-endpoints",
            post(handlers::webhook_endpoints::create)
                .get(handlers::webhook_endpoints::list),
        )
        .route(
            "/webhook-endpoints/:id",
            delete(handlers::webhook_endpoints::delete),
        )
        .with_state(state)
}

async fn health() -> &'static str {
    "ok"
}
