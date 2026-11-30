//! Actual CLI process against a loopback Engine-shaped fixture.
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::TcpListener,
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

fn run_case(case: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let dir =
        std::env::temp_dir().join(format!("facto-cli-process-{}-{}", std::process::id(), case));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("credentials.json"),json!({"token":format!("facto_cli_v1_{}","a".repeat(64)),
        "user_id":"test-owner","email":null,"expires_at":"2099-01-01T00:00:00Z","auth_mode":"facto-cli","api_authority":origin}).to_string()).unwrap();
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let requests = seen.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let scenario = case.to_owned();
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut balances = 0;
        let mut funding = 0;
        while !stopped.load(Ordering::SeqCst) && Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut data = Vec::new();
            loop {
                let mut buf = [0; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
                if let Some(end) = data.windows(4).position(|v| v == b"\r\n\r\n") {
                    let header = String::from_utf8_lossy(&data[..end]);
                    let len = header
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|n| n.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if data.len() >= end + 4 + len {
                        break;
                    }
                }
            }
            let raw = String::from_utf8_lossy(&data);
            let path = raw
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .to_string();
            assert!(raw
                .to_ascii_lowercase()
                .contains("authorization: bearer facto_cli_v1_"));
            requests.lock().unwrap().push(path.clone());
            let body=match path.as_str() {
                "/api/cli/preferences"=>json!({"default_pipeline_id":"selected-route"}),
                "/api/pay/resolve"=>json!({"requiresPayment":true,"protocol":"x402","chainId":8453,"quotedAmount":"1000000",
                    "compatiblePipelineIds":["selected-route"],"recommendedExecutionPipelineId":"selected-route",
                    "autoFundRoutes":[{"routeId":if scenario=="wrong-route"{"other-route"}else{"selected-route"},"chainId":8453,"maxAmountRaw":if scenario=="insufficient"{"500000"}else{"1500000"}}]}),
                "/api/x402/balance?chain_id=8453"=>{balances+=1;json!({"wallet_address":"0x1111111111111111111111111111111111111111","usdc_balance":if balances==1{"1"}else{"2000000"}})},
                "/api/pay/prefund"=>{
                    funding+=1;
                    if scenario=="pending" && funding>1 { break }
                    let body:Value=serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
                    assert_eq!(body["routeId"],"selected-route");assert_eq!(body["minimumAmountRaw"],"999999");
                    json!({"status":if scenario=="pending"{"pending"}else{"confirmed"},"permitId":"permit",
                        "amountRaw":"1500000","txHash":if scenario=="pending"{Value::Null}else{json!(format!("0x{}","a".repeat(64)))}})
                },
                "/api/x402/pay"=>{
                    let body:Value=serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
                    assert_eq!(body["executionPipelineId"],"selected-route");assert_eq!(body["idempotencyKey"],"process-test-key-123");
                    json!({"status":"paid","response":{"status_code":200,"body":"ok"},"payment":{"charge_id":"fixture"}})
                },
                "/api/cli/history"=>json!([{"charge_id":"fixture","underlying_amount":"1000000","status":"completed"}]),
                _=>panic!("unexpected endpoint {path}"),
            }.to_string();
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
        }
    });
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_facto"))
            .args(args)
            .env("FACTO_CLI_DIR", &dir)
            .env("FACTO_API_URL", &origin)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .output()
            .unwrap()
    };
    let output = run(&[
        "-t",
        "pay",
        "GET",
        "https://merchant.invalid",
        "--protocol",
        "x402",
        "--yes",
        "--idempotency-key",
        "process-test-key-123",
    ]);
    if case == "success" {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap()["status"],
            "paid"
        );
        let history = run(&["-t", "history"]);
        assert!(history.status.success());
        assert_eq!(
            serde_json::from_slice::<Value>(&history.stdout).unwrap()[0]["charge_id"],
            "fixture"
        );
    } else {
        assert!(!output.status.success(), "unexpected success in {case}")
    }
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();
    let paths = seen.lock().unwrap();
    if case == "success" {
        let funded = paths.iter().position(|p| p == "/api/pay/prefund").unwrap();
        let paid = paths.iter().position(|p| p == "/api/x402/pay").unwrap();
        assert!(funded < paid);
        assert_eq!(paths.last().unwrap(), "/api/cli/history");
    } else {
        assert!(!paths.iter().any(|p| p == "/api/x402/pay"));
        if case != "pending" {
            assert!(!paths.iter().any(|p| p == "/api/pay/prefund"));
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}
#[test]
fn actual_cli_confirms_funding_before_payment_and_blocks_unmatched_or_unresolved_permits() {
    for case in ["success", "wrong-route", "insufficient", "pending"] {
        run_case(case)
    }
}
