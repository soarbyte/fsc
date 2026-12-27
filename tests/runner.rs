#![cfg(unix)]
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{process::Stdio, time::Duration};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    time::timeout,
};
use url::Url;

struct Runner {
    child: Child,
    root: TempDir,
    link: String,
    origin: String,
    token: String,
}

impl Runner {
    async fn start(ttl: u64, extra: &[&str]) -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_fsc"));
        command.env("FSC_STATE_DIR", root.path().join(".state"));
        if !extra.contains(&"--transport") {
            command.arg("runner").arg("create").arg("--local-plaintext");
        } else {
            command
                .arg("runner")
                .arg("create")
                .args(["--bind", "127.0.0.1"]);
        }
        let mut child = command
            .args([
                "--name",
                "test_runner",
                "--port",
                "0",
                "--ttl",
                &ttl.to_string(),
            ])
            .arg("--root")
            .arg(root.path())
            .args(extra)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut line = String::new();
        timeout(
            Duration::from_secs(5),
            BufReader::new(child.stdout.take().unwrap()).read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(line.starts_with("fsc://"), "runner did not become ready");
        let link = line.trim().to_owned();
        let url = Url::parse(&link).unwrap();
        let token = url.path_segments().unwrap().nth(1).unwrap().to_owned();
        let scheme = if extra.contains(&"--tls-cert") {
            "https"
        } else {
            "http"
        };
        let origin = format!("{scheme}://127.0.0.1:{}", url.port().unwrap());
        Self {
            child,
            root,
            link,
            origin,
            token,
        }
    }
    fn client(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fsc"));
        command
            .arg("connect")
            .env("FSC_LINK", &self.link)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        command
    }
    async fn create(&self, path: &str, data: &[u8]) -> String {
        let digest = hex::encode(Sha256::digest(data));
        let response = reqwest::Client::new()
            .post(format!("{}/tus/test_runner", self.origin))
            .bearer_auth(&self.token)
            .header("Tus-Resumable", "1.0.0")
            .header("Upload-Length", data.len())
            .header(
                "Upload-Metadata",
                format!(
                    "path {},sha256 {}",
                    STANDARD.encode(path),
                    STANDARD.encode(digest)
                ),
            )
            .body(Vec::new())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201);
        format!(
            "{}{}",
            self.origin,
            response.headers()["location"].to_str().unwrap()
        )
    }
    async fn head(&self, url: &str) -> reqwest::Response {
        timeout(Duration::from_secs(5), async {
            loop {
                let response = reqwest::Client::new()
                    .head(url)
                    .bearer_auth(&self.token)
                    .header("Tus-Resumable", "1.0.0")
                    .send()
                    .await
                    .unwrap();
                if response.status() != 409 {
                    return response;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }
    async fn patch(&self, url: &str, offset: u64, data: &[u8]) -> reqwest::Response {
        reqwest::Client::new()
            .patch(url)
            .bearer_auth(&self.token)
            .header("Tus-Resumable", "1.0.0")
            .header("Upload-Offset", offset)
            .header("Content-Type", "application/offset+octet-stream")
            .body(data.to_vec())
            .send()
            .await
            .unwrap()
    }
}

fn events(bytes: &[u8]) -> Vec<Value> {
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn commands_really_run_concurrently_and_report_failure() {
    let runner = Runner::start(30, &[]).await;
    // Both commands must observe the other command's marker before exiting.
    let a = "touch a; i=0; while [ ! -f b ]; do i=$((i+1)); [ $i -lt 100 ] || exit 9; sleep 0.02; done; printf first";
    let b = "touch b; i=0; while [ ! -f a ]; do i=$((i+1)); [ $i -lt 100 ] || exit 9; sleep 0.02; done; printf second >&2";
    let output = timeout(
        Duration::from_secs(6),
        runner.client().args(["--exec", a, "--exec", b]).output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = events(&output.stdout);
    assert_eq!(
        output
            .iter()
            .filter(|v| v["event"] == "exit" && v["code"] == 0)
            .count(),
        2
    );
    assert!(
        output
            .iter()
            .any(|v| v["event"] == "output" && v["stream"] == "stderr" && v["data"] == "second")
    );
    let output = runner
        .client()
        .args(["--exec", "exit 7"])
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(
        events(&output.stdout)
            .iter()
            .any(|v| v["event"] == "exit" && v["code"] == 7)
    );
}

#[tokio::test]
async fn tus_interrupted_patch_recovers_bytes_and_rejects_wrong_offsets() {
    let runner = Runner::start(30, &[]).await;
    let data = b"abcdef";
    let url = runner.create("resumed.bin", data).await;
    let parsed = Url::parse(&url).unwrap();
    let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", parsed.port().unwrap()))
        .await
        .unwrap();
    // Declare six bytes but disconnect after three, in the middle of one PATCH.
    let request = format!(
        "PATCH {} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nTus-Resumable: 1.0.0\r\nUpload-Offset: 0\r\nContent-Type: application/offset+octet-stream\r\nContent-Length: 6\r\n\r\nabc",
        parsed.path(),
        runner.token
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
    let mut ignored = Vec::new();
    let _ = timeout(Duration::from_secs(2), socket.read_to_end(&mut ignored)).await;
    drop(socket);
    let head = timeout(Duration::from_secs(3), async {
        loop {
            let head = runner.head(&url).await;
            if head.status().is_success() {
                break head;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(head.headers()["upload-offset"], "3");
    assert_eq!(head.headers()["cache-control"], "no-store");
    assert!(!runner.root.path().join("resumed.bin").exists());
    assert_eq!(runner.patch(&url, 0, b"def").await.status(), 409);
    assert_eq!(runner.head(&url).await.headers()["upload-offset"], "3");
    assert_eq!(runner.patch(&url, 3, b"def").await.status(), 204);
    assert_eq!(runner.head(&url).await.headers()["upload-offset"], "6");
    assert_eq!(
        std::fs::read(runner.root.path().join("resumed.bin")).unwrap(),
        data
    );
}

#[tokio::test]
async fn tus_cli_resumes_using_saved_state_and_downloads_exact_bytes() {
    let runner = Runner::start(30, &[]).await;
    let local = tempfile::tempdir().unwrap();
    let source = local.path().join("source.bin");
    let data: Vec<u8> = (0..(16 * 1024 * 1024 + 17))
        .map(|i| (i % 251) as u8)
        .collect();
    tokio::fs::write(&source, &data).await.unwrap();
    let url = runner.create("large.bin", &data).await;
    let initial = 524_301;
    assert_eq!(runner.patch(&url, 0, &data[..initial]).await.status(), 204);
    let state = local.path().join("resume.json");
    tokio::fs::write(&state, serde_json::to_vec(&serde_json::json!({"url": url, "source": source.canonicalize().unwrap(), "destination": "large.bin", "size": data.len(), "sha256": hex::encode(Sha256::digest(&data))})).unwrap()).await.unwrap();
    let output = timeout(
        Duration::from_secs(15),
        runner
            .client()
            .arg("--upload")
            .arg(&source)
            .args(["--to", "large.bin", "--resume-state"])
            .arg(&state)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        events(&output.stdout)
            .iter()
            .any(|v| v["event"] == "upload_resumed" && v["offset"] == initial)
    );
    assert!(!state.exists());
    assert_eq!(
        std::fs::read(runner.root.path().join("large.bin")).unwrap(),
        data
    );
    let downloaded = local.path().join("download.bin");
    let output = runner
        .client()
        .args(["--download", "large.bin", "--output"])
        .arg(&downloaded)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(downloaded).unwrap(), data);
}

#[tokio::test]
async fn tus_version_auth_and_length_are_enforced() {
    let runner = Runner::start(30, &[]).await;
    let client = reqwest::Client::new();
    let base = format!("{}/tus/test_runner", runner.origin);
    let response = client
        .request(reqwest::Method::OPTIONS, &base)
        .bearer_auth(&runner.token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    assert_eq!(response.headers()["tus-extension"], "creation,expiration");
    let response = client
        .post(&base)
        .bearer_auth(&runner.token)
        .header("Tus-Resumable", "2.0.0")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 412);
    assert_eq!(response.headers()["tus-version"], "1.0.0");
    let response = client
        .head(&base)
        .bearer_auth("wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    let url = runner.create("bounded", b"abc").await;
    assert_eq!(runner.patch(&url, 0, b"four").await.status(), 413);
    assert_eq!(runner.head(&url).await.headers()["upload-offset"], "0");
    let output = runner
        .client()
        .env(
            "FSC_LINK",
            runner.link.replacen(&runner.token, &"00".repeat(32), 1),
        )
        .args(["--exec", "true"])
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[tokio::test]
async fn bad_whole_file_digest_discards_the_upload_without_publishing() {
    let runner = Runner::start(30, &[]).await;
    let url = runner.create("invalid.bin", b"abc").await;
    assert_eq!(runner.patch(&url, 0, b"xyz").await.status(), 204);
    let head = runner.head(&url).await;
    assert_eq!(head.status(), 404);
    assert!(!runner.root.path().join("invalid.bin").exists());
    assert!(std::fs::read_dir(runner.root.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".fsc-upload-")
    }));
}

#[tokio::test]
async fn stdin_cancellation_stops_process_group_and_ttl_closes_listener() {
    let mut runner = Runner::start(3, &[]).await;
    let mut command = runner.client();
    let mut client = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = client.stdin.take().unwrap();
    input
        .write_all(b"{\"op\":\"exec\",\"id\":42,\"command\":\"printf $$ > child.pid; sleep 60\"}\n")
        .await
        .unwrap();
    let mut lines = BufReader::new(client.stdout.take().unwrap()).lines();
    timeout(Duration::from_secs(2), async {
        loop {
            if runner.root.path().join("child.pid").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    input
        .write_all(b"{\"op\":\"cancel\",\"id\":42}\n")
        .await
        .unwrap();
    drop(input);
    let mut cancelled = false;
    while let Some(line) = timeout(Duration::from_secs(3), lines.next_line())
        .await
        .unwrap()
        .unwrap()
    {
        let event: Value = serde_json::from_str(&line).unwrap();
        if event["event"] == "exit" && event["reason"] == "cancelled" {
            cancelled = true;
        }
    }
    assert!(cancelled);
    assert!(!client.wait().await.unwrap().success());
    let pid: i32 = tokio::fs::read_to_string(runner.root.path().join("child.pid"))
        .await
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert!(
        timeout(Duration::from_secs(5), runner.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(
        reqwest::Client::new()
            .get(&runner.origin)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn daemon_returns_ready_link_and_expires() {
    let root = tempfile::tempdir().unwrap();
    let output = timeout(
        Duration::from_secs(5),
        Command::new(env!("CARGO_BIN_EXE_fsc"))
            .env("FSC_STATE_DIR", root.path().join(".state"))
            .args([
                "runner",
                "create",
                "--name",
                "daemon_test",
                "--port",
                "0",
                "--ttl",
                "2",
                "--local-plaintext",
                "--daemon",
            ])
            .arg("--root")
            .arg(root.path())
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let link = String::from_utf8(output.stdout).unwrap();
    assert!(link.starts_with("fsc://"));
    let output = Command::new(env!("CARGO_BIN_EXE_fsc"))
        .arg("connect")
        .env("FSC_LINK", link.trim())
        .args(["--exec", "printf daemon"])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    let output = Command::new(env!("CARGO_BIN_EXE_fsc"))
        .arg("connect")
        .env("FSC_LINK", link.trim())
        .args(["--exec", "true"])
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
}

#[tokio::test]
async fn raw_tcp_supports_commands_and_tus_on_the_same_port() {
    let runner = Runner::start(30, &["--transport", "tcp"]).await;
    assert!(runner.link.ends_with("?transport=tcp"));
    let output = runner
        .client()
        .args(["--exec", "printf raw_tcp", "--exec", "printf parallel"])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        events(&output.stdout)
            .iter()
            .filter(|v| v["event"] == "exit")
            .count(),
        2
    );
    let local = tempfile::tempdir().unwrap();
    let source = local.path().join("source");
    tokio::fs::write(&source, b"tcp tus upload").await.unwrap();
    let output = runner
        .client()
        .arg("--upload")
        .arg(source)
        .args(["--to", "uploaded"])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        tokio::fs::read(runner.root.path().join("uploaded"))
            .await
            .unwrap(),
        b"tcp tus upload"
    );
}

fn certificates() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let output = std::process::Command::new("openssl")
            .args(args)
            .current_dir(dir.path())
            .output()
            .expect("OpenSSL is required for the TLS/QUIC integration tests");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(&[
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-keyout",
        "ca.key",
        "-out",
        "ca.pem",
        "-days",
        "1",
        "-subj",
        "/CN=FSC test CA",
    ]);
    run(&[
        "req",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-keyout",
        "server.key",
        "-out",
        "server.csr",
        "-subj",
        "/CN=localhost",
    ]);
    std::fs::write(dir.path().join("extensions"), "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=IP:127.0.0.1,DNS:localhost\n").unwrap();
    run(&[
        "x509",
        "-req",
        "-in",
        "server.csr",
        "-CA",
        "ca.pem",
        "-CAkey",
        "ca.key",
        "-CAcreateserial",
        "-out",
        "server.pem",
        "-days",
        "1",
        "-extfile",
        "extensions",
    ]);
    dir
}

#[tokio::test]
async fn tls_wss_and_quic_authenticate_certificates_and_transfer_data() {
    let certs = certificates();
    let cert = certs.path().join("server.pem");
    let key = certs.path().join("server.key");
    let ca = certs.path().join("ca.pem");
    for mode in ["tls", "wss", "udp"] {
        let runner = Runner::start(
            30,
            &[
                "--transport",
                mode,
                "--tls-cert",
                cert.to_str().unwrap(),
                "--tls-key",
                key.to_str().unwrap(),
            ],
        )
        .await;
        let output = timeout(
            Duration::from_secs(8),
            runner
                .client()
                .args(["--exec", "printf encrypted", "--ca-cert"])
                .arg(&ca)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            output.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            events(&output.stdout)
                .iter()
                .any(|v| v["event"] == "output" && v["data"] == "encrypted")
        );
        let output = timeout(
            Duration::from_secs(8),
            runner.client().args(["--exec", "true"]).output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            !output.status.success(),
            "{mode} accepted an untrusted certificate"
        );
        let source = certs.path().join(format!("source-{mode}"));
        tokio::fs::write(&source, format!("tus over {mode}"))
            .await
            .unwrap();
        let output = runner
            .client()
            .arg("--upload")
            .arg(&source)
            .args(["--to", "uploaded", "--ca-cert"])
            .arg(&ca)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let downloaded = certs.path().join(format!("downloaded-{mode}"));
        let output = runner
            .client()
            .args(["--download", "uploaded", "--output"])
            .arg(&downloaded)
            .arg("--ca-cert")
            .arg(&ca)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            tokio::fs::read(source).await.unwrap(),
            tokio::fs::read(downloaded).await.unwrap()
        );
    }
}

#[tokio::test]
async fn permanent_runner_lifecycle_and_help() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let cli = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fsc"));
        command.env("FSC_STATE_DIR", &state).kill_on_drop(true);
        command
    };
    let output = cli()
        .args([
            "runner",
            "create",
            "--name",
            "persistent",
            "--transport",
            "tcp",
            "--bind",
            "127.0.0.1",
            "--port",
            "0",
            "--daemon",
            "--root",
        ])
        .arg(root.path())
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let original_link = String::from_utf8(output.stdout).unwrap();
    let output = cli()
        .arg("connect")
        .env("FSC_LINK", original_link.trim())
        .args(["--exec", "printf alive"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    assert!(events(&output.stdout)[0]["ttl_remaining_secs"].is_null());
    let output = cli()
        .args(["runner", "list", "--json"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    let rows: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rows[0]["name"], "persistent");
    assert_eq!(rows[0]["status"], "running");
    assert!(rows[0]["ttl_secs"].is_null());
    assert!(rows[0]["expires_unix"].is_null());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("fsc://"));
    let output = cli()
        .args(["runner", "start", "--name", "persistent"])
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    let output = cli()
        .args(["runner", "stop", "--name", "persistent"])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = cli()
        .args(["runner", "list", "--json"])
        .output()
        .await
        .unwrap();
    let rows: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rows[0]["status"], "stopped");
    let output = cli()
        .args(["runner", "start", "--name", "persistent"])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let new_link = String::from_utf8(output.stdout).unwrap();
    assert_ne!(original_link, new_link);
    let output = cli()
        .arg("connect")
        .env("FSC_LINK", new_link.trim())
        .args(["--exec", "printf keep > user-file"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    let output = cli()
        .args(["runner", "remove", "--name", "persistent"])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read(root.path().join("user-file")).unwrap(),
        b"keep"
    );
    let output = cli()
        .args(["runner", "list", "--json"])
        .output()
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        serde_json::json!([])
    );
    let output = cli()
        .args(["runner", "start", "--name", "persistent"])
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    for args in [
        vec!["--help"],
        vec!["runner", "--help"],
        vec!["runner", "create", "--help"],
        vec!["runner", "start", "--help"],
        vec!["connect", "--help"],
    ] {
        let output = cli().args(args).output().await.unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("Usage:"));
    }
}
