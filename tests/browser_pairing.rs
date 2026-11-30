use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

const ID: &str = "11111111-1111-4111-8111-111111111111";
const TOKEN: &str = "facto_cli_v1_local_fixture";

struct Server {
    address: String,
    requests: Arc<Mutex<Vec<String>>>,
    thread: Option<thread::JoinHandle<()>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Server {
    fn start(supported: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = thread::spawn(move || {
            let mut digest = String::new();
            while !stopping.load(std::sync::atomic::Ordering::Relaxed) {
                let (mut conn, _) = match listener.accept() {
                    Ok(value) => value,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("{error}"),
                };
                conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut request = Vec::new();
                let mut buf = [0; 4096];
                loop {
                    let n = match conn.read(&mut buf) {
                        Ok(n) => n,
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::WouldBlock
                                    | std::io::ErrorKind::TimedOut
                                    | std::io::ErrorKind::ConnectionReset
                            ) =>
                        {
                            break
                        }
                        Err(error) => panic!("{error}"),
                    };
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header = String::from_utf8_lossy(&request[..end]);
                        let len = header
                            .lines()
                            .find_map(|l| {
                                let (key, value) = l.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                let end = request.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
                let header = String::from_utf8_lossy(&request[..end]);
                let first = header.lines().next().unwrap().to_string();
                seen.lock().unwrap().push(first.clone());
                let body = &request[end + 4..];
                let (status, response) = if first == "POST /api/cli/pairings HTTP/1.1" && !supported
                {
                    ("404 Not Found", "{}".to_string())
                } else if first == "POST /api/cli/pairings HTTP/1.1" {
                    let value: serde_json::Value = serde_json::from_slice(body).unwrap();
                    digest = value["exchange_digest"].as_str().unwrap().to_owned();
                    ("200 OK", serde_json::json!({
                        "session_id": ID, "auth_url": format!("https://test.facto.to/cli-auth?session={ID}"),
                        "user_code": "ABCD-1234"
                    }).to_string())
                } else if first == format!("POST /api/cli/pairings/{ID}/exchange HTTP/1.1") {
                    let value: serde_json::Value = serde_json::from_slice(body).unwrap();
                    let secret = hex::decode(value["exchange_secret"].as_str().unwrap()).unwrap();
                    assert_eq!(hex::encode(Sha256::digest(secret)), digest);
                    (
                        "200 OK",
                        serde_json::json!({
                            "status": "authenticated", "token": TOKEN, "user_id": "local-user",
                            "email": null, "expires_at": "2099-01-01T00:00:00Z"
                        })
                        .to_string(),
                    )
                } else if first == "GET /api/cli/meta HTTP/1.1" {
                    (
                        "200 OK",
                        serde_json::json!({
                            "frontend_url": "https://test.facto.to",
                            "pipeline_create_url": "https://test.facto.to/pipelines/create"
                        })
                        .to_string(),
                    )
                } else if first == "GET /api/routes/me HTTP/1.1" {
                    assert!(header
                        .to_ascii_lowercase()
                        .contains(&format!("authorization: bearer {}", TOKEN.to_lowercase())));
                    ("200 OK", "[]".to_string())
                } else if first == "GET /api/cli/account HTTP/1.1" {
                    (
                        "200 OK",
                        serde_json::json!({"user_id": "local-user", "email": null}).to_string(),
                    )
                } else if first == "POST /api/cli/token/revoke HTTP/1.1" {
                    assert!(header
                        .to_ascii_lowercase()
                        .contains(&format!("authorization: bearer {}", TOKEN.to_lowercase())));
                    ("200 OK", "{}".to_string())
                } else {
                    ("404 Not Found", "{}".to_string())
                };
                write!(conn, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
            }
        });
        Self {
            address,
            requests,
            thread: Some(thread),
            stop,
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).unwrap();
        let path = std::env::temp_dir().join(format!("facto-cli-pairing-{}", hex::encode(random)));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn run(&self, address: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_facto"))
            .args(args)
            .env("FACTO_CLI_DIR", &self.0)
            .env("FACTO_API_URL", address)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn unavailable_pairing_fails_without_legacy_fallback() {
    let server = Server::start(false);
    let fixture = Fixture::new();
    let result = fixture.run(&server.address, &["login", "--no-browser"]);
    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("First-party CLI login is unavailable")
    );
    assert_eq!(
        *server.requests.lock().unwrap(),
        ["POST /api/cli/pairings HTTP/1.1"]
    );
    assert!(!fixture.0.join("credentials.json").exists());
}

#[test]
fn exchange_binds_credentials_to_environment_and_logout_revokes() {
    let server = Server::start(true);
    let fixture = Fixture::new();
    let login = fixture.run(&server.address, &["login", "--no-browser"]);
    assert!(
        login.status.success(),
        "{}",
        String::from_utf8_lossy(&login.stderr)
    );
    let credentials: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.0.join("credentials.json")).unwrap()).unwrap();
    assert_eq!(credentials["user_id"], "local-user");
    assert_eq!(credentials["api_authority"], server.address);
    assert_eq!(credentials["token"], TOKEN);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(fixture.0.join("credentials.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    assert!(!fs::read_dir(&fixture.0).unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with("pending-consumer-login-")));
    let other = Server::start(true);
    let mismatch = fixture.run(&other.address, &["whoami"]);
    assert!(!mismatch.status.success());
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("different API environment"));
    assert!(
        other.requests.lock().unwrap().is_empty(),
        "credential was sent to another environment"
    );
    let logout = fixture.run(&server.address, &["logout"]);
    assert!(
        logout.status.success(),
        "{}",
        String::from_utf8_lossy(&logout.stderr)
    );
    assert!(!fixture.0.join("credentials.json").exists());
    assert!(server
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|r| r == "POST /api/cli/token/revoke HTTP/1.1"));
}

#[test]
fn retired_credential_requires_fresh_login_without_network_access() {
    let server = Server::start(true);
    let fixture = Fixture::new();
    for mode in [Some("privy"), Some("turnkey"), None] {
        let credential = serde_json::json!({
            "token": "retired-token", "user_id": "old-user", "email": null,
            "expires_at": "2099-01-01T00:00:00Z", "auth_mode": mode,
            "api_authority": server.address
        });
        fs::write(fixture.0.join("credentials.json"), credential.to_string()).unwrap();
        let result = fixture.run(&server.address, &["whoami"]);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("This sign-in has been retired"));
        assert!(
            server.requests.lock().unwrap().is_empty(),
            "retired credential reached the API"
        );
    }
}
