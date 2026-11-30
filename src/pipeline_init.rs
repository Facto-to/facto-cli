//! Resolves browser handoff URLs and pipeline selection helpers for Facto CLI.
//!

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::api::FactoApi;
use crate::config;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CliMeta {
    pub frontend_url: String,
    pub pipeline_create_url: String,
}

// ── Cache TTL ─────────────────────────────────────────────────────────────

const FRONTEND_CACHE_TTL_SECS: i64 = 3600; // 1 hour

fn frontend_cache_is_fresh(cached_at: &chrono::DateTime<chrono::Utc>) -> bool {
    let age = chrono::Utc::now().signed_duration_since(*cached_at);
    age.num_seconds() < FRONTEND_CACHE_TTL_SECS
}

// ── Frontend URL helper ───────────────────────────────────────────────────

const LEGACY_FRONTEND_URL: &str = "https://facto-pay-agentic.vercel.app";

fn legacy_frontend_url() -> &'static str {
    LEGACY_FRONTEND_URL
}

fn normalize_frontend_url(frontend_url: &str) -> String {
    frontend_url.trim_end_matches('/').to_string()
}

pub fn pipeline_create_url_from_frontend(frontend_url: &str) -> String {
    pipeline_create_url_from_frontend_and_surface(frontend_url, None)
}

pub fn pipeline_create_url_from_frontend_and_surface(
    frontend_url: &str,
    surface_hint: Option<&str>,
) -> String {
    let base = format!(
        "{}/pipelines/create?source=cli",
        normalize_frontend_url(frontend_url)
    );

    match surface_hint
        .map(str::trim)
        .filter(|surface| !surface.is_empty())
    {
        Some(surface) => format!("{base}&surface={surface}"),
        None => base,
    }
}

pub fn pipeline_create_url_from_frontend_and_chain(
    frontend_url: &str,
    chain_hint: Option<&str>,
) -> String {
    let base = pipeline_create_url_from_frontend_and_surface(frontend_url, None);

    match chain_hint.map(str::trim).filter(|chain| !chain.is_empty()) {
        Some(chain) => format!("{base}&chain={chain}"),
        None => base,
    }
}

pub fn pipeline_create_url_for_pay_with_surface(
    frontend_url: &str,
    target_url: &str,
    surface_hint: Option<&str>,
) -> String {
    let base = pipeline_create_url_from_frontend_and_surface(frontend_url, surface_hint);
    format!("{base}&forPay={}", urlencoding::encode(target_url))
}

pub fn pipeline_create_url_for_pay(
    frontend_url: &str,
    target_url: &str,
    chain_hint: Option<&str>,
) -> String {
    let base = pipeline_create_url_from_frontend_and_chain(frontend_url, chain_hint);
    format!("{base}&forPay={}", urlencoding::encode(target_url))
}

fn legacy_cli_meta() -> CliMeta {
    let frontend_url = legacy_frontend_url().to_string();
    CliMeta {
        pipeline_create_url: pipeline_create_url_from_frontend(&frontend_url),
        frontend_url,
    }
}

fn cached_cli_meta(cfg: &config::AppConfig, authority: &str) -> Option<CliMeta> {
    if cfg.frontend_url_api_authority.as_deref() != Some(authority) {
        return None;
    }
    let frontend_url = cfg.frontend_url.as_ref()?;
    let cached_at = cfg.frontend_url_cached_at.as_ref()?;
    if !frontend_cache_is_fresh(cached_at) {
        return None;
    }
    let normalized = normalize_frontend_url(frontend_url);
    Some(CliMeta {
        pipeline_create_url: pipeline_create_url_from_frontend(&normalized),
        frontend_url: normalized,
    })
}

fn fallback_cli_meta(authority: &str) -> CliMeta {
    let frontend = match authority.trim_end_matches('/') {
        "https://test-api.facto.to" => "https://test.facto.to",
        "https://dev-api.facto.to" => "https://dev.facto.to",
        _ => return legacy_cli_meta(),
    };
    CliMeta {
        frontend_url: frontend.to_string(),
        pipeline_create_url: pipeline_create_url_from_frontend(frontend),
    }
}

pub fn cached_or_legacy_cli_meta() -> CliMeta {
    let authority = config::api_url();
    cached_cli_meta(&config::load_config(), &authority)
        .unwrap_or_else(|| fallback_cli_meta(&authority))
}

