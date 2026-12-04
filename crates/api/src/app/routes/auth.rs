//! Authentication endpoints: register + login.
//!
//! # Tenant Strategy: AUTO-CREATE on Register
//!
//! When a user registers without an invite_token, a new Tenant is
//! auto-created and the user becomes its admin.
//!
//! To join an existing tenant, a tenant admin generates an invite
//! (POST /admin/invites → token). The invitee includes that token
//! in their register request.

use axum::{
    extract::Extension,
    http::{
        header::{COOKIE, SET_COOKIE},
        HeaderMap, HeaderValue, StatusCode,
    },
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use uuid::Uuid;

use chrono::{Duration, Utc};
use jsonwebtoken::{encode, EncodingKey, Header};

use ecoERP_auth::{CreateUser, JwtClaims, PrincipalId, Role, User, UserCommand, UserId};
use ecoERP_core::{AggregateId, TenantId};
use ecoERP_infra::projections::StoredRefreshToken;

use crate::app::{
    errors,
    services::{AppServices, AuthStores, InMemoryRefreshToken, StoredCredential},
    OptionalDbCredentialStore,
};

// ─── DTOs ────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    pub username: String,
    pub email: String,
    pub password: String,
    /// Optional: if present, join this tenant instead of creating one.
    pub invite_token: Option<String>,
}

/// Login request payload.
#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

/// Password change request payload (authenticated).
#[derive(Debug, Deserialize)]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
}

/// Login response with JWT token.
#[derive(Debug, Serialize)]
pub struct LoginResponse {
    pub token: String,
    pub expires_in: i64,
    pub user: UserInfo,
    pub tenant: TenantInfo,
}

/// Response returned on silent token refresh.
#[derive(Debug, Serialize)]
pub struct RefreshResponse {
    pub token: String,
    pub expires_in: i64,
}

/// User information returned after login.
#[derive(Debug, Serialize)]
pub struct UserInfo {
    pub id: String,
    pub username: String,
    pub email: String,
    pub roles: Vec<String>,
    pub display_name: String,
    pub tenant_id: String,
}

#[derive(Debug, Serialize)]
pub struct TenantInfo {
    pub id: String,
    pub name: String,
}

// ─── Auth Config ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub jwt_secret: Vec<u8>,
    pub token_expiry_minutes: i64,
    pub refresh_token_expiry_days: i64,
    pub is_production: bool,
}

impl AuthConfig {
    pub fn new(secret: impl Into<Vec<u8>>) -> Self {
        let is_production = std::env::var("APP_ENV")
            .or_else(|_| std::env::var("ENVIRONMENT"))
            .map(|v| v == "production")
            .unwrap_or(false)
            || std::env::var("COOKIE_SECURE")
                .map(|v| v == "true" || v == "1")
                .unwrap_or(false);

        Self {
            jwt_secret: secret.into(),
            token_expiry_minutes: 15,
            refresh_token_expiry_days: 30,
            is_production,
        }
    }
}

/// Error response for authentication failures.
#[derive(Debug, Serialize)]
pub struct AuthError {
    pub error: String,
}

// ─── Router ──────────────────────────────────────────────────────────────────

pub fn router() -> Router {
    Router::new()
        .route("/register", post(register))
        .route("/login", post(login))
        .route("/refresh", post(refresh))
        .route("/logout", post(logout))
}

/// Protected auth routes (require valid Access Token via `auth_middleware`).
pub fn protected_router() -> Router {
    Router::new().route("/change-password", post(change_password))
}

// ─── Handlers ────────────────────────────────────────────────────────────────

