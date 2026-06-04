use invoice_service::{create_router, AppState, config::Config, psp_client::PspClient, webhooks};
use sqlx::postgres::PgPoolOptions;
use std::net::SocketAddr;

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("invoice_service=info".parse().unwrap()),
        )
        .init();

    let config = Config::from_env();

    let pool = PgPoolOptions::new()
        .max_connections(10)
        .connect(&config.database_url)
        .await
        .expect("failed to connect to database");

    // Run migrations on startup — idempotent, safe to run every time
    sqlx::migrate!("../migrations")
        .run(&pool)
        .await
        .expect("migrations failed");

    tracing::info!("migrations applied");

    // Spawn background webhook worker — decoupled from request path
    tokio::spawn(webhooks::run_worker(pool.clone()));

    let psp_client = PspClient::new(&config.psp_base_url);
    let state = AppState { db: pool, psp_client };
    let app = create_router(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], config.port));
    tracing::info!("invoice-service listening on {}", addr);

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("failed to bind");

    axum::serve(listener, app).await.unwrap();
}
