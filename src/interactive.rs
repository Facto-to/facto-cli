//! Interactive service selection and payment confirmation flows.
//!
//! Provides two public entry points:
//! - [`interactive_service_flow`] — full interactive flow for `facto services --interactive`
//! - [`confirm_before_pay`]       — pre-payment confirmation for `facto pay`

use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::io::Write as _;

use crate::api::FactoApi;
use crate::config;

// ── Public API ────────────────────────────────────────────────────────────────

/// Full interactive flow for `facto services "<query>" --interactive`.
///
/// Steps:
/// 1. Search services via the discovery API.
/// 2. Display a formatted table and prompt the user to select one.
/// 3. Check balance; prompt to fund if insufficient.
/// 4. Confirm and execute payment via `POST /api/x402/pay`.
/// 5. Print the response body to stdout.
pub async fn interactive_service_flow(query: Option<&str>, category: Option<&str>) -> Result<()> {
    // Step 1: search services.
    let items = search_services(query, category).await?;
    if items.is_empty() {
        bail!("No services found matching your query.");
    }

    // Step 2: display table and prompt selection.
    display_service_table(&items, query);
    let idx = prompt_selection(&items)?;
    let service = &items[idx];

    let url = service["resource"]
        .as_str()
        .or_else(|| service["url"].as_str())
        .or_else(|| service["endpoint"].as_str())
        .unwrap_or("")
        .to_string();

    let method = service["method"].as_str().unwrap_or("GET").to_string();
    let chain_id = parse_chain_id_from_service(service);

    // Extract price from accepts[0].maxAmountRequired (atomic USDC, 6 dec).
    let max_amount_atomic: u64 = service["accepts"]
        .get(0)
        .and_then(|a| a["maxAmountRequired"].as_str())
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| {
            service["accepts"]
                .get(0)
                .and_then(|a| a["maxAmountRequired"].as_u64())
        })
        .unwrap_or(0);

    let cap = (max_amount_atomic > 0).then(|| {
        format!(
            "{}.{:06}",
            max_amount_atomic / 1_000_000,
            max_amount_atomic % 1_000_000
        )
    });
    crate::cmd_pay(
        &method,
        &url,
        "auto",
        &[],
        None,
        cap.as_deref(),
        None,
        false,
        Some(chain_id),
        false,
        false,
    )
    .await
}

/// Pre-payment confirmation for `facto pay`.
///
/// Returns `true` if the caller should proceed with payment, `false` if cancelled.
pub(super) struct PaymentConfirmation<'a> {
    pub(super) api: &'a FactoApi,
    pub(super) token: &'a str,
    pub(super) url: &'a str,
    pub(super) max_amount: u64,
    pub(super) default_pipeline_id: Option<&'a str>,
    pub(super) terse: bool,
    pub(super) chain_id: u64,
    pub(super) protocol_label: &'a str,
    pub(super) payment_key: &'a str,
    pub(super) auto_fund_routes: &'a [crate::pay::AutoFundRoute],
    pub(super) auto_fund: bool,
    pub(super) prompt_payment: bool,
}

pub(super) async fn confirm_before_pay(context: PaymentConfirmation<'_>) -> Result<bool> {
    let PaymentConfirmation {
        api,
        token,
        url,
        max_amount,
        default_pipeline_id,
        terse,
        chain_id,
        protocol_label,
        payment_key,
        auto_fund_routes,
        auto_fund,
        prompt_payment,
    } = context;
    // Check balance on the target chain.
    let balance_path = payment_balance_path(protocol_label, chain_id);
    let balance_resp: Value = api
        .get(&balance_path, Some(token))
        .await
        .context("Failed to fetch balance")?;

    let balance_atomic = parse_balance_atomic(&balance_resp)?;

    if !terse {
        eprintln!();
        eprintln!("  Target  : {url}");
        eprintln!("  Protocol: {protocol_label}");
        eprintln!("  Max cost: {}", format_usdc_display(max_amount));
        if max_amount == 0 {
            eprintln!("  ⚠ Listed as free — actual charge may differ");
        }
        if let Some(pipeline_id) = default_pipeline_id {
            eprintln!("  Pipeline: {pipeline_id}");
        }
        eprintln!("  Balance : {}", format_usdc_display(balance_atomic));
        eprintln!();
    }

    if balance_atomic < max_amount {
        let deficit = max_amount.saturating_sub(balance_atomic);
        if !terse {
            eprintln!("  Deficit : {}", format_usdc_display(deficit));
            eprintln!();
        }
        let route = default_pipeline_id.context("No funding route selected")?;
        if !crate::pay::funding_covers(auto_fund_routes, route, chain_id, deficit) {
            bail!("Insufficient payment wallet balance. The selected pipeline has no funding permit covering the deficit on chain {chain_id}.");
        }
        if !auto_fund
            && !prompt_yn(&format!(
                "Use a signed {protocol_label} funding permit? Its full authorized amount will be transferred. [Y/n]"
            ))?
        {
            return Ok(false);
        }
        let route = default_pipeline_id.context("No funding route selected")?;
        let funded =
            crate::prefund::confirm_funding(api, token, route, deficit, payment_key, false).await?;
        if !terse {
            eprintln!("  Funded  : {}", format_usdc_display(funded));
        }
        let balance: Value = api.get(&balance_path, Some(token)).await?;
        if parse_balance_atomic(&balance)? < max_amount {
            bail!("Funding was confirmed but the payment balance has not reached the required amount. Retry with the same payment key.");
        }
    }

    if !prompt_payment {
        return Ok(true);
    }

    prompt_yn("Proceed with payment? [Y/n]")
}