/// POST /auth/register
pub async fn register(
    Extension(services): Extension<Arc<AppServices>>,
    Extension(auth_stores): Extension<Arc<AuthStores>>,
    Extension(auth_config): Extension<Arc<AuthConfig>>,
    Extension(db_credential_store): Extension<OptionalDbCredentialStore>,
    Json(body): Json<RegisterRequest>,
) -> impl IntoResponse {
    // Validate
    if body.username.trim().is_empty() {
        return errors::json_error(StatusCode::BAD_REQUEST, "validation", "username is required");
    }
    if !body.email.contains('@') {
        return errors::json_error(StatusCode::BAD_REQUEST, "validation", "invalid email format");
    }
    if body.password.len() < 6 {
        return errors::json_error(StatusCode::BAD_REQUEST, "validation", "password must be at least 6 characters");
    }

    // Duplicate username check — cek in-memory store terlebih dahulu (cepat, O(1))
    if auth_stores.credentials.find(body.username.trim()).is_some() {
        return errors::json_error(StatusCode::CONFLICT, "conflict", "username already taken");
    }

    // Jika DB tersedia, cek juga di DB sebelum bcrypt::hash yang mahal.
    // Ini penting karena in-memory store kosong setiap restart (USE_PERSISTENT_STORES=true),
    // sehingga user yang sudah ada di DB tidak terdeteksi oleh check di atas.
    if let Some(db_store) = &db_credential_store.0 {
        match db_store.username_exists(body.username.trim()).await {
            Ok(true) => return errors::json_error(StatusCode::CONFLICT, "conflict", "username already taken"),
            Ok(false) => {}
            Err(e) => {
                tracing::warn!("[REGISTER] Failed to check username uniqueness in DB: {:?}", e);
                // Lanjut; DB insert akan gagal dengan constraint error jika duplikat
            }
        }
    }

    // Hash password — bcrypt adalah CPU-intensive (~300-500ms per DEFAULT_COST=12).
    // Offload ke blocking thread pool agar tidak memblokir Tokio async worker thread.
    // CATATAN: bcrypt cost dapat dikurangi di environment dev via BCRYPT_COST env var
    // (misal: BCRYPT_COST=4 untuk testing), tapi jangan kurang dari 10 untuk production.
    let bcrypt_cost = std::env::var("BCRYPT_COST")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(bcrypt::DEFAULT_COST);
    let password_to_hash = body.password.clone();
    let password_hash = match tokio::task::spawn_blocking(move || {
        bcrypt::hash(&password_to_hash, bcrypt_cost)
    })
    .await
    {
        Ok(Ok(h)) => h,
        _ => return errors::json_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "failed to process credentials"),
    };

    // Determine tenant + roles
    let (tenant_id, tenant_name, initial_roles) = if let Some(ref token) = body.invite_token {
        match auth_stores.invites.consume(token) {
            Some((tid, tname)) => (tid, tname, vec![Role::new("user")]),
            None => return errors::json_error(StatusCode::BAD_REQUEST, "invalid_invite", "invite token is invalid or expired"),
        }
    } else {
        let tid = TenantId::new();
        let tname = format!("{}'s Workspace", body.username.trim());
        auth_stores.tenants.insert(tid, tname.clone());
        (tid, tname, vec![Role::new("admin"), Role::new("user")])
    };

    // Create user via event sourcing
    let agg_id = AggregateId::new();
    let user_id = UserId::from(agg_id);

    let cmd = UserCommand::Create(CreateUser {
        tenant_id,
        user_id,
        email: body.email.trim().to_lowercase(),
        display_name: body.username.trim().to_string(),
        initial_roles: initial_roles.clone(),
        occurred_at: Utc::now(),
    });

    // Gunakan dispatch_async agar tidak memanggil block_in_place() dari async context.
    // dispatch() sync → PostgresEventStore::block_in_place() menahan koneksi DB →
    // pool exhaustion → semua query berikutnya (login) stuck antri menit-menit.
    if let Err(e) = services.dispatch_async::<User>(
        tenant_id,
        agg_id,
        "auth.user",
        cmd,
        |t, aggregate_id| User::new(t, UserId::from(aggregate_id)),
    ).await {
        tracing::error!("create user dispatch failed: {:?}", e);
        return errors::json_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "failed to create user");
    }

    // Initialize user in users_read_model immediately (projection will update later)
    // This ensures foreign key constraint is satisfied when storing credentials
    if let Some(db_store) = &db_credential_store.0 {
        let role_strs: Vec<String> = initial_roles.iter().map(|r| r.as_str().to_string()).collect();

        // Insert into users_read_model using sqlx directly
        if let Err(e) = sqlx::query(
            "INSERT INTO users_read_model (tenant_id, user_id, email, display_name, status, roles, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, NOW(), NOW())
             ON CONFLICT (tenant_id, user_id) DO NOTHING"
        )
        .bind(tenant_id.as_uuid())
        .bind(user_id.as_uuid())
        .bind(body.email.trim().to_lowercase())
        .bind(body.username.trim())
        .bind("Active")
        .bind(&role_strs)
        .execute(db_store.pool())
        .await {
            tracing::warn!("[REGISTER] Failed to pre-populate users_read_model: {:?}", e);
            // Don't fail registration if this fails - projection will create it
        }
    }

    // Store credentials
    tracing::info!("[REGISTER] Attempting to store credentials for username: {}", body.username.trim());
    tracing::info!("[REGISTER] auth_stores ptr: {:p}", &auth_stores.credentials);

    auth_stores.credentials.insert(StoredCredential {
        username: body.username.trim().to_string(),
        password_hash: password_hash.clone(),
        user_id,
        tenant_id,
        token_version: 1, // novos usuários sempre iniciam na versão 1
    });

    // Also store in database if available
    if let Some(db_store) = &db_credential_store.0 {
        if let Err(e) = db_store.insert(
            tenant_id,
            body.username.trim(),
            &password_hash,
            user_id,
        ).await {
            tracing::error!("[REGISTER] Failed to store credentials in database: {:?}", e);
            // Don't fail the registration if database storage fails (graceful degradation)
        } else {
            tracing::info!("[REGISTER] ✅ Credentials stored in database successfully");
        }
    }

    tracing::info!("[REGISTER] ✅ Credentials stored successfully");

    let token = match issue_token(&auth_config, user_id, tenant_id, &initial_roles, 1) {
        Ok(t) => t,
        Err(_) => return errors::json_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "failed to issue token"),
    };

    let raw_refresh = match create_and_store_refresh_token(
        user_id,
        tenant_id,
        Uuid::now_v7(),
        &auth_config,
        &auth_stores,
        &db_credential_store,
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("[REGISTER] Failed to persist refresh token: {:?}", e);
            return errors::json_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "failed to issue refresh token");
        }
    };

    let response = (StatusCode::CREATED, Json(LoginResponse {
        token,
        expires_in: auth_config.token_expiry_minutes * 60,
        user: UserInfo {
            id: user_id.to_string(),
            username: body.username.trim().to_string(),
            display_name: body.username.trim().to_string(),
            tenant_id: tenant_id.to_string(),
            email: body.email.trim().to_lowercase(),
            roles: initial_roles.iter().map(|r| r.as_str().to_string()).collect(),
        },
        tenant: TenantInfo {
            id: tenant_id.to_string(),
            name: tenant_name,
        },
    })).into_response();

    attach_refresh_cookie(response, &auth_config, &raw_refresh)
}

