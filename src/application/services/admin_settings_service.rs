use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

use crate::application::dtos::settings_dto::{
    OidcSettingsDto, OidcTestResultDto, SaveOidcSettingsDto, TestOidcConnectionDto,
};
use crate::application::services::auth_application_service::AuthApplicationService;
use crate::common::config::OidcConfig;
use crate::common::errors::{DomainError, ErrorKind};
use crate::domain::repositories::settings_repository::SettingsRepository;
use crate::infrastructure::repositories::pg::SettingsPgRepository;
use crate::infrastructure::services::oidc_service::OidcService;

/// Env var → admin-panel field it pins.
const OIDC_ENV_FIELDS: [(&str, &str); 12] = [
    ("OXICLOUD_OIDC_ENABLED", "enabled"),
    ("OXICLOUD_OIDC_ISSUER_URL", "issuer_url"),
    ("OXICLOUD_OIDC_CLIENT_ID", "client_id"),
    ("OXICLOUD_OIDC_CLIENT_SECRET", "client_secret"),
    ("OXICLOUD_OIDC_SCOPES", "scopes"),
    ("OXICLOUD_OIDC_AUTO_PROVISION", "auto_provision"),
    (
        "OXICLOUD_OIDC_AUTO_LINK_EMAIL_MATCH",
        "auto_link_email_match",
    ),
    ("OXICLOUD_OIDC_ADMIN_GROUPS", "admin_groups"),
    ("OXICLOUD_OIDC_GROUPS_CLAIM", "groups_claim"),
    ("OXICLOUD_OIDC_ALLOWED_GROUPS", "allowed_groups"),
    (
        "OXICLOUD_OIDC_DISABLE_PASSWORD_LOGIN",
        "disable_password_login",
    ),
    ("OXICLOUD_OIDC_PROVIDER_NAME", "provider_name"),
];

/// Admin settings service — manages platform configuration in the database.
///
/// Configuration priority: **env vars > DB settings > defaults**.
/// Supports hot-reloading OIDC configuration without server restart.
pub struct AdminSettingsService {
    settings_repo: Arc<SettingsPgRepository>,
    env_oidc_config: OidcConfig,
    auth_app_service: Arc<AuthApplicationService>,
    server_base_url: String,
}

impl AdminSettingsService {
    pub fn new(
        settings_repo: Arc<SettingsPgRepository>,
        env_oidc_config: OidcConfig,
        auth_app_service: Arc<AuthApplicationService>,
        server_base_url: String,
    ) -> Self {
        Self {
            settings_repo,
            env_oidc_config,
            auth_app_service,
            server_base_url,
        }
    }

    /// Auto-generated OIDC callback URL
    fn callback_url(&self) -> String {
        let base = self.server_base_url.trim_end_matches('/');
        format!("{}/api/auth/oidc/callback", base)
    }

    /// Detect which OIDC fields are overridden by environment variables
    fn get_env_overrides(&self) -> Vec<String> {
        OIDC_ENV_FIELDS
            .iter()
            .filter(|(env_key, _)| std::env::var(env_key).is_ok())
            .map(|(_, field_name)| field_name.to_string())
            .collect()
    }

    /// Apply environment variable overrides on top of a config
    fn apply_env_overrides(&self, config: &mut OidcConfig) {
        let e = &self.env_oidc_config;
        if std::env::var("OXICLOUD_OIDC_ENABLED").is_ok() {
            config.enabled = e.enabled;
        }
        if std::env::var("OXICLOUD_OIDC_ISSUER_URL").is_ok() {
            config.issuer_url = e.issuer_url.clone();
        }
        if std::env::var("OXICLOUD_OIDC_CLIENT_ID").is_ok() {
            config.client_id = e.client_id.clone();
        }
        if std::env::var("OXICLOUD_OIDC_CLIENT_SECRET").is_ok() {
            config.client_secret = e.client_secret.clone();
        }
        if std::env::var("OXICLOUD_OIDC_SCOPES").is_ok() {
            config.scopes = e.scopes.clone();
        }
        if std::env::var("OXICLOUD_OIDC_REDIRECT_URI").is_ok() {
            config.redirect_uri = e.redirect_uri.clone();
        }
        if std::env::var("OXICLOUD_OIDC_FRONTEND_URL").is_ok() {
            config.frontend_url = e.frontend_url.clone();
        }
        if std::env::var("OXICLOUD_OIDC_AUTO_PROVISION").is_ok() {
            config.auto_provision = e.auto_provision;
        }
        if std::env::var("OXICLOUD_OIDC_AUTO_LINK_EMAIL_MATCH").is_ok() {
            config.auto_link_email_match = e.auto_link_email_match;
        }
        if std::env::var("OXICLOUD_OIDC_ADMIN_GROUPS").is_ok() {
            config.admin_groups = e.admin_groups.clone();
        }
        if std::env::var("OXICLOUD_OIDC_GROUPS_CLAIM").is_ok() {
            config.groups_claim = e.groups_claim.clone();
        }
        if std::env::var("OXICLOUD_OIDC_ALLOWED_GROUPS").is_ok() {
            config.allowed_groups = e.allowed_groups.clone();
        }
        if std::env::var("OXICLOUD_OIDC_DISABLE_PASSWORD_LOGIN").is_ok() {
            config.disable_password_login = e.disable_password_login;
        }
        if std::env::var("OXICLOUD_OIDC_PROVIDER_NAME").is_ok() {
            config.provider_name = e.provider_name.clone();
        }
    }

