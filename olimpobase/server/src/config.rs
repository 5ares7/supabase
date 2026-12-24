//! Runtime configuration, loaded from environment variables.
//!
//! Secrets (database password, JWT secret) are only ever read from the
//! environment or a local `.env` file that is excluded from version control.

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use crate::{error::ConfigError, functions::FunctionsConfig};

/// Minimum accepted length, in bytes, for the HS256 signing secret.
pub const MIN_JWT_SECRET_LEN: usize = 32;

/// The panel runs SQL as a superuser: a guessable password is not an option.
pub const MIN_PANEL_PASSWORD_LEN: usize = 16;

#[derive(Clone)]
pub struct Config {
    pub bind_addr: SocketAddr,
    pub database_url: String,
    pub db_pool_size: usize,
    /// Postgres schema exposed through the REST API.
    pub db_schema: String,
    pub jwt_secret: String,
    /// Expected `aud` claim. When `None`, the audience is not checked.
    pub jwt_audience: Option<String>,
    /// Hard upper bound on rows returned by a single read.
    pub max_rows: i64,
    pub statement_timeout: Duration,
    pub request_timeout: Duration,
    pub body_limit_bytes: usize,
    pub rate_limit_per_second: u32,
    pub rate_limit_burst: u32,
    /// Read the client IP from the last `X-Forwarded-For` entry, which is the one
    /// appended by the trusted reverse proxy. Only enable behind such a proxy.
    pub trust_proxy_headers: bool,
    /// Allowed CORS origins. Empty means no cross-origin access.
    pub cors_origins: Vec<String>,
    /// Superuser connection. Used by `migrate` and, when
    /// `sql_api_enabled` is set, by the `/pg` endpoint.
    pub admin_database_url: Option<String>,
    /// Expose `/pg/query` (arbitrary SQL for the dashboard, `service_role` only).
    pub sql_api_enabled: bool,
    /// Web administration panel. Absent means the panel is not served.
    pub panel: Option<PanelConfig>,
    /// Public base URL of this server, without trailing slash.
    pub external_url: String,
    pub auth: AuthConfig,
    pub storage: StorageConfig,
    pub realtime: RealtimeConfig,
    pub functions: FunctionsConfig,
}

/// Single administrator account of the web panel.
#[derive(Clone)]
pub struct PanelConfig {
    pub username: String,
    pub password: String,
}

#[derive(Clone, Debug)]
pub struct AuthConfig {
    /// Default redirect target after email verification.
    pub site_url: String,
    /// Extra redirect targets accepted from clients. `*` is allowed as a suffix.
    pub redirect_allow_list: Vec<String>,
    pub access_token_ttl: Duration,
    pub refresh_token_ttl: Duration,
    pub disable_signup: bool,
    /// Skip email confirmation on signup.
    pub autoconfirm: bool,
    pub password_min_length: usize,
    /// An email change needs the current address to approve it too.
    pub secure_email_change: bool,
    /// Password changes on sessions older than a day need an emailed code.
    pub require_reauthentication: bool,
    /// Allow `signUp` without email or phone (`signInAnonymously`).
    pub anonymous_users: bool,
    /// Requests per minute and IP accepted by credential endpoints.
    pub rate_limit_per_minute: u32,
    pub smtp: Option<SmtpConfig>,
    /// Text messages are handed to this webhook; phone sign in needs it.
    pub sms_hook: Option<SmsHook>,
    /// Accept phone numbers without a code.
    pub sms_autoconfirm: bool,
    /// Postgres function, `schema.function`, that rewrites access token claims.
    pub access_token_hook: Option<String>,
    pub oauth: Vec<OAuthProvider>,
    /// Extra authority trusted for provider endpoints (PEM).
    pub oauth_ca_file: Option<PathBuf>,
}

#[derive(Clone)]
pub struct SmtpConfig {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub from: String,
    pub tls: SmtpTls,
    /// PEM certificates trusted in addition to the public roots, for a relay
    /// with a private certificate authority.
    pub ca_file: Option<PathBuf>,
}

/// How the connection to the relay is protected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmtpTls {
    /// Implicit TLS on port 465, mandatory STARTTLS elsewhere.
    Auto,
    Starttls,
    Implicit,
    /// Plain text, only for a relay on a trusted network.
    Off,
}

impl std::str::FromStr for SmtpTls {
    type Err = ();
    fn from_str(value: &str) -> Result<Self, ()> {
        match value {
            "true" => Ok(Self::Auto),
            "starttls" => Ok(Self::Starttls),
            "implicit" => Ok(Self::Implicit),
            "false" => Ok(Self::Off),
            _ => Err(()),
        }
    }
}