/// Login endpoint - validates credentials and returns JWT token.
/// POST /auth/login
pub async fn login(
    Extension(services): Extension<Arc<AppServices>>,
    Extension(auth_stores): Extension<Arc<AuthStores>>,
    Extension(auth_config): Extension<Arc<AuthConfig>>,
    Extension(db_credential_store): Extension<OptionalDbCredentialStore>,
    Json(body): Json<LoginRequest>,
) -> impl IntoResponse {
    tracing::info!("[LOGIN] Attempting login for username: {}", body.username.trim());

    // Try database first with optimized query (fetch credentials + profile in single query).
    // get_login_info returns 7-tuple: (user_id, tenant_id, hash, email, status, roles, token_version).
    let (creds_user_id, creds_tenant_id, password_hash, email, status, roles_vec, token_version) =
        if let Some(db_store) = &db_credential_store.0 {
            match db_store.get_login_info(body.username.trim()).await {
                Ok(Some((user_uuid, tenant_uuid, hash, opt_email, opt_status, opt_roles, db_token_version))) => {
                    // LEFT JOIN: se users_read_model ainda não foi populado (race condition pós-registro),
                    // os campos opcionais estarão NULL — usamos valores padrão seguros.
                    let email   = opt_email.unwrap_or_else(|| body.username.trim().to_lowercase());
                    let status  = opt_status.unwrap_or_else(|| "Active".to_string());
                    let roles   = opt_roles.unwrap_or_else(|| vec!["user".to_string()]);
                    tracing::info!("[LOGIN] ✅ Credentials + profile found in database for username: {}", body.username.trim());
                    (
                        UserId::from_uuid(user_uuid),
                        TenantId::from_uuid(tenant_uuid),
                        hash,
                        email,
                        status,
                        roles,
                        db_token_version as u32,
                    )
                },
                Ok(None) => {
                    tracing::warn!("[LOGIN] ❌ Credentials NOT found in database, trying in-memory");
                    match auth_stores.credentials.find(body.username.trim()) {
                        Some(c) => {
                            tracing::info!("[LOGIN] ✅ Credentials found in in-memory store");
                            match services.users_get(c.tenant_id, &c.user_id) {
                                Some(u) => (c.user_id, c.tenant_id, c.password_hash, u.email.clone(), u.status.clone(), u.roles.clone(), c.token_version),
                                None => {
                                    tracing::warn!("[LOGIN] ⚠️ User profile not found in memory");
                                    return errors::json_error(StatusCode::UNAUTHORIZED, "unauthorized", "invalid credentials");
                                }
                            }
                        },
                        None => {
                            tracing::warn!("[LOGIN] ❌ Credentials NOT found");
                            return errors::json_error(StatusCode::UNAUTHORIZED, "unauthorized", "invalid credentials");
                        }
                    }
                },
                Err(e) => {
                    tracing::warn!("[LOGIN] ⚠️ Failed to query database: {:?}, trying in-memory", e);
                    match auth_stores.credentials.find(body.username.trim()) {
                        Some(c) => {
                            tracing::info!("[LOGIN] ✅ Credentials found in in-memory store");
                            match services.users_get(c.tenant_id, &c.user_id) {
                                Some(u) => (c.user_id, c.tenant_id, c.password_hash, u.email.clone(), u.status.clone(), u.roles.clone(), c.token_version),
                                None => {
                                    return errors::json_error(StatusCode::UNAUTHORIZED, "unauthorized", "invalid credentials");
                                }
                            }
                        },
                        None => {
                            return errors::json_error(StatusCode::UNAUTHORIZED, "unauthorized", "invalid credentials");
                        }
                    }
                }
            }
        } else {
            match auth_stores.credentials.find(body.username.trim()) {
                Some(c) => {
                    tracing::info!("[LOGIN] ✅ Credentials found in in-memory store");
                    match services.users_get(c.tenant_id, &c.user_id) {
                        Some(u) => (c.user_id, c.tenant_id, c.password_hash, u.email.clone(), u.status.clone(), u.roles.clone(), c.token_version),
                        None => {
                            tracing::warn!("[LOGIN] ⚠️ User profile not found");
                            return errors::json_error(StatusCode::UNAUTHORIZED, "unauthorized", "invalid credentials");
                        }
                    }
                },
                None => {
                    tracing::warn!("[LOGIN] ❌ Credentials NOT found for username: {}", body.username.trim());
                    return errors::json_error(StatusCode::UNAUTHORIZED, "unauthorized", "invalid credentials");
                }
            }
        };

    // bcrypt::verify adalah CPU-intensive; offload ke blocking thread pool
    // agar tidak memblokir Tokio async worker thread.
    let password_input = body.password.clone();
    let hash_for_verify = password_hash.clone();
    let password_valid = tokio::task::spawn_blocking(move || {
        bcrypt::verify(&password_input, &hash_for_verify).unwrap_or(false)
    })
    .await
    .unwrap_or(false);

    if !password_valid {
        tracing::warn!("[LOGIN] ❌ Password verification failed for username: {}", body.username.trim());
        return errors::json_error(StatusCode::UNAUTHORIZED, "unauthorized", "invalid credentials");
    }

    tracing::info!("[LOGIN] ✅ Password verified for username: {}", body.username.trim());

    // At this point, we have all data from either database (preferred) or in-memory

    if status == "Suspended" {
        return errors::json_error(StatusCode::FORBIDDEN, "forbidden", "account is suspended");
    }

    let roles: Vec<Role> = roles_vec.iter().map(|r| Role::new(r.clone())).collect();

    let token = match issue_token(&auth_config, creds_user_id, creds_tenant_id, &roles, token_version) {
        Ok(t) => t,
        Err(_) => return errors::json_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "failed to issue token"),
    };

    let raw_refresh = match create_and_store_refresh_token(
        creds_user_id,
        creds_tenant_id,
        Uuid::now_v7(),
        &auth_config,
        &auth_stores,
        &db_credential_store,
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("[LOGIN] Failed to persist refresh token: {:?}", e);
            return errors::json_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "failed to issue refresh token");
        }
    };

    let tenant_name = auth_stores.tenants.get_name(creds_tenant_id)
        .unwrap_or_else(|| "Workspace".to_string());

    let response = (StatusCode::OK, Json(LoginResponse {
        token,
        expires_in: auth_config.token_expiry_minutes * 60,
        user: UserInfo {
            id: creds_user_id.to_string(),
            username: body.username.trim().to_string(),
            email,
            roles: roles_vec,
            display_name: body.username.trim().to_string(),
            tenant_id: creds_tenant_id.to_string(),
        },
        tenant: TenantInfo {
            id: creds_tenant_id.to_string(),
            name: tenant_name,
        },
    })).into_response();

    attach_refresh_cookie(response, &auth_config, &raw_refresh)
}

