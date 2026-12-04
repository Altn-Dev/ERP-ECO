use std::sync::Arc;
use async_trait::async_trait;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    middleware::Next,
    response::Response,
};
use chrono::Utc;

use ecoERP_auth::JwtValidator;

use crate::context::{PrincipalContext, TenantContext};

#[async_trait]
pub trait TokenVersionValidator: Send + Sync {
    async fn is_token_version_valid(&self, principal_id: &ecoERP_auth::PrincipalId, version: u32) -> bool;
}

#[derive(Clone)]
pub struct AuthState {
    pub jwt: Arc<dyn JwtValidator>,
    pub version_validator: Option<Arc<dyn TokenVersionValidator>>,
}

pub async fn auth_middleware(
    State(state): State<AuthState>,
    mut req: axum::http::Request<axum::body::Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let token = extract_bearer(req.headers())?;

    let claims = state
        .jwt
        .validate(token, Utc::now())
        .map_err(|_e| StatusCode::UNAUTHORIZED)?;

    if let Some(ref validator) = state.version_validator {
        if !validator.is_token_version_valid(&claims.sub, claims.token_version).await {
            tracing::warn!(
                "[AUTH] Token version {} rejected for principal {} (revoked session)",
                claims.token_version,
                claims.sub
            );
            return Err(StatusCode::UNAUTHORIZED);
        }
    }

    req.extensions_mut()
        .insert(TenantContext::new(claims.tenant_id));
    req.extensions_mut().insert(PrincipalContext::new(
        claims.sub,
        claims.roles.clone(),
    ));

    Ok(next.run(req).await)
}

fn extract_bearer(headers: &HeaderMap) -> Result<&str, StatusCode> {
    let header = headers
        .get(axum::http::header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?;

    let header = header.to_str().map_err(|_| StatusCode::UNAUTHORIZED)?;

    let header = header
        .strip_prefix("Bearer ")
        .ok_or(StatusCode::UNAUTHORIZED)?;

    let token = header.trim();
    if token.is_empty() {
        return Err(StatusCode::UNAUTHORIZED);
    }

    Ok(token)
}

