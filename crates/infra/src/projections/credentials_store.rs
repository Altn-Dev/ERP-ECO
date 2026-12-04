//! Database projection for user credentials (username -> password_hash + user_id mapping).
//!
//! This handles the separate credentials table that stores login credentials.
//! Unlike users_read_model which is built from events, user_credentials is populated
//! directly when a user registers (from the auth register handler).
//!
//! This module mainly provides utilities to ensure credentials are queryable from the database.

use sqlx::PgPool;
use thiserror::Error;

use ecoERP_auth::UserId;
use ecoERP_core::TenantId;

#[derive(Debug, Error)]
pub enum CredentialError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    #[error("credential not found")]
    NotFound,
}

/// Database store for user credentials.
///
/// This is used to verify passwords during login.
/// Credentials are inserted directly when a user registers (via the auth handler),
/// not via event projection, since the password hash must not be stored in events.
pub struct DatabaseCredentialStore {
    pool: PgPool,
}

impl DatabaseCredentialStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Get a reference to the connection pool (for direct queries).
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Insert a credential for a user.
    ///
    /// This is called from the auth register handler BEFORE events are published.
    /// The username must be unique per tenant.
    pub async fn insert(
        &self,
        tenant_id: TenantId,
        username: &str,
        password_hash: &str,
        user_id: UserId,
    ) -> Result<(), CredentialError> {
        sqlx::query(
            "INSERT INTO user_credentials (tenant_id, username, password_hash, user_id, created_at, updated_at)
             VALUES ($1, $2, $3, $4, NOW(), NOW())
             ON CONFLICT (tenant_id, username)
             DO UPDATE SET password_hash = $3, user_id = $4, updated_at = NOW()"
        )
        .bind(tenant_id.as_uuid())
        .bind(username)
        .bind(password_hash)
        .bind(user_id.as_uuid())
        .execute(&self.pool)
        .await?;

        tracing::debug!(
            "[DatabaseCredentialStore] Inserted credential for username: {}, user_id: {}",
            username,
            user_id
        );

        Ok(())
    }

    /// Find a credential by username within a tenant.
    pub async fn find(
        &self,
        tenant_id: TenantId,
        username: &str,
    ) -> Result<Option<(String, UserId)>, CredentialError> {
        let row: Option<(String, sqlx::types::Uuid)> = sqlx::query_as(
            "SELECT password_hash, user_id FROM user_credentials 
             WHERE tenant_id = $1 AND username = $2"
        )
        .bind(tenant_id.as_uuid())
        .bind(username)
        .fetch_optional(&self.pool)
        .await?;

        let result = row.map(|(hash, uid)| (hash, UserId::from_uuid(uid)));

        tracing::debug!(
            "[DatabaseCredentialStore] Looking for username: '{}' | Found: {}",
            username,
            result.is_some()
        );

        Ok(result)
    }

    /// Check if a username exists (cross-tenant, untuk duplicate check saat register).
    /// Lebih efisien dari exists() karena tidak memerlukan tenant_id.
    pub async fn username_exists(&self, username: &str) -> Result<bool, CredentialError> {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM user_credentials WHERE username = $1)"
        )
        .bind(username)
        .fetch_one(&self.pool)
        .await?;

        Ok(exists)
    }

    /// Check if a username exists for a tenant.
    pub async fn exists(&self, tenant_id: TenantId, username: &str) -> Result<bool, CredentialError> {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM user_credentials WHERE tenant_id = $1 AND username = $2)"
        )
        .bind(tenant_id.as_uuid())
        .bind(username)
        .fetch_one(&self.pool)
        .await?;

        Ok(exists)
    }

    /// Get all credentials for a tenant (mainly for testing/debugging).
    pub async fn find_all(&self, tenant_id: TenantId) -> Result<Vec<(String, UserId)>, CredentialError> {
        let rows: Vec<(String, sqlx::types::Uuid)> = sqlx::query_as(
            "SELECT username, user_id FROM user_credentials WHERE tenant_id = $1"
        )
        .bind(tenant_id.as_uuid())
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.into_iter().map(|(u, uid)| (u, UserId::from_uuid(uid))).collect())
    }

    /// Get user profile from users_read_model by user_id (for login).
    pub async fn get_user_profile(
        &self,
        tenant_id: TenantId,
        user_id: &UserId,
    ) -> Result<Option<(String, String, Vec<String>)>, CredentialError> {
        // Returns (email, status, roles)
        let row: Option<(String, String, Vec<String>)> = sqlx::query_as(
            "SELECT email, status, roles FROM users_read_model 
             WHERE tenant_id = $1 AND user_id = $2"
        )
        .bind(tenant_id.as_uuid())
        .bind(user_id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;

        Ok(row)
    }

    /// Optimized login query: fetch credentials + user profile in single query via JOIN.
    /// Returns (user_id, tenant_id, password_hash, email, status, roles, token_version).
    ///
    /// Menggunakan LEFT JOIN — jika users_read_model belum ter-populate (race condition
    /// antara event projection dan register), field email/status/roles akan NULL.
    /// Karena itu field tersebut di-wrap sebagai Option<> agar sqlx tidak error saat
    /// deserialize dan login handler bisa memberikan fallback yang tepat.
    pub async fn get_login_info(
        &self,
        username: &str,
    ) -> Result<Option<(sqlx::types::Uuid, sqlx::types::Uuid, String, Option<String>, Option<String>, Option<Vec<String>>, i32)>, CredentialError> {
        let row: Option<(sqlx::types::Uuid, sqlx::types::Uuid, String, Option<String>, Option<String>, Option<Vec<String>>, Option<i32>)> = sqlx::query_as(
            "SELECT 
                uc.user_id, 
                uc.tenant_id, 
                uc.password_hash,
                urm.email,
                urm.status,
                urm.roles,
                uc.token_version
             FROM user_credentials uc
             LEFT JOIN users_read_model urm ON uc.tenant_id = urm.tenant_id AND uc.user_id = urm.user_id
             WHERE uc.username = $1
             LIMIT 1"
        )
        .bind(username)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|(uid, tid, hash, email, status, roles, opt_tv)| {
            (uid, tid, hash, email, status, roles, opt_tv.unwrap_or(1))
        }))
    }

    /// Fetch user auth context by `user_id` for refresh token rotation.
    /// Returns (tenant_id, status, roles, token_version).
    pub async fn get_user_auth_context_by_id(
        &self,
        user_id: &UserId,
    ) -> Result<Option<(sqlx::types::Uuid, Option<String>, Option<Vec<String>>, u32)>, CredentialError> {
        let row: Option<(sqlx::types::Uuid, Option<String>, Option<Vec<String>>, Option<i32>)> = sqlx::query_as(
            "SELECT
                uc.tenant_id,
                urm.status,
                urm.roles,
                uc.token_version
             FROM user_credentials uc
             LEFT JOIN users_read_model urm ON uc.tenant_id = urm.tenant_id AND uc.user_id = urm.user_id
             WHERE uc.user_id = $1
             LIMIT 1"
        )
        .bind(user_id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|(tid, status, roles, opt_tv)| {
            (tid, status, roles, opt_tv.unwrap_or(1) as u32)
        }))
    }

    /// Obter o token_version atual do usuário
    pub async fn get_token_version(&self, user_id: &UserId) -> Result<u32, CredentialError> {
        let version: Option<i32> = sqlx::query_scalar(
            "SELECT token_version FROM user_credentials WHERE user_id = $1 LIMIT 1"
        )
        .bind(user_id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;

        Ok(version.unwrap_or(1) as u32)
    }

    /// Incrementar o token_version do usuário para invalidação instantânea de todas as sessões
    pub async fn increment_token_version(&self, user_id: &UserId) -> Result<u32, CredentialError> {
        let new_version: Option<i32> = sqlx::query_scalar(
            "UPDATE user_credentials 
             SET token_version = COALESCE(token_version, 1) + 1, updated_at = NOW()
             WHERE user_id = $1 
             RETURNING token_version"
        )
        .bind(user_id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;

        Ok(new_version.unwrap_or(1) as u32)
    }

    /// Buscar password_hash por tenant_id + user_id (para verificação na troca de senha)
    pub async fn get_password_hash_by_user_id(
        &self,
        tenant_id: TenantId,
        user_id: &UserId,
    ) -> Result<Option<String>, CredentialError> {
        let hash: Option<String> = sqlx::query_scalar(
            "SELECT password_hash FROM user_credentials
             WHERE tenant_id = $1 AND user_id = $2
             LIMIT 1"
        )
        .bind(tenant_id.as_uuid())
        .bind(user_id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;

        Ok(hash)
    }

    /// Atualizar senha atomicamente: atualiza password_hash, incrementa token_version
    /// e revoga todos os refresh tokens ativos do usuário.
    pub async fn update_password(
        &self,
        tenant_id: TenantId,
        user_id: &UserId,
        new_password_hash: &str,
    ) -> Result<u32, CredentialError> {
        let mut tx = self.pool.begin().await?;

        let new_version: Option<i32> = sqlx::query_scalar(
            "UPDATE user_credentials
             SET password_hash = $3,
                 token_version = COALESCE(token_version, 1) + 1,
                 updated_at = NOW()
             WHERE tenant_id = $1 AND user_id = $2
             RETURNING token_version"
        )
        .bind(tenant_id.as_uuid())
        .bind(user_id.as_uuid())
        .bind(new_password_hash)
        .fetch_optional(&mut *tx)
        .await?;

        let Some(version) = new_version else {
            return Err(CredentialError::NotFound);
        };

        sqlx::query(
            "UPDATE refresh_tokens SET is_revoked = TRUE WHERE tenant_id = $1 AND user_id = $2"
        )
        .bind(tenant_id.as_uuid())
        .bind(user_id.as_uuid())
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(version as u32)
    }

    /// Revogar todos os refresh tokens de um usuário dentro do tenant
    pub async fn revoke_all_user_refresh_tokens(
        &self,
        tenant_id: TenantId,
        user_id: &UserId,
    ) -> Result<(), CredentialError> {
        sqlx::query(
            "UPDATE refresh_tokens SET is_revoked = TRUE WHERE tenant_id = $1 AND user_id = $2"
        )
        .bind(tenant_id.as_uuid())
        .bind(user_id.as_uuid())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Salvar um novo refresh token
    pub async fn save_refresh_token(&self, token: &StoredRefreshToken) -> Result<(), CredentialError> {
        sqlx::query(
            "INSERT INTO refresh_tokens (id, user_id, tenant_id, token_hash, family_id, is_revoked, expires_at, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"
        )
        .bind(token.id)
        .bind(token.user_id)
        .bind(token.tenant_id)
        .bind(&token.token_hash)
        .bind(token.family_id)
        .bind(token.is_revoked)
        .bind(token.expires_at)
        .bind(token.created_at)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Buscar refresh token por hash
    pub async fn find_refresh_token_by_hash(&self, token_hash: &str) -> Result<Option<StoredRefreshToken>, CredentialError> {
        let row = sqlx::query_as::<_, StoredRefreshToken>(
            "SELECT id, user_id, tenant_id, token_hash, family_id, is_revoked, expires_at, created_at
             FROM refresh_tokens
             WHERE token_hash = $1
             LIMIT 1"
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row)
    }

    /// Revogar um refresh token individual
    pub async fn revoke_refresh_token(&self, token_hash: &str) -> Result<(), CredentialError> {
        sqlx::query("UPDATE refresh_tokens SET is_revoked = TRUE WHERE token_hash = $1")
            .bind(token_hash)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Revogar toda a família de refresh tokens (usado quando há detecção de reuso)
    pub async fn revoke_refresh_family(&self, family_id: sqlx::types::Uuid) -> Result<(), CredentialError> {
        sqlx::query("UPDATE refresh_tokens SET is_revoked = TRUE WHERE family_id = $1")
            .bind(family_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Rotacionar atomicamente um refresh token: marca o antigo como revogado e insere o novo
    pub async fn rotate_refresh_token(
        &self,
        old_token_hash: &str,
        new_token: &StoredRefreshToken,
    ) -> Result<(), CredentialError> {
        let mut tx = self.pool.begin().await?;

        sqlx::query("UPDATE refresh_tokens SET is_revoked = TRUE WHERE token_hash = $1")
            .bind(old_token_hash)
            .execute(&mut *tx)
            .await?;

        sqlx::query(
            "INSERT INTO refresh_tokens (id, user_id, tenant_id, token_hash, family_id, is_revoked, expires_at, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"
        )
        .bind(new_token.id)
        .bind(new_token.user_id)
        .bind(new_token.tenant_id)
        .bind(&new_token.token_hash)
        .bind(new_token.family_id)
        .bind(new_token.is_revoked)
        .bind(new_token.expires_at)
        .bind(new_token.created_at)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(())
    }
}

/// Representação do Refresh Token armazenado no banco
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct StoredRefreshToken {
    pub id: sqlx::types::Uuid,
    pub user_id: sqlx::types::Uuid,
    pub tenant_id: sqlx::types::Uuid,
    pub token_hash: String,
    pub family_id: sqlx::types::Uuid,
    pub is_revoked: bool,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}