impl std::fmt::Debug for SmtpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmtpConfig").field("host", &self.host).field("port", &self.port).finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct StorageConfig {
    /// Directory that holds object contents.
    pub root: PathBuf,
    /// Upper bound for a single object, on top of per-bucket limits.
    pub max_object_bytes: u64,
}

#[derive(Clone, Debug)]
pub struct RealtimeConfig {
    /// Stream table changes. Needs `wal_level = logical`.
    pub postgres_changes: bool,
    pub poll_interval: Duration,
    pub max_connections: usize,
    pub max_channels_per_connection: usize,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn required(name: &'static str) -> Result<String, ConfigError> {
    var(name).ok_or(ConfigError::Missing(name))
}

fn parsed<T: std::str::FromStr>(name: &'static str, default: T) -> Result<T, ConfigError> {
    match var(name) {
        None => Ok(default),
        Some(raw) => raw.parse().map_err(|_| ConfigError::Invalid(name)),
    }
}

fn list(name: &str) -> Vec<String> {
    var(name).map(|v| v.split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect()).unwrap_or_default()
}

/// Where and how to ask for a text message to be sent.
#[derive(Clone)]
pub struct SmsHook {
    pub url: String,
    /// Standard Webhooks signing secret, `v1,whsec_<base64>`.
    pub secret: String,
}

/// The secret never reaches a log.
impl std::fmt::Debug for SmsHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmsHook").field("url", &self.url).finish_non_exhaustive()
    }
}

/// A `schema.function` name safe to place in a statement, quoted.
pub fn qualified_name(name: String) -> Option<String> {
    let plain = |part: &str| {
        part.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && part.len() <= 63
            && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    let (schema, function) = name.split_once('.')?;
    (plain(schema) && plain(function)).then(|| format!("\"{schema}\".\"{function}\""))
}

const GOOGLE_ISSUER: &str = "https://accounts.google.com";

/// An external identity provider users can sign in with.
#[derive(Clone)]
pub struct OAuthProvider {
    pub name: String,
    /// The first one is used to start flows; ID tokens are accepted for any.
    pub client_ids: Vec<String>,
    pub secret: String,
    /// OpenID Connect issuer. `None` only for GitHub, which has no discovery.
    pub issuer: Option<String>,
    pub scopes: Vec<String>,
    pub github: GithubEndpoints,
}

/// The secret never reaches a log.
impl std::fmt::Debug for OAuthProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthProvider").field("name", &self.name).field("issuer", &self.issuer).finish_non_exhaustive()
    }
}

/// Overridable for GitHub Enterprise.
#[derive(Debug, Clone)]
pub struct GithubEndpoints {
    pub authorize: String,
    pub token: String,
    pub api: String,
}

impl Default for GithubEndpoints {
    fn default() -> Self {
        Self {
            authorize: "https://github.com/login/oauth/authorize".into(),
            token: "https://github.com/login/oauth/access_token".into(),
            api: "https://api.github.com".into(),
        }
    }
}

/// Every `OB_OAUTH_<NAME>_CLIENT_ID` declares a provider called `<name>`.
fn oauth_providers() -> Result<Vec<OAuthProvider>, ConfigError> {
    let mut names: Vec<String> = std::env::vars_os()
        .filter_map(|(key, _)| {
            let name = key.to_str()?.strip_prefix("OB_OAUTH_")?.strip_suffix("_CLIENT_ID")?;
            (!name.is_empty()).then(|| name.to_owned())
        })
        .collect();
    names.sort();
    let mut providers = Vec::new();
    for upper in names {
        let setting = |suffix: &str| var(&format!("OB_OAUTH_{upper}_{suffix}"));
        let client_ids = list(&format!("OB_OAUTH_{upper}_CLIENT_ID"));
        if client_ids.is_empty() {
            continue;
        }
        let name = upper.to_ascii_lowercase();
        let github = GithubEndpoints::default();
        let issuer = setting("ISSUER").or_else(|| (name == "google").then(|| GOOGLE_ISSUER.to_owned()));
        if issuer.is_none() && name != "github" {
            return Err(ConfigError::Invalid("OB_OAUTH_<NAME>_ISSUER is required for OpenID providers"));
        }
        providers.push(OAuthProvider {
            client_ids,
            secret: setting("SECRET").ok_or(ConfigError::Invalid("OB_OAUTH_<NAME>_SECRET is required"))?,
            scopes: list(&format!("OB_OAUTH_{upper}_SCOPES")),
            github: GithubEndpoints {
                authorize: setting("AUTHORIZE_URL").unwrap_or(github.authorize),
                token: setting("TOKEN_URL").unwrap_or(github.token),
                api: setting("API_URL").unwrap_or(github.api),
            },
            issuer,
            name,
        });
    }
    Ok(providers)
}

