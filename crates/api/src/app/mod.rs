//! HTTP API application wiring (Axum router + service wiring).
//!
//! If you're new to Rust, this folder is structured like:
//! - `services.rs`: infrastructure wiring (event store/bus, projections, dispatcher)
//! - `routes/`: HTTP routes + handlers (one file per domain area)
//! - `dto.rs`: request/response DTOs and JSON mapping helpers
//! - `errors.rs`: consistent error responses

use std::sync::Arc;

use axum::{
    http::{header, HeaderValue, Method},
    Extension, Router,
};
use tower::ServiceBuilder;
use tower_http::cors::{AllowOrigin, CorsLayer};

use crate::middleware;
use ecoERP_infra::projections::DatabaseCredentialStore;
use sqlx::PgPool;

pub mod dto;
pub mod errors;
pub mod routes;
pub mod services;

/// Wrapper for optional database credential store
#[derive(Clone)]
pub struct OptionalDbCredentialStore(pub Option<Arc<DatabaseCredentialStore>>);

/// Validates JWT `token_version` against PostgreSQL `user_credentials`.
struct DbTokenVersionValidator {
    store: Arc<DatabaseCredentialStore>,
}

#[async_trait::async_trait]
impl middleware::TokenVersionValidator for DbTokenVersionValidator {
    async fn is_token_version_valid(
        &self,
        principal_id: &ecoERP_auth::PrincipalId,
        version: u32,
    ) -> bool {
        let user_id = ecoERP_auth::UserId::from_uuid(*principal_id.as_uuid());
        match self.store.get_token_version(&user_id).await {
            Ok(current_version) => current_version == version,
            Err(e) => {
                tracing::error!(
                    "[AUTH] Failed to validate token_version in DB for user {}: {:?}",
                    user_id,
                    e
                );
                false
            }
        }
    }
}

/// Fallback validator for in-memory mode (dev/tests without DATABASE_URL).
struct InMemoryTokenVersionValidator {
    credentials: Arc<services::CredentialStore>,
}

#[async_trait::async_trait]
impl middleware::TokenVersionValidator for InMemoryTokenVersionValidator {
    async fn is_token_version_valid(
        &self,
        principal_id: &ecoERP_auth::PrincipalId,
        version: u32,
    ) -> bool {
        let user_id = ecoERP_auth::UserId::from_uuid(*principal_id.as_uuid());
        self.credentials.get_token_version_by_user_id(&user_id) == version
    }
}

/// Build the full HTTP router (public entrypoint used by `main.rs`).
pub async fn build_app(jwt_secret: String) -> Router {
    let jwt_bytes = jwt_secret.clone().into_bytes();
    let jwt = Arc::new(ecoERP_auth::Hs256JwtValidator::new(jwt_bytes.clone()));

    let services = Arc::new(services::build_services().await);
    let replay_jobs = routes::replay::ReplayJobStore::new();

    // Auth stores (credentials, tenants, invites) — shared by public + protected routes.
    let auth_stores = Arc::new(services::AuthStores::new());

    let auth_config = Arc::new(routes::auth::AuthConfig::new(jwt_bytes));

    // Create database credential store if DATABASE_URL is available
    let db_credential_store = if let Ok(database_url) = std::env::var("DATABASE_URL") {
        match sqlx::postgres::PgPoolOptions::new()
            .max_connections(20)  // Sufficient for typical workloads
            .acquire_timeout(std::time::Duration::from_secs(5))
            .idle_timeout(Some(std::time::Duration::from_secs(300)))  // 5 min idle timeout
            .connect(&database_url)
            .await {
            Ok(pool) => {
                tracing::info!("✅ Connected to database for credential store (pool size: 20)");
                OptionalDbCredentialStore(Some(Arc::new(DatabaseCredentialStore::new(pool))))
            },
            Err(e) => {
                tracing::warn!("⚠️ Failed to connect to database for credential store: {:?}", e);
                OptionalDbCredentialStore(None)
            }
        }
    } else {
        tracing::info!("ℹ️ DATABASE_URL not set, using in-memory credential store only");
        OptionalDbCredentialStore(None)
    };

    let version_validator: Arc<dyn middleware::TokenVersionValidator> =
        if let Some(ref db_store) = db_credential_store.0 {
            Arc::new(DbTokenVersionValidator {
                store: db_store.clone(),
            })
        } else {
            Arc::new(InMemoryTokenVersionValidator {
                credentials: auth_stores.credentials.clone(),
            })
        };

    let auth_state = middleware::AuthState {
        jwt,
        version_validator: Some(version_validator),
    };

    let cors = build_cors_layer();

    // Public routes: /auth/register, /auth/login, /auth/refresh, /auth/logout — no authentication required.
    let public = routes::public_router()
        .layer(Extension(services.clone()))
        .layer(Extension(auth_stores.clone()))
        .layer(Extension(auth_config.clone()))
        .layer(Extension(db_credential_store.clone()));

    // Protected routes: require auth + tenant context.
    let protected = routes::protected_router()
        .layer(Extension(services))
        .layer(Extension(auth_stores))
        .layer(Extension(auth_config))
        .layer(Extension(db_credential_store))
        .layer(Extension(replay_jobs))
        .layer(axum::middleware::from_fn_with_state(
            auth_state,
            middleware::auth_middleware,
        ));

    Router::new()
        .merge(public)
        .merge(protected)
        .layer(ServiceBuilder::new())
        .layer(cors)
}

/// Constrói a camada CORS compatível com `allow_credentials(true)` para cookies HttpOnly.
/// Em `tower-http`, `allow_credentials(true)` não permite wildcards (`*`) em origens, métodos ou headers.
fn build_cors_layer() -> CorsLayer {
    let is_production = std::env::var("APP_ENV")
        .or_else(|_| std::env::var("ENVIRONMENT"))
        .map(|v| v == "production")
        .unwrap_or(false);

    let origins: Vec<HeaderValue> = match std::env::var("CORS_ALLOWED_ORIGINS") {
        Ok(raw) if !raw.trim().is_empty() => raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter_map(|s| {
                if s == "*" {
                    tracing::warn!("[CORS] Ignoring wildcard '*' in CORS_ALLOWED_ORIGINS because allow_credentials(true) is enabled");
                    return None;
                }
                match s.parse::<HeaderValue>() {
                    Ok(hv) => Some(hv),
                    Err(e) => {
                        tracing::warn!("[CORS] Invalid origin '{}': {:?}", s, e);
                        None
                    }
                }
            })
            .collect(),
        _ if is_production => {
            tracing::info!("[CORS] CORS_ALLOWED_ORIGINS not set in production; cross-origin requests disabled (same-origin only)");
            Vec::new()
        }
        _ => {
            [
                "http://localhost:3000",
                "http://127.0.0.1:3000",
                "http://localhost:8080",
                "http://127.0.0.1:8080",
                "http://localhost:8081",
                "http://127.0.0.1:8081",
                "http://localhost:1420",
            ]
            .into_iter()
            .filter_map(|s| s.parse::<HeaderValue>().ok())
            .collect()
        }
    };

    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE, header::ACCEPT])
        .allow_credentials(true)
}