/// Silent refresh endpoint: validates the HttpOnly refresh cookie, detects reuse,
/// rotates the refresh token, and issues a fresh short-lived Access Token.
/// POST /auth/refresh
pub async fn refresh(
    Extension(services): Extension<Arc<AppServices>>,
    Extension(auth_stores): Extension<Arc<AuthStores>>,
    Extension(auth_config): Extension<Arc<AuthConfig>>,
    Extension(db_credential_store): Extension<OptionalDbCredentialStore>,
    headers: HeaderMap,
) -> Response {
    let Some(raw_token) = extract_refresh_cookie(&headers) else {
        return errors::json_error(StatusCode::UNAUTHORIZED, "unauthorized", "missing refresh token");
    };

    let token_hash = hash_token(&raw_token);
    let now = Utc::now();

    if let Some(db_store) = &db_credential_store.0 {
        let stored = match db_store.find_refresh_token_by_hash(&token_hash).await {
            Ok(Some(t)) => t,
            Ok(None) => {
                return errors::json_error(StatusCode::UNAUTHORIZED, "unauthorized", "invalid refresh token");
            }
            Err(e) => {
                tracing::error!("[REFRESH] DB error looking up refresh token: {:?}", e);
                return errors::json_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "failed to validate refresh token");
            }
        };

        // Reuse detection: revoked token presented again -> compromise suspected, revoke entire family
        if stored.is_revoked {
            tracing::warn!(
                "[REFRESH] ⚠️ Reuse detected for revoked refresh token family {} (user {})",
                stored.family_id,
                stored.user_id
            );
            let _ = db_store.revoke_refresh_family(stored.family_id).await;
            return clear_cookie_response(
                errors::json_error(StatusCode::UNAUTHORIZED, "token_reused", "refresh token reuse detected"),
                &auth_config,
            );
        }

        if stored.expires_at <= now {
            let _ = db_store.revoke_refresh_token(&token_hash).await;
            return clear_cookie_response(
                errors::json_error(StatusCode::UNAUTHORIZED, "expired", "refresh token expired"),
                &auth_config,
            );
        }

        let user_id = UserId::from_uuid(stored.user_id);
        let (tenant_uuid, opt_status, opt_roles, token_version) = match db_store.get_user_auth_context_by_id(&user_id).await {
            Ok(Some(ctx)) => ctx,
            Ok(None) => {
                return errors::json_error(StatusCode::UNAUTHORIZED, "unauthorized", "user not found");
            }
            Err(e) => {
                tracing::error!("[REFRESH] DB error fetching user context: {:?}", e);
                return errors::json_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "failed to load user context");
            }
        };

        if opt_status.as_deref() == Some("Suspended") {
            let _ = db_store.revoke_refresh_family(stored.family_id).await;
            return clear_cookie_response(
                errors::json_error(StatusCode::FORBIDDEN, "forbidden", "account is suspended"),
                &auth_config,
            );
        }

        let tenant_id = TenantId::from_uuid(tenant_uuid);
        let roles: Vec<Role> = opt_roles
            .unwrap_or_else(|| vec!["user".to_string()])
            .into_iter()
            .map(Role::new)
            .collect();

        let new_raw_token = generate_refresh_token();
        let new_hash = hash_token(&new_raw_token);
        let new_stored = StoredRefreshToken {
            id: Uuid::now_v7(),
            user_id: stored.user_id,
            tenant_id: stored.tenant_id,
            token_hash: new_hash,
            family_id: stored.family_id,
            is_revoked: false,
            expires_at: now + Duration::days(auth_config.refresh_token_expiry_days),
            created_at: now,
        };

        if let Err(e) = db_store.rotate_refresh_token(&token_hash, &new_stored).await {
            tracing::error!("[REFRESH] DB error rotating refresh token: {:?}", e);
            return errors::json_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "failed to rotate refresh token");
        }

        let access_token = match issue_token(&auth_config, user_id, tenant_id, &roles, token_version) {
            Ok(t) => t,
            Err(_) => return errors::json_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "failed to issue token"),
        };

        let response = (
            StatusCode::OK,
            Json(RefreshResponse {
                token: access_token,
                expires_in: auth_config.token_expiry_minutes * 60,
            }),
        )
            .into_response();

        attach_refresh_cookie(response, &auth_config, &new_raw_token)
    } else {
        // In-memory fallback (dev/tests without DATABASE_URL)
        let Some(stored) = auth_stores.refresh_tokens.find_by_hash(&token_hash) else {
            return errors::json_error(StatusCode::UNAUTHORIZED, "unauthorized", "invalid refresh token");
        };

        if stored.is_revoked {
            tracing::warn!(
                "[REFRESH] ⚠️ Reuse detected (in-memory) for family {} (user {})",
                stored.family_id,
                stored.user_id
            );
            auth_stores.refresh_tokens.revoke_family(stored.family_id);
            return clear_cookie_response(
                errors::json_error(StatusCode::UNAUTHORIZED, "token_reused", "refresh token reuse detected"),
                &auth_config,
            );
        }

        if stored.expires_at <= now {
            auth_stores.refresh_tokens.revoke(&token_hash);
            return clear_cookie_response(
                errors::json_error(StatusCode::UNAUTHORIZED, "expired", "refresh token expired"),
                &auth_config,
            );
        }

        let Some(user) = services.users_get(stored.tenant_id, &stored.user_id) else {
            return errors::json_error(StatusCode::UNAUTHORIZED, "unauthorized", "user not found");
        };

        if user.status == "Suspended" {
            auth_stores.refresh_tokens.revoke_family(stored.family_id);
            return clear_cookie_response(
                errors::json_error(StatusCode::FORBIDDEN, "forbidden", "account is suspended"),
                &auth_config,
            );
        }

        let token_version = auth_stores.credentials.get_token_version_by_user_id(&stored.user_id);
        let roles: Vec<Role> = user.roles.iter().cloned().map(Role::new).collect();

        let new_raw_token = generate_refresh_token();
        let new_hash = hash_token(&new_raw_token);
        let new_stored = InMemoryRefreshToken {
            id: Uuid::now_v7(),
            user_id: stored.user_id,
            tenant_id: stored.tenant_id,
            token_hash: new_hash,
            family_id: stored.family_id,
            is_revoked: false,
            expires_at: now + Duration::days(auth_config.refresh_token_expiry_days),
        };
        auth_stores.refresh_tokens.rotate(&token_hash, new_stored);

        let access_token = match issue_token(&auth_config, stored.user_id, stored.tenant_id, &roles, token_version) {
            Ok(t) => t,
            Err(_) => return errors::json_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "failed to issue token"),
        };

        let response = (
            StatusCode::OK,
            Json(RefreshResponse {
                token: access_token,
                expires_in: auth_config.token_expiry_minutes * 60,
            }),
        )
            .into_response();

        attach_refresh_cookie(response, &auth_config, &new_raw_token)
    }
}