    /// Load the effective OIDC config: DB settings + env var overrides + defaults.
    pub async fn load_effective_oidc_config(&self) -> Result<OidcConfig, DomainError> {
        let db = self.settings_repo.get_by_category("oidc").await?;
        Ok(self.effective_from_db(&db))
    }

    fn effective_from_db(&self, db: &HashMap<String, String>) -> OidcConfig {
        let d = OidcConfig::default();
        // Login breaks on a blank scope, claim path or button label, so blank = default.
        let non_blank = |key: &str| db.get(key).filter(|v| !v.trim().is_empty()).cloned();

        let mut config = OidcConfig {
            enabled: db
                .get("oidc.enabled")
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.enabled),
            issuer_url: db.get("oidc.issuer_url").cloned().unwrap_or(d.issuer_url),
            client_id: db.get("oidc.client_id").cloned().unwrap_or(d.client_id),
            client_secret: db
                .get("oidc.client_secret")
                .cloned()
                .unwrap_or(d.client_secret),
            redirect_uri: self.callback_url(),
            scopes: non_blank("oidc.scopes").unwrap_or(d.scopes),
            frontend_url: self.server_base_url.clone(),
            auto_provision: db
                .get("oidc.auto_provision")
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.auto_provision),
            admin_groups: db
                .get("oidc.admin_groups")
                .cloned()
                .unwrap_or(d.admin_groups),
            groups_claim: non_blank("oidc.groups_claim").unwrap_or(d.groups_claim),
            allowed_groups: db
                .get("oidc.allowed_groups")
                .cloned()
                .unwrap_or(d.allowed_groups),
            disable_password_login: db
                .get("oidc.disable_password_login")
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.disable_password_login),
            provider_name: non_blank("oidc.provider_name").unwrap_or(d.provider_name),
            auto_link_email_match: db
                .get("oidc.auto_link_email_match")
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.auto_link_email_match),
        };

        // Env vars override DB
        self.apply_env_overrides(&mut config);
        config
    }

    /// Get OIDC settings for display in admin UI (secrets masked).
    pub async fn get_oidc_settings(&self) -> Result<OidcSettingsDto, DomainError> {
        let db = self.settings_repo.get_by_category("oidc").await?;

        let has_secret = db
            .get("oidc.client_secret")
            .map(|s| !s.is_empty())
            .unwrap_or(false)
            || std::env::var("OXICLOUD_OIDC_CLIENT_SECRET")
                .map(|s| !s.is_empty())
                .unwrap_or(false);

        // Load effective config with env var overrides applied
        let effective = self.load_effective_oidc_config().await?;

        // #117: redirect_uri may be a comma-separated list of origins. Show each
        // callback as its own entry so the admin registers them all in the IdP;
        // callback_url stays the primary for the single-origin UI. A parse error
        // can't reach here (startup refuses it), but fall back to the raw value.
        let callback_urls: Vec<String> = match effective.redirects() {
            Ok(list) => list.into_iter().map(|r| r.uri).collect(),
            Err(_) => vec![effective.redirect_uri.clone()],
        };
        let callback_url = callback_urls
            .first()
            .cloned()
            .unwrap_or_else(|| effective.redirect_uri.clone());

        Ok(OidcSettingsDto {
            enabled: effective.enabled,
            issuer_url: effective.issuer_url,
            client_id: effective.client_id,
            client_secret_set: has_secret,
            scopes: effective.scopes,
            auto_provision: effective.auto_provision,
            admin_groups: effective.admin_groups,
            groups_claim: effective.groups_claim,
            allowed_groups: effective.allowed_groups,
            disable_password_login: effective.disable_password_login,
            provider_name: effective.provider_name,
            callback_url,
            callback_urls,
            env_overrides: self.get_env_overrides(),
        })
    }

    /// First env var that pins a field `dto` tries to change. The env value
    /// always wins, so saving it would succeed and change nothing (#251).
    fn env_locked_conflict(&self, dto: &SaveOidcSettingsDto) -> Option<&'static str> {
        let e = &self.env_oidc_config;
        let locked = self.get_env_overrides();
        let text =
            |v: &Option<String>, env: &str| v.as_deref().is_some_and(|v| v.trim() != env.trim());
        let differs = |field: &str| match field {
            "enabled" => dto.enabled != e.enabled,
            "issuer_url" => dto.issuer_url.trim() != e.issuer_url.trim(),
            "client_id" => dto.client_id.trim() != e.client_id.trim(),
            "client_secret" => dto
                .client_secret
                .as_deref()
                .is_some_and(|s| !s.is_empty() && s != e.client_secret),
            "scopes" => text(&dto.scopes, &e.scopes),
            "auto_provision" => dto.auto_provision.is_some_and(|v| v != e.auto_provision),
            "admin_groups" => text(&dto.admin_groups, &e.admin_groups),
            "groups_claim" => text(&dto.groups_claim, &e.groups_claim),
            "allowed_groups" => text(&dto.allowed_groups, &e.allowed_groups),
            "disable_password_login" => dto
                .disable_password_login
                .is_some_and(|v| v != e.disable_password_login),
            "provider_name" => text(&dto.provider_name, &e.provider_name),
            // Not in the save DTO, so a save cannot change it.
            _ => false,
        };
        OIDC_ENV_FIELDS
            .iter()
            .find(|(_, field)| locked.iter().any(|l| l == field) && differs(field))
            .map(|(var, _)| *var)
    }

    /// Save OIDC settings to DB and hot-reload the OIDC service.
    pub async fn save_oidc_settings(
        &self,
        dto: SaveOidcSettingsDto,
        updated_by: Uuid,
    ) -> Result<(), DomainError> {
        if let Some(var) = self.env_locked_conflict(&dto) {
            return Err(DomainError::new(
                ErrorKind::Conflict,
                "OidcSettings",
                format!(
                    "{var} is set in the server environment and overrides this setting; change it there"
                ),
            ));
        }
        // Without both nothing is reloaded: the old provider and its group rules
        // stayed in force after a 200.
        if dto.enabled && (dto.issuer_url.trim().is_empty() || dto.client_id.trim().is_empty()) {
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "OidcSettings",
                "OIDC needs an issuer URL and a client ID to be enabled",
            ));
        }
        if dto.enabled
            && dto.client_secret.as_deref().unwrap_or("").is_empty()
            && self
                .load_effective_oidc_config()
                .await?
                .client_secret
                .is_empty()
        {
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "OidcSettings",
                "OIDC needs a client secret to be enabled",
            ));
        }
        // #1001: refuse a bad path here, not at the next login. Blank = default.
        if let Some(ref v) = dto.groups_claim
            && !v.trim().is_empty()
            && let Err(msg) = crate::common::config::ClaimPath::parse(v)
        {
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "OidcSettings",
                msg,
            ));
        }
        let cat = "oidc";
        let by = Some(updated_by);

        self.settings_repo
            .set("oidc.enabled", &dto.enabled.to_string(), cat, false, by)
            .await?;
        self.settings_repo
            .set("oidc.issuer_url", &dto.issuer_url, cat, false, by)
            .await?;
        self.settings_repo
            .set("oidc.client_id", &dto.client_id, cat, false, by)
            .await?;

        if let Some(ref secret) = dto.client_secret
            && !secret.is_empty()
        {
            self.settings_repo
                .set("oidc.client_secret", secret, cat, true, by)
                .await?;
        }
        if let Some(ref v) = dto.scopes {
            self.settings_repo
                .set("oidc.scopes", v, cat, false, by)
                .await?;
        }
        if let Some(v) = dto.auto_provision {
            self.settings_repo
                .set("oidc.auto_provision", &v.to_string(), cat, false, by)
                .await?;
        }
        if let Some(ref v) = dto.admin_groups {
            self.settings_repo
                .set("oidc.admin_groups", v, cat, false, by)
                .await?;
        }
        if let Some(ref v) = dto.groups_claim {
            self.settings_repo
                .set("oidc.groups_claim", v.trim(), cat, false, by)
                .await?;
        }
        if let Some(ref v) = dto.allowed_groups {
            self.settings_repo
                .set("oidc.allowed_groups", v, cat, false, by)
                .await?;
        }
        if let Some(v) = dto.disable_password_login {
            self.settings_repo
                .set(
                    "oidc.disable_password_login",
                    &v.to_string(),
                    cat,
                    false,
                    by,
                )
                .await?;
        }
        if let Some(ref v) = dto.provider_name {
            self.settings_repo
                .set("oidc.provider_name", v, cat, false, by)
                .await?;
        }

        // Hot-reload OIDC service
        let eff = self.load_effective_oidc_config().await?;
        if eff.enabled
            && !eff.issuer_url.is_empty()
            && !eff.client_id.is_empty()
            && !eff.client_secret.is_empty()
        {
            let svc = Arc::new(OidcService::new(eff.clone()));
            self.auth_app_service.reload_oidc(svc, eff);
            tracing::info!("OIDC service hot-reloaded with new configuration");
        } else if !eff.enabled {
            self.auth_app_service.disable_oidc();
            tracing::info!("OIDC service disabled via admin panel");
        }

        Ok(())
    }

    /// Test OIDC connection by fetching the discovery document.
    pub async fn test_oidc_connection(
        &self,
        dto: TestOidcConnectionDto,
    ) -> Result<OidcTestResultDto, DomainError> {
        let issuer = dto.issuer_url.trim_end_matches('/');
        let discovery_url = format!("{}/.well-known/openid-configuration", issuer);

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|e| {
                DomainError::new(
                    ErrorKind::InternalError,
                    "OIDC",
                    format!("HTTP client error: {}", e),
                )
            })?;

        let resp = match client.get(&discovery_url).send().await {
            Ok(r) => r,
            Err(e) => {
                // Same cause chain and warning as runtime discovery.
                // The DTO message is what the admin UI shows; the warning
                // is what shows up in the container log. The request URL
                // is stripped inside the formatter. See AtalayaLabs/OxiCloud#699.
                let message = OidcService::format_discovery_connection_error(e);
                return Ok(OidcTestResultDto {
                    success: false,
                    message,
                    issuer: None,
                    authorization_endpoint: None,
                    token_endpoint: None,
                    userinfo_endpoint: None,
                    provider_name_suggestion: None,
                });
            }
        };

        if !resp.status().is_success() {
            return Ok(OidcTestResultDto {
                success: false,
                message: format!(
                    "OIDC discovery returned HTTP {} — the Issuer URL may be incorrect.",
                    resp.status()
                ),
                issuer: None,
                authorization_endpoint: None,
                token_endpoint: None,
                userinfo_endpoint: None,
                provider_name_suggestion: None,
            });
        }

        #[derive(serde::Deserialize)]
        struct Discovery {
            issuer: Option<String>,
            authorization_endpoint: Option<String>,
            token_endpoint: Option<String>,
            userinfo_endpoint: Option<String>,
        }

        let disc: Discovery = match resp.json().await {
            Ok(d) => d,
            Err(e) => {
                return Ok(OidcTestResultDto {
                    success: false,
                    message: format!("Invalid discovery document: {}", e),
                    issuer: None,
                    authorization_endpoint: None,
                    token_endpoint: None,
                    userinfo_endpoint: None,
                    provider_name_suggestion: None,
                });
            }
        };

        // Suggest provider name from hostname
        let suggestion = issuer
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .split('/')
            .next()
            .and_then(|host| {
                let parts: Vec<&str> = host.split('.').collect();
                let name = if parts.len() >= 2 { parts[0] } else { host };
                let mut c = name.chars();
                c.next().map(|f| f.to_uppercase().to_string() + c.as_str())
            });

        Ok(OidcTestResultDto {
            success: true,
            message: "OIDC provider is reachable and returned a valid discovery document.".into(),
            issuer: disc.issuer,
            authorization_endpoint: disc.authorization_endpoint,
            token_endpoint: disc.token_endpoint,
            userinfo_endpoint: disc.userinfo_endpoint,
            provider_name_suggestion: suggestion,
        })
    }

    // ========================================================================
    // System Initialization
    // ========================================================================

    /// Check if the system has been initialized (first admin created).
    /// Returns `true` if the `system_initialized` flag is set to `"true"` in the DB.
    pub async fn is_system_initialized(&self) -> bool {
        match self.settings_repo.get("system_initialized").await {
            Ok(Some(val)) => val == "true",
            _ => false, // fail-closed: if DB error or key absent, system is NOT initialized
        }
    }

    /// Mark the system as initialized after the first admin is created.
    pub async fn mark_system_initialized(&self, admin_user_id: Uuid) -> Result<(), DomainError> {
        self.settings_repo
            .set(
                "system_initialized",
                "true",
                "system",
                false,
                Some(admin_user_id),
            )
            .await
    }

    /// Atomically try to claim system initialization.
    ///
    /// Returns `Ok(true)` if this call was the one that marked the system as
    /// initialized (the caller "won" the race), or `Ok(false)` if another
    /// request already did it.  This eliminates the race-condition window
    /// between `is_system_initialized()` and `mark_system_initialized()`.
    pub async fn try_claim_initialization(&self, admin_user_id: Uuid) -> Result<bool, DomainError> {
        self.settings_repo
            .try_claim_initialization(admin_user_id)
            .await
    }

    /// Release a previously-held initialization claim.
    ///
    /// Called by the setup handler when admin creation fails downstream
    /// of `try_claim_initialization` (e.g. password validation refused
    /// the request). Without this rollback the placeholder claim
    /// persists in `auth.admin_settings` with `updated_by =
    /// Uuid::nil()` and no user row backing it — every subsequent
    /// setup attempt then bounces with "System is already initialized"
    /// and the operator has to drop the DB to recover.
    /// See AtalayaLabs/OxiCloud#677.
    pub async fn release_initialization_claim(&self) -> Result<(), DomainError> {
        self.settings_repo.delete("system_initialized").await
    }

    // ========================================================================
    // Registration Control
    // ========================================================================

    /// Check if public self-registration is enabled.
    /// Priority: env var `OXICLOUD_DISABLE_REGISTRATION` > DB setting > default (true).
    pub async fn get_registration_enabled(&self) -> bool {
        // Env var override takes priority
        if let Ok(val) = std::env::var("OXICLOUD_DISABLE_REGISTRATION") {
            return !matches!(val.to_lowercase().as_str(), "true" | "1" | "yes");
        }
        // Check DB setting
        match self.settings_repo.get("registration_enabled").await {
            Ok(Some(val)) => val == "true",
            _ => true, // default: enabled
        }
    }

    /// Enable or disable public self-registration.
    pub async fn set_registration_enabled(
        &self,
        enabled: bool,
        updated_by: Uuid,
    ) -> Result<(), DomainError> {
        self.settings_repo
            .set(
                "registration_enabled",
                if enabled { "true" } else { "false" },
                "general",
                false,
                Some(updated_by),
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log buffer").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedBuf {
        type Writer = SharedBuf;

        fn make_writer(&'a self) -> Self::Writer {
            SharedBuf(Arc::clone(&self.0))
        }
    }

    /// `test_oidc_connection` only needs the service to exist; the send
    /// path never touches the database. A lazy pool stays unconnected.
    fn service() -> AdminSettingsService {
        let pool = Arc::new(
            sqlx::postgres::PgPoolOptions::new()
                .acquire_timeout(std::time::Duration::from_millis(100))
                .connect_lazy("postgres://oxicloud@127.0.0.1:1/oxicloud")
                .expect("lazy pool"),
        );
        let auth = Arc::new(AuthApplicationService::new(
            Arc::new(crate::infrastructure::repositories::UserPgRepository::new(
                pool.clone(),
            )),
            Arc::new(crate::infrastructure::repositories::SessionPgRepository::new(pool.clone())),
            Arc::new(
                crate::infrastructure::services::password_hasher::Argon2PasswordHasher::new(
                    8, 1, 1,
                ),
            ),
            Arc::new(
                crate::infrastructure::services::jwt_service::JwtTokenService::new(
                    "test-secret-do-not-use-in-prod-minimum-32-chars".to_string(),
                    3600,
                    86400,
                ),
            ),
            std::path::PathBuf::from("/tmp"),
        ));
        AdminSettingsService::new(
            Arc::new(SettingsPgRepository::new(pool)),
            OidcConfig::default(),
            auth,
            "http://127.0.0.1".to_string(),
        )
    }

    fn cleared_dto() -> SaveOidcSettingsDto {
        let blank = || Some(String::new());
        SaveOidcSettingsDto {
            enabled: false,
            issuer_url: String::new(),
            client_id: String::new(),
            client_secret: None,
            scopes: blank(),
            auto_provision: None,
            admin_groups: blank(),
            groups_claim: blank(),
            allowed_groups: blank(),
            disable_password_login: None,
            provider_name: blank(),
        }
    }

    // A cleared group list is really empty; a cleared scope, claim path or
    // name reads back as its default, since login breaks on a blank one.
    #[tokio::test(flavor = "current_thread")]
    async fn cleared_fields_read_back_as_empty_or_default() {
        let _g = crate::common::config::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let db = [
            "scopes",
            "admin_groups",
            "groups_claim",
            "allowed_groups",
            "provider_name",
        ]
        .map(|f| (format!("oidc.{f}"), String::new()))
        .into();
        let cfg = service().effective_from_db(&db);
        assert_eq!(cfg.allowed_groups, "");
        assert_eq!(cfg.admin_groups, "");
        assert_eq!(cfg.scopes, "openid profile email");
        assert_eq!(cfg.groups_claim, "groups");
        assert_eq!(cfg.provider_name, "SSO");
    }

    // Clearing the claim path was refused with 400. The save now gets past
    // validation and stops at the unreachable test DB.
    #[test]
    fn cleared_groups_claim_passes_validation() {
        let _g = crate::common::config::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let err = tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async {
                service()
                    .save_oidc_settings(cleared_dto(), Uuid::nil())
                    .await
            })
            .expect_err("no database");
        assert_eq!(err.kind, ErrorKind::InternalError, "{err}");
    }

    // The form sends every field: an env-locked one may be echoed back, even
    // when empty, but clearing a locked value stays refused.
    #[tokio::test(flavor = "current_thread")]
    async fn env_locked_field_can_be_echoed_but_not_cleared() {
        let _g = crate::common::config::ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // SAFETY: ENV_TEST_LOCK serialises every test touching these keys.
        unsafe { std::env::set_var("OXICLOUD_OIDC_ALLOWED_GROUPS", "x") };
        let mut svc = service();
        svc.env_oidc_config.allowed_groups = String::new();
        let echoed = svc.env_locked_conflict(&cleared_dto());
        svc.env_oidc_config.allowed_groups = "staff".into();
        let cleared = svc.env_locked_conflict(&cleared_dto());
        unsafe { std::env::remove_var("OXICLOUD_OIDC_ALLOWED_GROUPS") };
        assert_eq!(echoed, None);
        assert_eq!(cleared, Some("OXICLOUD_OIDC_ALLOWED_GROUPS"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_oidc_connection_send_error_reports_cause_without_credentials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let issuer_url = format!(
            "http://sentinel-user:sentinel-pass@127.0.0.1:{port}?client_secret=sentinel-query"
        );
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(
                "oxicloud::infrastructure::services::oidc_service=warn",
            ))
            .with_ansi(false)
            .with_writer(SharedBuf(buf.clone()))
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let result = service()
            .test_oidc_connection(TestOidcConnectionDto { issuer_url })
            .await
            .expect("connection failure is a result, not an error");
        drop(_guard);
        let logs = String::from_utf8(buf.lock().expect("log buffer").clone()).expect("utf8 logs");

        assert!(!result.success);
        assert!(result.issuer.is_none());
        assert!(result.authorization_endpoint.is_none());
        assert!(result.message.contains(" -> "), "{}", result.message);
        assert!(
            result.message.contains("container CA store"),
            "{}",
            result.message
        );
        assert!(
            !result.message.contains("sentinel-user"),
            "{}",
            result.message
        );
        assert!(
            !result.message.contains("sentinel-pass"),
            "{}",
            result.message
        );
        assert!(
            !result.message.contains("sentinel-query"),
            "{}",
            result.message
        );
        assert!(logs.contains("OIDC discovery connection failed"), "{logs}");
        assert!(!logs.contains("sentinel-user"), "{logs}");
        assert!(!logs.contains("sentinel-pass"), "{logs}");
        assert!(!logs.contains("sentinel-query"), "{logs}");
        assert!(!logs.contains("TestOidcConnectionDto"), "{logs}");
    }
}