pub fn cache_cli_meta(meta: &CliMeta) -> Result<()> {
    let authority = config::api_url();
    let mut cfg = config::load_config();
    cfg.frontend_url = Some(normalize_frontend_url(&meta.frontend_url));
    cfg.frontend_url_cached_at = Some(chrono::Utc::now());
    cfg.frontend_url_api_authority = Some(authority);
    config::save_config(&cfg).context("Failed to save frontend URL cache to config")
}

async fn fetch_cli_meta(api: &FactoApi) -> Result<CliMeta> {
    let meta: CliMeta = api
        .get("/api/cli/meta", None)
        .await
        .context("Failed to fetch CLI browser surfaces")?;
    let frontend_url = normalize_frontend_url(&meta.frontend_url);
    Ok(CliMeta {
        pipeline_create_url: if meta.pipeline_create_url.trim().is_empty() {
            pipeline_create_url_from_frontend(&frontend_url)
        } else {
            meta.pipeline_create_url
        },
        frontend_url,
    })
}

pub async fn resolve_cli_meta(api: Option<&FactoApi>) -> CliMeta {
    let authority = config::api_url();
    if let Some(meta) = cached_cli_meta(&config::load_config(), &authority) {
        return meta;
    }
    if let Some(api) = api {
        if let Ok(meta) = fetch_cli_meta(api).await {
            let _ = cache_cli_meta(&meta);
            return meta;
        }
    }
    fallback_cli_meta(&authority)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontend_cache_is_scoped_to_api_authority() {
        let cfg = config::AppConfig {
            frontend_url: Some("https://test.facto.to".into()),
            frontend_url_cached_at: Some(chrono::Utc::now()),
            frontend_url_api_authority: Some("https://test-api.facto.to".into()),
            ..Default::default()
        };
        assert_eq!(
            cached_cli_meta(&cfg, "https://test-api.facto.to")
                .unwrap()
                .frontend_url,
            "https://test.facto.to"
        );
        assert!(cached_cli_meta(&cfg, "https://dev-api.facto.to").is_none());
        let without_authority = config::AppConfig {
            frontend_url_api_authority: None,
            ..cfg
        };
        assert!(cached_cli_meta(&without_authority, "https://test-api.facto.to").is_none());
        assert_eq!(
            fallback_cli_meta("https://dev-api.facto.to").frontend_url,
            "https://dev.facto.to"
        );
    }

    #[test]
    fn legacy_cli_meta_points_to_agentic_frontend() {
        let meta = legacy_cli_meta();
        assert_eq!(meta.frontend_url, LEGACY_FRONTEND_URL);
        assert_eq!(
            meta.pipeline_create_url,
            "https://facto-pay-agentic.vercel.app/pipelines/create?source=cli"
        );
    }

    #[test]
    fn pipeline_create_url_includes_target_chain() {
        let url = pipeline_create_url_from_frontend_and_chain("https://app.facto", Some("monad"));

        assert_eq!(
            url,
            "https://app.facto/pipelines/create?source=cli&chain=monad"
        );
    }

    #[test]
    fn pipeline_create_url_defaults_to_generic_flow_when_chain_missing() {
        let url = pipeline_create_url_from_frontend_and_chain("https://app.facto", None);

        assert_eq!(url, "https://app.facto/pipelines/create?source=cli");
    }

    #[test]
    fn pipeline_create_url_includes_surface_hint() {
        let url =
            pipeline_create_url_from_frontend_and_surface("https://app.facto", Some("monad-x402"));

        assert_eq!(
            url,
            "https://app.facto/pipelines/create?source=cli&surface=monad-x402"
        );
    }

    #[test]
    fn pipeline_create_url_for_pay_encodes_target_url() {
        let url = pipeline_create_url_for_pay(
            "https://app.facto",
            "https://api.example/pay",
            Some("monad"),
        );

        assert_eq!(
            url,
            "https://app.facto/pipelines/create?source=cli&chain=monad&forPay=https%3A%2F%2Fapi.example%2Fpay"
        );
    }

    #[test]
    fn pipeline_create_url_for_pay_with_surface_encodes_target_url() {
        let url = pipeline_create_url_for_pay_with_surface(
            "https://app.facto",
            "https://api.example/pay",
            Some("monad-x402"),
        );

        assert_eq!(
            url,
            "https://app.facto/pipelines/create?source=cli&surface=monad-x402&forPay=https%3A%2F%2Fapi.example%2Fpay"
        );
    }
}