/// Lightweight confirmation for payment methods that do not have a reliable
/// pre-payment balance/funding check in the CLI yet.
pub fn confirm_payment_only(
    url: &str,
    max_amount: u64,
    execution_pipeline_id: Option<&str>,
    protocol_label: &str,
) -> Result<bool> {
    eprintln!();
    eprintln!("  Target  : {url}");
    eprintln!("  Protocol: {protocol_label}");
    eprintln!("  Max cost: {}", format_usdc_display(max_amount));
    if let Some(pipeline_id) = execution_pipeline_id {
        eprintln!("  Pipeline: {pipeline_id}");
    }
    eprintln!();
    prompt_yn("Proceed with payment? [Y/n]")
}

// ── Private helpers ───────────────────────────────────────────────────────────

/// Calls the x402 discovery API and returns the items array.
async fn search_services(query: Option<&str>, category: Option<&str>) -> Result<Vec<Value>> {
    let base = config::api_url();
    let mut qs = "page_size=20&alive_only=true".to_string();
    if let Some(q) = query {
        qs.push_str(&format!("&q={}", urlencoding::encode(q)));
    }
    if let Some(c) = category {
        qs.push_str(&format!("&category={}", urlencoding::encode(c)));
    }
    let url = format!("{base}/api/x402/discovery?{qs}");

    let client = reqwest::Client::new();
    let resp = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("GET {url} failed"))?;

    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("Discovery API error ({}): {}", status, body);
    }

    let json: Value = serde_json::from_str(&body).context("Failed to parse discovery response")?;

    // Accept both `{ items: [...] }` and bare arrays.
    let items = if let Some(arr) = json.get("items").and_then(|v| v.as_array()) {
        arr.clone()
    } else if let Some(arr) = json.as_array() {
        arr.clone()
    } else {
        vec![]
    };

    Ok(items)
}

/// Prints a formatted table of services to stderr.
fn display_service_table(items: &[Value], query: Option<&str>) {
    if let Some(q) = query {
        eprintln!("\nServices matching \"{q}\":\n");
    } else {
        eprintln!("\nAvailable services:\n");
    }

    eprintln!(
        "  {:<4} {:<36} {:<10} {:<16} {:<8}",
        "#", "Service", "Price", "Network", "Method"
    );
    eprintln!("  {}", "-".repeat(76));

    for (i, item) in items.iter().enumerate() {
        let name = service_display_name(item);
        let name_trunc = truncate_str(&name, 34);

        let price_atomic: u64 = item["accepts"]
            .get(0)
            .and_then(|a| a["maxAmountRequired"].as_str())
            .and_then(|s| s.parse().ok())
            .or_else(|| {
                item["accepts"]
                    .get(0)
                    .and_then(|a| a["maxAmountRequired"].as_u64())
            })
            .unwrap_or(0);
        let price = format_usdc_display(price_atomic);

        let network = item["network"]
            .as_str()
            .or_else(|| item["chain"].as_str())
            .unwrap_or("Base");

        let method = item["method"].as_str().unwrap_or("GET");

        eprintln!(
            "  {:<4} {:<36} {:<10} {:<16} {:<8}",
            i + 1,
            name_trunc,
            price,
            network,
            method
        );
    }
    eprintln!();
}