/// Logout endpoint: revokes the refresh token (if present) and clears the HttpOnly cookie.
pub async fn logout(
    Extension(auth_stores): Extension<Arc<AuthStores>>,
    Extension(auth_config): Extension<Arc<AuthConfig>>,
    Extension(db_credential_store): Extension<OptionalDbCredentialStore>,
    headers: HeaderMap,
) -> Response {
    if let Some(raw_token) = extract_refresh_cookie(&headers) {
        let token_hash = hash_token(&raw_token);
        if let Some(db_store) = &db_credential_store.0 {
            if let Err(e) = db_store.revoke_refresh_token(&token_hash).await {
                tracing::warn!("[LOGOUT] Failed to revoke refresh token in DB: {:?}", e);
            }
        }
        auth_stores.refresh_tokens.revoke(&token_hash);
    }

    clear_cookie_response(StatusCode::NO_CONTENT.into_response(), &auth_config)
}

/// Change password for the authenticated user.
/// Verifies `current_password`, updates the bcrypt hash, increments `token_version`,
/// revokes all active refresh tokens, and clears the current refresh cookie.
/// POST /auth/change-password
pub async fn change_password(
    Extension(auth_stores): Extension<Arc<AuthStores>>,
    Extension(auth_config): Extension<Arc<AuthConfig>>,
    Extension(db_credential_store): Extension<OptionalDbCredentialStore>,
    Extension(tenant): Extension<crate::context::TenantContext>,
    Extension(principal): Extension<crate::context::PrincipalContext>,
    Json(body): Json<ChangePasswordRequest>,
) -> Response {
    if body.new_password.len() < 6 {
        return errors::json_error(
            StatusCode::BAD_REQUEST,
            "validation",
            "new_password must be at least 6 characters",
        );
    }

    let tenant_id = tenant.tenant_id();
    let user_id = UserId::from_uuid(*principal.principal_id().as_uuid());

    let current_hash = if let Some(db_store) = &db_credential_store.0 {
        match db_store.get_password_hash_by_user_id(tenant_id, &user_id).await {
            Ok(Some(h)) => h,
            Ok(None) => {
                match auth_stores.credentials.find_by_user_id(tenant_id, &user_id) {
                    Some(c) => c.password_hash,
                    None => {
                        return errors::json_error(
                            StatusCode::NOT_FOUND,
                            "not_found",
                            "credentials not found",
                        );
                    }
                }
            }
            Err(e) => {
                tracing::error!("[CHANGE_PASSWORD] DB error reading hash: {:?}", e);
                return errors::json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "server_error",
                    "failed to verify current password",
                );
            }
        }
    } else {
        match auth_stores.credentials.find_by_user_id(tenant_id, &user_id) {
            Some(c) => c.password_hash,
            None => {
                return errors::json_error(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    "credentials not found",
                );
            }
        }
    };

    let current_input = body.current_password.clone();
    let hash_for_verify = current_hash;
    let valid = tokio::task::spawn_blocking(move || {
        bcrypt::verify(&current_input, &hash_for_verify).unwrap_or(false)
    })
    .await
    .unwrap_or(false);

    if !valid {
        return errors::json_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "current password is invalid",
        );
    }

    let bcrypt_cost = std::env::var("BCRYPT_COST")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(bcrypt::DEFAULT_COST);
    let new_pw = body.new_password.clone();
    let new_hash = match tokio::task::spawn_blocking(move || bcrypt::hash(&new_pw, bcrypt_cost)).await
    {
        Ok(Ok(h)) => h,
        _ => {
            return errors::json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "failed to process credentials",
            );
        }
    };

    if let Some(db_store) = &db_credential_store.0 {
        if let Err(e) = db_store.update_password(tenant_id, &user_id, &new_hash).await {
            tracing::error!("[CHANGE_PASSWORD] DB error updating password: {:?}", e);
            return errors::json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "failed to update password",
            );
        }
    }

    auth_stores
        .credentials
        .update_password_by_user_id(tenant_id, &user_id, new_hash);
    auth_stores.refresh_tokens.revoke_user(tenant_id, &user_id);

    let resp = (
        StatusCode::OK,
        Json(serde_json::json!({
            "message": "password changed; all sessions revoked"
        })),
    )
        .into_response();

    clear_cookie_response(resp, &auth_config)
}

