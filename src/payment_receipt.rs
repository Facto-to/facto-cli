use crate::api::FactoApi;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::time::Duration;

pub fn validate_key(key: &str) -> Result<()> {
    if !(16..=200).contains(&key.len())
        || !key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        bail!("Use 16–200 letters, digits, underscores or hyphens for the payment key");
    }
    Ok(())
}

fn validate(receipt: &Value) -> Result<()> {
    if receipt["operationId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .is_none()
    {
        bail!("Payment operation ID is missing");
    }
    match receipt["status"].as_str() {
        Some("paid")
            if receipt["txHash"]
                .as_str()
                .and_then(|h| h.strip_prefix("0x"))
                .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())) =>
        {
            Ok(())
        }
        Some("reserved" | "signed" | "submitted" | "expired" | "failed") => Ok(()),
        _ => bail!("Invalid payment settlement receipt"),
    }
}

pub async fn lookup(api: &FactoApi, token: &str, key: &str) -> Result<Value> {
    validate_key(key)?;
    let receipt = api
        .get(&format!("/api/pay/operations/{key}"), Some(token))
        .await?;
    validate(&receipt)?;
    Ok(receipt)
}

/// Status reads never broadcast a second payment.
pub async fn wait(api: &FactoApi, token: &str, key: &str) -> Result<Value> {
    let end = tokio::time::Instant::now() + Duration::from_secs(45);
    loop {
        let receipt = tokio::time::timeout_at(end, lookup(api, token, key))
            .await
            .with_context(|| format!("Payment is pending. Check facto pay-status {key}"))??;
        match receipt["status"].as_str() {
            Some("paid" | "expired" | "failed") => return Ok(receipt),
            _ if tokio::time::Instant::now() + Duration::from_secs(2) < end => {
                tokio::time::sleep(Duration::from_secs(2)).await
            }
            _ => bail!("Payment is pending. Check facto pay-status {key}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn paid_requires_hash_and_pending_is_not_settled() {
        let mut receipt = json!({"status":"paid","operationId":"one"});
        assert!(validate(&receipt).is_err());
        receipt["txHash"] = format!("0x{}", "ac".repeat(32)).into();
        validate(&receipt).unwrap();
        receipt["status"] = "submitted".into();
        validate(&receipt).unwrap();
        assert!(validate_key("unsafe-path-key/lookup").is_err());
    }
}
