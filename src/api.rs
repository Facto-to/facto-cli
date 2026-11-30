use anyhow::{bail, Context, Result};
use hmac::{Hmac, Mac};
use serde::de::DeserializeOwned;
use sha2::Sha256;

use crate::config::{self, Credentials};

/// Thin HTTP client wrapper around the Facto backend API.
pub struct FactoApi {
    client: reqwest::Client,
    base_url: String,
}

impl FactoApi {
    #[cfg(test)]
    pub(crate) fn for_local_test(base_url: String) -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url,
        }
    }

    pub fn allows_pairing_host(&self, browser_host: Option<&str>) -> bool {
        let Ok(url) = reqwest::Url::parse(&self.base_url) else {
            return false;
        };
        match url.host_str() {
            Some("test-api.facto.to" | "test.facto.to") => browser_host == Some("test.facto.to"),
            Some("dev-api.facto.to" | "dev.facto.to") => browser_host == Some("dev.facto.to"),
            Some("127.0.0.1" | "localhost" | "[::1]") => {
                matches!(browser_host, Some("test.facto.to" | "dev.facto.to"))
            }
            _ => match config::load_config().env.as_str() {
                "test" => browser_host == Some("test.facto.to"),
                "dev" => browser_host == Some("dev.facto.to"),
                _ => false,
            },
        }
    }

    /// Creates a new unauthenticated API client using the configured base URL.
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url: config::api_url(),
        }
    }

    pub fn for_pairing() -> Result<Self> {
        let base_url = config::api_url();
        let url = reqwest::Url::parse(&base_url)?;
        let loopback = url
            .host_str()
            .is_some_and(|h| matches!(h, "localhost" | "127.0.0.1" | "[::1]"));
        if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            bail!("Invalid pairing API URL");
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(15))
            .build()?;
        Ok(Self { base_url, client })
    }

    pub async fn start_pairing<T: DeserializeOwned>(
        &self,
        body: &impl serde::Serialize,
    ) -> Result<T> {
        let response = self
            .client
            .post(format!("{}/api/cli/pairings", self.base_url))
            .json(body)
            .send()
            .await
            .context("Could not contact the Facto login service")?;
        if matches!(response.status().as_u16(), 404 | 405 | 410 | 501) {
            bail!("First-party CLI login is unavailable on the selected Facto environment. No authorization page was opened.");
        }
        self.parse_response(response).await
    }

    /// Loads stored credentials and returns both the API client and the credentials.
    pub fn authenticated() -> Result<(Self, Credentials)> {
        let creds = config::load_credentials().context("Failed to load credentials")?;
        Ok((Self::new(), creds))
    }

    /// Sends a POST request with a JSON body and deserializes the response.
    ///
    /// No `Authorization` header is attached.
    pub async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &impl serde::Serialize,
    ) -> Result<T> {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .client
            .post(&url)
            .json(body)
            .send()
            .await
            .with_context(|| format!("POST {url} failed"))?;

        self.parse_response(resp).await
    }

    /// Sends a GET request with an optional Bearer token and deserializes the response.
    pub async fn get<T: DeserializeOwned>(&self, path: &str, token: Option<&str>) -> Result<T> {
        let url = format!("{}{}", self.base_url, path);
        let mut req = self.client.get(&url);
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("GET {url} failed"))?;

        self.parse_response(resp).await
    }

    /// Sends an authenticated POST request (Bearer token) with a JSON body.
    pub async fn post_authenticated<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &impl serde::Serialize,
        token: &str,
    ) -> Result<T> {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .client
            .post(&url)
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .with_context(|| format!("POST {url} failed"))?;

        self.parse_response(resp).await
    }

    /// Sends an authenticated PUT request (Bearer token) with a JSON body.
    pub async fn put_authenticated<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &impl serde::Serialize,
        token: &str,
    ) -> Result<T> {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .client
            .put(&url)
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .with_context(|| format!("PUT {url} failed"))?;

        self.parse_response(resp).await
    }

    /// Sends an authenticated POST request using HMAC headers with a JSON body.
    #[allow(dead_code)]
    pub async fn post_hmac<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &impl serde::Serialize,
        api_key: &str,
        signing_key: &str,
    ) -> Result<T> {
        let url = format!("{}{}", self.base_url, path);
        let timestamp = chrono::Utc::now().timestamp().to_string();
        let signature = hmac_sign(signing_key, &timestamp, "POST", path);
        let resp = self
            .client
            .post(&url)
            .header("X-Api-Key", api_key)
            .header("X-Timestamp", &timestamp)
            .header("X-Signature", &signature)
            .json(body)
            .send()
            .await
            .with_context(|| format!("POST {url} failed"))?;

        self.parse_response(resp).await
    }

    /// Checks the HTTP status and deserializes a successful response.
    async fn parse_response<T: DeserializeOwned>(&self, resp: reqwest::Response) -> Result<T> {
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("API error ({}): {}", status, text);
        }
        resp.json::<T>()
            .await
            .context("Failed to deserialize API response")
    }
}

/// Computes an HMAC-SHA256 signature for reserved HMAC authentication flows.
///
/// The signing string is `"{timestamp}.{METHOD}.{path}"`.
fn hmac_sign(signing_key: &str, timestamp: &str, method: &str, path: &str) -> String {
    let signing_string = format!("{timestamp}.{method}.{path}");
    let mut mac =
        Hmac::<Sha256>::new_from_slice(signing_key.as_bytes()).expect("HMAC accepts any key size");
    mac.update(signing_string.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}