// ─── Refresh Token & Cookie helpers ──────────────────────────────────────────

fn generate_refresh_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn hash_token(raw_token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw_token.as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{:02x}", b)).collect()
}

fn cookie_name(config: &AuthConfig) -> &'static str {
    if config.is_production {
        "__Host-RefreshToken"
    } else {
        "refresh_token"
    }
}

fn build_refresh_cookie(config: &AuthConfig, value: &str, max_age_secs: i64) -> String {
    let name = cookie_name(config);
    if config.is_production {
        format!(
            "{name}={value}; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age={max_age_secs}"
        )
    } else {
        format!(
            "{name}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age_secs}"
        )
    }
}

fn attach_refresh_cookie(mut response: Response, config: &AuthConfig, raw_token: &str) -> Response {
    let max_age_secs = config.refresh_token_expiry_days * 24 * 60 * 60;
    let cookie = build_refresh_cookie(config, raw_token, max_age_secs);
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(SET_COOKIE, val);
    }
    response
}

fn clear_cookie_response(mut response: Response, config: &AuthConfig) -> Response {
    let cookie = build_refresh_cookie(config, "", 0);
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(SET_COOKIE, val);
    }
    response
}

fn extract_refresh_cookie(headers: &HeaderMap) -> Option<String> {
    let cookie_header = headers.get(COOKIE)?.to_str().ok()?;
    for part in cookie_header.split(';') {
        let trimmed = part.trim();
        if let Some((name, val)) = trimmed.split_once('=') {
            let name = name.trim();
            if name == "__Host-RefreshToken" || name == "refresh_token" {
                let val = val.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

async fn create_and_store_refresh_token(
    user_id: UserId,
    tenant_id: TenantId,
    family_id: Uuid,
    config: &AuthConfig,
    auth_stores: &AuthStores,
    db_credential_store: &OptionalDbCredentialStore,
) -> Result<String, String> {
    let raw_token = generate_refresh_token();
    let token_hash = hash_token(&raw_token);
    let now = Utc::now();
    let expires_at = now + Duration::days(config.refresh_token_expiry_days);

    if let Some(db_store) = &db_credential_store.0 {
        let stored = StoredRefreshToken {
            id: Uuid::now_v7(),
            user_id: *user_id.as_uuid(),
            tenant_id: *tenant_id.as_uuid(),
            token_hash: token_hash.clone(),
            family_id,
            is_revoked: false,
            expires_at,
            created_at: now,
        };
        db_store
            .save_refresh_token(&stored)
            .await
            .map_err(|e| format!("{:?}", e))?;
    } else {
        auth_stores.refresh_tokens.save(InMemoryRefreshToken {
            id: Uuid::now_v7(),
            user_id,
            tenant_id,
            token_hash,
            family_id,
            is_revoked: false,
            expires_at,
        });
    }

    Ok(raw_token)
}

// ─── JWT helper ──────────────────────────────────────────────────────────────

fn issue_token(
    config: &AuthConfig,
    user_id: UserId,
    tenant_id: TenantId,
    roles: &[Role],
    token_version: u32,
) -> anyhow::Result<String> {
    let now = Utc::now();
    let claims = JwtClaims {
        sub: PrincipalId::from(*user_id.as_uuid()),
        tenant_id,
        roles: roles.to_vec(),
        token_version,
        issued_at: now,
        expires_at: now + Duration::minutes(config.token_expiry_minutes),
    };
    let token = encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(&config.jwt_secret),
    )?;
    Ok(token)
}