/// Prompts the user to enter a number corresponding to a service.
fn prompt_selection(items: &[Value]) -> Result<usize> {
    loop {
        eprint!("Select service (1–{}): ", items.len());
        std::io::stderr().flush().ok();
        let mut line = String::new();
        let bytes = std::io::stdin()
            .read_line(&mut line)
            .context("Failed to read user input")?;
        if bytes == 0 {
            bail!("No selection (stdin closed).");
        }
        let trimmed = line.trim();
        if let Ok(n) = trimmed.parse::<usize>() {
            if n >= 1 && n <= items.len() {
                return Ok(n - 1);
            }
        }
        eprintln!("Please enter a number between 1 and {}.", items.len());
    }
}

/// Prompts a yes/no question; empty input defaults to yes.
fn prompt_yn(question: &str) -> Result<bool> {
    eprint!("{question} ");
    std::io::stderr().flush().ok();
    let mut line = String::new();
    let bytes = std::io::stdin()
        .read_line(&mut line)
        .context("Failed to read user input")?;
    if bytes == 0 {
        return Ok(false); // EOF → treat as "no"
    }
    let answer = line.trim().to_lowercase();
    Ok(answer.is_empty() || answer == "y" || answer == "yes")
}

/// Fetches the server wallet balance and returns a display string.
#[allow(dead_code)]
async fn check_balance(api: &FactoApi, token: &str, chain_id: u64) -> Result<String> {
    let resp: Value = api
        .get(&payment_balance_path("x402", chain_id), Some(token))
        .await
        .context("Failed to fetch balance")?;
    let atomic = parse_balance_atomic(&resp)?;
    Ok(format_usdc_display(atomic))
}

fn uses_mpp_funding(protocol_label: &str) -> bool {
    protocol_label.eq_ignore_ascii_case("mpp")
}

fn payment_balance_path(protocol_label: &str, chain_id: u64) -> String {
    if uses_mpp_funding(protocol_label) {
        format!("/api/mpp/balance?chain_id={chain_id}")
    } else {
        format!("/api/x402/balance?chain_id={chain_id}")
    }
}

/// Converts atomic USDC (6 decimals) to `"$X.XX"` display string.
pub fn format_usdc_display(atomic: u64) -> String {
    let whole = atomic / 1_000_000;
    let frac = atomic % 1_000_000;
    // Show 4 decimal places to capture sub-cent prices (e.g. $0.0020)
    let frac_4 = frac / 100; // 6 dec → 4 dec
    format!("${whole}.{frac_4:04}")
}

// ── Internal utilities ────────────────────────────────────────────────────────

/// Parses the numeric balance (atomic, 6-dec USDC) from a balance response.
fn parse_balance_atomic(resp: &Value) -> Result<u64> {
    // The balance API returns { "usdc_balance": "945000", ... }
    for key in &["usdc_balance", "balance", "usdc"] {
        if let Some(s) = resp[key].as_str() {
            if let Ok(n) = s.parse::<u64>() {
                return Ok(n);
            }
        }
        if let Some(n) = resp[key].as_u64() {
            return Ok(n);
        }
    }
    bail!("Payment wallet balance is missing or invalid")
}

/// Parse chain_id from a service's network field.
/// Handles: "eip155:8453", "base", "eip155:143", "monad", "base-sepolia", etc.
/// Defaults to 8453 (Base) if unrecognized.
fn parse_chain_id_from_service(service: &Value) -> u64 {
    let network = service["accepts"]
        .get(0)
        .and_then(|a| a["network"].as_str())
        .or_else(|| service["network"].as_str())
        .unwrap_or("base");

    match network {
        "base" | "eip155:8453" => 8453,
        "monad" | "eip155:143" => 143,
        "base-sepolia" | "eip155:84532" => 84532,
        other if other.starts_with("eip155:") => other
            .strip_prefix("eip155:")
            .and_then(|s| s.parse().ok())
            .unwrap_or(8453),
        _ => 8453,
    }
}

#[cfg(test)]
mod tests {
    use super::{payment_balance_path, uses_mpp_funding};

