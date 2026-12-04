#[tokio::main]
async fn main() {
    ecoERP_observability::init();

    let environment = std::env::var("APP_ENV")
        .or_else(|_| std::env::var("ENVIRONMENT"))
        .unwrap_or_else(|_| "development".to_string());

    let jwt_secret = match std::env::var("JWT_SECRET") {
        Ok(secret) if secret.len() >= 32 => secret,
        Ok(secret) if environment == "production" => {
            panic!("FATAL: JWT_SECRET must have at least 32 characters in production! (found {})", secret.len());
        }
        Ok(secret) => secret,
        Err(_) if environment == "production" => {
            panic!("FATAL: JWT_SECRET environment variable is mandatory in production!");
        }
        Err(_) => {
            tracing::warn!("⚠️ AVISO: JWT_SECRET not set; using insecure dev default");
            "dev-secret-only-for-local-debugging-12345".to_string()
        }
    };

    let app = ecoERP_api::app::build_app(jwt_secret).await;

    let port = std::env::var("PORT").unwrap_or_else(|_| "8080".to_string());
    let bind_addr = format!("0.0.0.0:{}", port);

    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .unwrap_or_else(|e| panic!("failed to bind {}: {}", bind_addr, e));

    tracing::info!("listening on {}", listener.local_addr().unwrap());

    axum::serve(listener, app).await.unwrap();
}