fn url(name: &str, default: &str) -> String {
    var(name).unwrap_or_else(|| default.into()).trim_end_matches('/').to_owned()
}

impl Config {
    /// Defaults for tests and embedding; every limit matches `from_env`.
    pub fn with_defaults(database_url: String, jwt_secret: String) -> Self {
        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            database_url,
            db_pool_size: 8,
            db_schema: "public".into(),
            jwt_secret,
            jwt_audience: None,
            max_rows: 1000,
            statement_timeout: Duration::from_secs(8),
            request_timeout: Duration::from_secs(15),
            body_limit_bytes: 1024 * 1024,
            rate_limit_per_second: 50,
            rate_limit_burst: 100,
            trust_proxy_headers: false,
            cors_origins: vec![],
            admin_database_url: None,
            sql_api_enabled: false,
            panel: None,
            external_url: "http://127.0.0.1:8080".into(),
            auth: AuthConfig {
                site_url: "http://127.0.0.1:3000".into(),
                redirect_allow_list: vec![],
                access_token_ttl: Duration::from_secs(3600),
                refresh_token_ttl: Duration::from_secs(30 * 86_400),
                disable_signup: false,
                autoconfirm: false,
                password_min_length: 8,
                secure_email_change: true,
                require_reauthentication: false,
                anonymous_users: false,
                rate_limit_per_minute: 30,
                smtp: None,
                sms_hook: None,
                sms_autoconfirm: false,
                access_token_hook: None,
                oauth: vec![],
                oauth_ca_file: None,
            },
            storage: StorageConfig { root: "./data/storage".into(), max_object_bytes: 50 * 1024 * 1024 },
            realtime: RealtimeConfig {
                postgres_changes: true,
                poll_interval: Duration::from_millis(200),
                max_connections: 1000,
                max_channels_per_connection: 100,
            },
            functions: FunctionsConfig {
                deno: None,
                root: "./data/functions".into(),
                request_timeout: Duration::from_secs(150),
                idle_timeout: Duration::from_secs(300),
                memory_mb: 256,
                body_limit_bytes: 20 * 1024 * 1024,
            },
        }
    }

    pub fn from_env() -> Result<Self, ConfigError> {
        let config = Self {
            bind_addr: parsed("OB_BIND_ADDR", SocketAddr::from(([127, 0, 0, 1], 8080)))?,
            database_url: required("OB_DATABASE_URL")?,
            db_pool_size: parsed("OB_DB_POOL_SIZE", 16)?,
            db_schema: var("OB_DB_SCHEMA").unwrap_or_else(|| "public".into()),
            jwt_secret: required("OB_JWT_SECRET")?,
            jwt_audience: var("OB_JWT_AUDIENCE"),
            max_rows: parsed("OB_MAX_ROWS", 1000)?,
            statement_timeout: Duration::from_millis(parsed("OB_STATEMENT_TIMEOUT_MS", 8000)?),
            request_timeout: Duration::from_millis(parsed("OB_REQUEST_TIMEOUT_MS", 15000)?),
            body_limit_bytes: parsed("OB_BODY_LIMIT_BYTES", 1024 * 1024)?,
            rate_limit_per_second: parsed("OB_RATE_LIMIT_PER_SECOND", 50)?,
            rate_limit_burst: parsed("OB_RATE_LIMIT_BURST", 100)?,
            trust_proxy_headers: parsed("OB_TRUST_PROXY_HEADERS", false)?,
            cors_origins: list("OB_CORS_ORIGINS"),
            admin_database_url: var("OB_ADMIN_DATABASE_URL"),
            sql_api_enabled: parsed("OB_SQL_API_ENABLED", false)?,
            panel: var("OB_PANEL_PASSWORD").map(|password| PanelConfig {
                username: var("OB_PANEL_USER").unwrap_or_else(|| "admin".into()),
                password,
            }),
            external_url: url("OB_EXTERNAL_URL", "http://127.0.0.1:8080"),
            auth: AuthConfig {
                site_url: url("OB_SITE_URL", "http://127.0.0.1:3000"),
                redirect_allow_list: list("OB_REDIRECT_URLS"),
                access_token_ttl: Duration::from_secs(parsed("OB_ACCESS_TOKEN_TTL_SECS", 3600)?),
                refresh_token_ttl: Duration::from_secs(parsed("OB_REFRESH_TOKEN_TTL_SECS", 30 * 86_400)?),
                disable_signup: parsed("OB_DISABLE_SIGNUP", false)?,
                autoconfirm: parsed("OB_AUTOCONFIRM", false)?,
                password_min_length: parsed("OB_PASSWORD_MIN_LENGTH", 8)?,
                secure_email_change: parsed("OB_SECURE_EMAIL_CHANGE", true)?,
                require_reauthentication: parsed("OB_REQUIRE_REAUTHENTICATION", false)?,
                anonymous_users: parsed("OB_ANONYMOUS_USERS", false)?,
                rate_limit_per_minute: parsed("OB_AUTH_RATE_LIMIT_PER_MINUTE", 30)?,
                oauth: oauth_providers()?,
                oauth_ca_file: var("OB_OAUTH_CA_FILE").map(PathBuf::from),
                sms_hook: match var("OB_SMS_HOOK_URL") {
                    None => None,
                    Some(url) => Some(SmsHook { url, secret: required("OB_SMS_HOOK_SECRET")? }),
                },
                sms_autoconfirm: parsed("OB_SMS_AUTOCONFIRM", false)?,
                access_token_hook: var("OB_ACCESS_TOKEN_HOOK")
                    .map(|name| qualified_name(name).ok_or(ConfigError::Invalid("OB_ACCESS_TOKEN_HOOK")))
                    .transpose()?,
                smtp: match var("OB_SMTP_HOST") {
                    None => None,
                    Some(host) => Some(SmtpConfig {
                        host,
                        port: parsed("OB_SMTP_PORT", 587)?,
                        username: var("OB_SMTP_USER"),
                        password: var("OB_SMTP_PASSWORD"),
                        from: required("OB_SMTP_FROM")?,
                        tls: parsed("OB_SMTP_TLS", SmtpTls::Auto)?,
                        ca_file: var("OB_SMTP_CA_FILE").map(PathBuf::from),
                    }),
                },
            },
            storage: StorageConfig {
                root: var("OB_STORAGE_DIR").unwrap_or_else(|| "./data/storage".into()).into(),
                max_object_bytes: parsed("OB_STORAGE_MAX_OBJECT_BYTES", 50 * 1024 * 1024)?,
            },
            realtime: RealtimeConfig {
                postgres_changes: parsed("OB_REALTIME_POSTGRES_CHANGES", true)?,
                poll_interval: Duration::from_millis(parsed("OB_REALTIME_POLL_MS", 200)?),
                max_connections: parsed("OB_REALTIME_MAX_CONNECTIONS", 1000)?,
                max_channels_per_connection: parsed("OB_REALTIME_MAX_CHANNELS", 100)?,
            },
            functions: FunctionsConfig {
                deno: var("OB_DENO").map(PathBuf::from),
                root: var("OB_FUNCTIONS_DIR").unwrap_or_else(|| "./data/functions".into()).into(),
                request_timeout: Duration::from_secs(parsed("OB_FUNCTIONS_TIMEOUT_SECS", 150)?),
                idle_timeout: Duration::from_secs(parsed("OB_FUNCTIONS_IDLE_SECS", 300)?),
                memory_mb: parsed("OB_FUNCTIONS_MEMORY_MB", 256)?,
                body_limit_bytes: parsed("OB_FUNCTIONS_BODY_LIMIT_BYTES", 20 * 1024 * 1024)?,
            },
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.jwt_secret.len() < MIN_JWT_SECRET_LEN {
            return Err(ConfigError::WeakSecret);
        }
        if self.max_rows < 1 {
            return Err(ConfigError::Invalid("OB_MAX_ROWS"));
        }
        if self.rate_limit_per_second == 0 || self.rate_limit_burst == 0 {
            return Err(ConfigError::Invalid("OB_RATE_LIMIT_PER_SECOND"));
        }
        if self.auth.rate_limit_per_minute == 0 {
            return Err(ConfigError::Invalid("OB_AUTH_RATE_LIMIT_PER_MINUTE"));
        }
        if self.panel.as_ref().is_some_and(|d| d.password.len() < MIN_PANEL_PASSWORD_LEN) {
            return Err(ConfigError::Invalid("OB_PANEL_PASSWORD"));
        }
        if self.panel.is_some() && !self.sql_api_enabled {
            return Err(ConfigError::Invalid("OB_SQL_API_ENABLED"));
        }
        if self.sql_api_enabled && self.admin_database_url.is_none() {
            return Err(ConfigError::Missing("OB_ADMIN_DATABASE_URL"));
        }
        let schemas = crate::schema::schema_list(&self.db_schema);
        if schemas.is_empty() || !schemas.iter().all(|s| crate::sql::is_plain_identifier(s)) {
            return Err(ConfigError::Invalid("OB_DB_SCHEMA"));
        }
        Ok(())
    }
}
