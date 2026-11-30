use crate::api::FactoApi;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    status: String,
    permit_id: Option<String>,
    tx_hash: Option<String>,
    amount_raw: String,
}

fn funding_request(route: &str, deficit: u64, payment_key: &str, exact: bool) -> serde_json::Value {
    let digest = Sha256::digest(format!("facto/prefund/v1/{payment_key}").as_bytes());
    serde_json::json!({"routeId":route,"minimumAmountRaw":deficit.to_string(),"idempotencyKey":hex::encode(digest),"exactAmount":exact})
}

/// Poll the same authorization after submission. Payment is allowed only after its receipt.
pub async fn confirm_funding(
    api: &FactoApi,
    token: &str,
    route: &str,
    deficit: u64,
    payment_key: &str,
    exact: bool,
) -> Result<u64> {
    let body = funding_request(route, deficit, payment_key, exact);
    let end = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let receipt: Receipt = api
            .post_authenticated("/api/pay/prefund", &body, token)
            .await
            .context("Could not confirm funding; use the same payment retry key")?;
        match receipt.status.as_str() {
            "confirmed" => {
                let valid_hash = receipt
                    .tx_hash
                    .as_deref()
                    .and_then(|h| h.strip_prefix("0x"))
                    .is_some_and(|h| h.len() == 64 && h.bytes().all(|c| c.is_ascii_hexdigit()));
                if !valid_hash || receipt.permit_id.as_deref().unwrap_or("").is_empty() {
                    bail!("Funding receipt is incomplete");
                }
                let received: u64 = receipt
                    .amount_raw
                    .parse()
                    .context("Invalid funding receipt amount")?;
                if received < deficit || (exact && received != deficit) {
                    bail!("Funding receipt amount did not match the authorized request");
                }
                return Ok(received);
            }
            "pending" | "submitted" if tokio::time::Instant::now() < end => {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await
            }
            "pending" | "submitted" => {
                bail!("Funding is pending. Retry with the same payment key.")
            }
            _ => bail!("Funding authorization was not confirmed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retries_keep_a_distinct_funding_key_and_exact_atomic_amount() {
        let request = funding_request("route", 1_000_001, "origin-payment-key", false);
        assert_eq!(request["minimumAmountRaw"], "1000001");
        assert_eq!(request["routeId"], "route");
        assert_eq!(
            request,
            funding_request("route", 1_000_001, "origin-payment-key", false)
        );
        assert_ne!(request["idempotencyKey"], "origin-payment-key");
        assert_ne!(
            request["idempotencyKey"],
            funding_request("route", 1_000_001, "other-payment-key", false)["idempotencyKey"]
        );
        assert!(request.get("recipient").is_none());
    }
}
