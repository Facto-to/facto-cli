use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Stored credentials for the authenticated Facto user.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub token: String,
    pub user_id: String,
    pub email: Option<String>,
    pub expires_at: DateTime<Utc>,
    /// API key for HMAC-authenticated requests (api_key auth mode).
    #[serde(default)]
    pub api_key: Option<String>,
    /// HMAC signing key (required with api_key).
    #[serde(default)]
    pub signing_key: Option<String>,
    /// Authentication mode: "facto-cli", a legacy session, "api_key", or "dev".
    #[serde(default)]
    pub auth_mode: Option<String>,
    /// API authority used by this first-party grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_authority: Option<String>,
    /// Deposit addresses per chain (e.g., {"arbitrum": "0xfc8a..."}).
    /// Set via `facto config --deposit-address arbitrum 0x...`
    #[serde(default)]
    pub deposit_addresses: Option<std::collections::HashMap<String, String>>,
}

/// Returns `~/.facto/`, creating it if it does not exist.
pub fn facto_dir() -> Result<PathBuf> {
    let dir = if let Some(path) = std::env::var_os("FACTO_CLI_DIR") {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            anyhow::bail!("FACTO_CLI_DIR must be an absolute path");
        }
        path
    } else {
        dirs::home_dir()
            .context("Could not determine home directory")?
            .join(".facto")
    };
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("Failed to create directory: {}", dir.display()))?;
    Ok(dir)
}

/// Returns the path to `~/.facto/credentials.json`.
pub fn credentials_path() -> Result<PathBuf> {
    Ok(facto_dir()?.join("credentials.json"))
}

/// Reads and parses the credentials file.
///
/// Returns an error with a helpful message if the file is missing.
pub fn read_credentials_file() -> Result<Credentials> {
    let path = credentials_path()?;
    let data = std::fs::read_to_string(&path)
        .with_context(|| "Not logged in. Run `facto login` first.".to_string())?;
    let creds: Credentials = serde_json::from_str(&data)
        .with_context(|| format!("Failed to parse credentials at {}", path.display()))?;
    Ok(creds)
}

pub fn load_credentials() -> Result<Credentials> {
    let creds = read_credentials_file()?;
    if matches!(creds.auth_mode.as_deref(), Some("privy" | "turnkey"))
        || (creds.auth_mode.is_none() && !creds.token.starts_with("dev:"))
    {
        anyhow::bail!("This sign-in has been retired. Run `facto login` to authorize this terminal through the Facto Dashboard.");
    }
    if creds.auth_mode.as_deref() == Some("facto-cli")
        && creds.api_authority.as_deref() != Some(api_url().as_str())
    {
        anyhow::bail!("These credentials belong to a different API environment. Select their original environment or sign in again.");
    }
    Ok(creds)
}

/// Writes credentials to `~/.facto/credentials.json` as pretty-printed JSON.
pub fn save_credentials(creds: &Credentials) -> Result<()> {
    let path = credentials_path()?;
    let json = serde_json::to_string_pretty(creds).context("Failed to serialize credentials")?;
    use std::io::Write;
    let mut nonce = [0; 16];
    getrandom::getrandom(&mut nonce)
        .map_err(|_| anyhow::anyhow!("Credential storage unavailable"))?;
    let temporary = path.with_file_name(format!(".credentials-{}", hex::encode(nonce)));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let write = file
        .write_all(json.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = write.and_then(|()| std::fs::rename(&temporary, &path)) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error).context("Could not store CLI credentials");
    }
    Ok(())
}

/// Deletes the credentials file if it exists.
pub fn clear_credentials() -> Result<()> {
    let path = credentials_path()?;
    if path.exists() {
        std::fs::remove_file(&path)
            .with_context(|| format!("Failed to delete credentials at {}", path.display()))?;
    }
    Ok(())
}

// ── Environment config (~/.facto/config.json) ──────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// Active environment: "dev" | "prod"
    #[serde(default = "default_env")]
    pub env: String,
    /// Custom API URLs per environment (overrides built-in defaults)
    #[serde(default)]
    pub api_urls: std::collections::HashMap<String, String>,
    /// Cached default pipeline ID (synced from backend).
    #[serde(default)]
    pub default_pipeline_id: Option<String>,
    /// When the pipeline cache was last refreshed.
    #[serde(default)]
    pub default_pipeline_cached_at: Option<chrono::DateTime<chrono::Utc>>,
    /// When the CLI last checked for updates (throttle: every 4 hours).
    #[serde(default)]
    pub last_update_check: Option<chrono::DateTime<chrono::Utc>>,
    /// Cached frontend URL served by the backend for browser handoff.
    #[serde(default)]
    pub frontend_url: Option<String>,
    /// Environment that supplied the cached Dashboard URL.
    #[serde(default)]
    pub frontend_url_api_authority: Option<String>,
    /// When the frontend URL cache was last refreshed.
    #[serde(default)]
    pub frontend_url_cached_at: Option<chrono::DateTime<chrono::Utc>>,
}

fn default_env() -> String {
    "dev".to_string()
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            env: default_env(),
            api_urls: std::collections::HashMap::new(),
            default_pipeline_id: None,
            default_pipeline_cached_at: None,
            last_update_check: None,
            frontend_url: None,
            frontend_url_api_authority: None,
            frontend_url_cached_at: None,
        }
    }
}

/// Built-in API URLs per environment.
fn builtin_api_url(env: &str) -> &'static str {
    match env {
        "test" => "https://test-api.facto.to",
        "dev" => "https://dev-api.facto.to",
        "prod" => "https://api.facto.xyz",
        _ => "https://dev-api.facto.to",
    }
}

/// Returns the path to `~/.facto/config.json`.
pub fn config_path() -> Result<PathBuf> {
    Ok(facto_dir()?.join("config.json"))
}

/// Loads `~/.facto/config.json`, returns default if missing.
pub fn load_config() -> AppConfig {
    config_path()
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Saves config to `~/.facto/config.json`.
pub fn save_config(cfg: &AppConfig) -> Result<()> {
    let path = config_path()?;
    let json = serde_json::to_string_pretty(cfg).context("Failed to serialize config")?;
    std::fs::write(&path, json)
        .with_context(|| format!("Failed to write config to {}", path.display()))?;
    Ok(())
}

/// Returns the Facto API base URL.
///
/// Priority: `FACTO_API_URL` env var > custom api_urls in config > built-in default for env.
pub fn api_url() -> String {
    if let Ok(url) = std::env::var("FACTO_API_URL") {
        return url;
    }
    let cfg = load_config();
    if let Some(url) = cfg.api_urls.get(&cfg.env) {
        return url.clone();
    }
    builtin_api_url(&cfg.env).to_string()
}