    #[test]
    fn unknown_balance_cannot_be_treated_as_zero_for_funding() {
        assert!(super::parse_balance_atomic(&serde_json::json!({})).is_err());
        assert!(super::parse_balance_atomic(&serde_json::json!({"usdc_balance":"bad"})).is_err());
        assert_eq!(
            super::parse_balance_atomic(&serde_json::json!({"usdc_balance":"0"})).unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn http_funding_confirms_before_payment_and_pending_never_pays() {
        use crate::{api::FactoApi, pay::AutoFundRoute};
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for success in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let recorded = seen.clone();
            let server = tokio::spawn(async move {
                let mut reads = 0;
                let mut funding_reads = 0;
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let mut raw = Vec::new();
                    loop {
                        let mut bytes = [0; 4096];
                        let n = socket.read(&mut bytes).await.unwrap();
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&bytes[..n]);
                        if let Some(end) = raw.windows(4).position(|s| s == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&raw[..end]);
                            let content_len = head
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .and_then(|v| v.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0);
                            if raw.len() >= end + 4 + content_len {
                                break;
                            }
                        }
                    }
                    let request = String::from_utf8_lossy(&raw);
                    let path = request
                        .lines()
                        .next()
                        .unwrap()
                        .split_whitespace()
                        .nth(1)
                        .unwrap()
                        .to_owned();
                    recorded.lock().unwrap().push(path.clone());
                    let body = if path.starts_with("/api/x402/balance") {
                        reads += 1;
                        serde_json::json!({"usdc_balance":if reads==1 {"1"} else {"2000000"}})
                    } else if path == "/api/pay/prefund" {
                        funding_reads += 1;
                        if !success && funding_reads > 1 {
                            break;
                        }
                        let data: serde_json::Value =
                            serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1)
                                .unwrap();
                        assert_eq!(data["routeId"], "owned-route");
                        assert_eq!(data["minimumAmountRaw"], "999999");
                        assert_eq!(data["exactAmount"], false);
                        if success {
                            serde_json::json!({"status":"confirmed","permitId":"permit","txHash":format!("0x{}","ab".repeat(32)),"amountRaw":"1500000"})
                        } else {
                            serde_json::json!({"status":"pending","permitId":"permit","txHash":null,"amountRaw":"1500000"})
                        }
                    } else {
                        serde_json::json!({"status":"paid"})
                    };
                    let body = body.to_string();
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).as_bytes()).await.unwrap();
                }
            });
            let api = FactoApi::for_local_test(format!("http://{address}"));
            let permits = [AutoFundRoute {
                route_id: "owned-route".into(),
                chain_id: 8453,
                max_amount_raw: "1500000".into(),
            }];
            let result = super::confirm_before_pay(super::PaymentConfirmation {
                api: &api,
                token: "fixture",
                url: "https://merchant.invalid",
                max_amount: 1_000_000,
                default_pipeline_id: Some("owned-route"),
                terse: true,
                chain_id: 8453,
                protocol_label: "x402",
                payment_key: "stable-payment-key",
                auto_fund_routes: &permits,
                auto_fund: true,
                prompt_payment: false,
            })
            .await;
            if result.is_ok_and(|v| v) {
                let _: serde_json::Value = api
                    .post_authenticated("/api/x402/pay", &serde_json::json!({}), "fixture")
                    .await
                    .unwrap();
            }
            let paths = seen.lock().unwrap().clone();
            if success {
                assert_eq!(
                    paths,
                    [
                        "/api/x402/balance?chain_id=8453",
                        "/api/pay/prefund",
                        "/api/x402/balance?chain_id=8453",
                        "/api/x402/pay"
                    ]
                );
            } else {
                assert_eq!(
                    paths,
                    [
                        "/api/x402/balance?chain_id=8453",
                        "/api/pay/prefund",
                        "/api/pay/prefund"
                    ]
                );
            }
            server.abort();
        }
    }

    #[test]
    fn mpp_uses_separate_balance_namespace() {
        assert!(uses_mpp_funding("mpp"));
        assert_eq!(
            payment_balance_path("mpp", 143),
            "/api/mpp/balance?chain_id=143"
        );
        assert_eq!(
            payment_balance_path("x402", 8453),
            "/api/x402/balance?chain_id=8453"
        );
    }
}

/// Converts atomic USDC (6 dec) to a human-readable f64.
fn service_display_name(item: &Value) -> String {
    item["name"]
        .as_str()
        .or_else(|| item["title"].as_str())
        .or_else(|| item["url"].as_str())
        .or_else(|| item["endpoint"].as_str())
        .unwrap_or("(unknown)")
        .to_string()
}

/// Truncates a string to at most `max_chars` characters.
fn truncate_str(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        s.to_string()
    } else {
        let truncated: String = chars[..max_chars.saturating_sub(1)].iter().collect();
        format!("{truncated}…")
    }
}
