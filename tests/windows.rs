#![cfg(windows)]
use serde_json::Value;
use std::{process::Stdio, time::Duration};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    time::timeout,
};

struct Runner {
    child: Child,
    root: TempDir,
    link: String,
}
impl Runner {
    async fn start() -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_fsc"))
            .env("FSC_STATE_DIR", root.path().join("state"))
            .args([
                "runner",
                "create",
                "--name",
                "windows",
                "--transport",
                "tcp",
                "--bind",
                "127.0.0.1",
                "--port",
                "0",
                "--ttl",
                "90",
                "--root",
            ])
            .arg(root.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut link = String::new();
        timeout(
            Duration::from_secs(10),
            BufReader::new(child.stdout.take().unwrap()).read_line(&mut link),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(link.starts_with("fsc://"));
        Self {
            child,
            root,
            link: link.trim().to_owned(),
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
    async fn stop(&mut self) {
        let output = Command::new(env!("CARGO_BIN_EXE_fsc"))
            .env("FSC_STATE_DIR", self.root.path().join("state"))
            .args(["runner", "stop", "--name", "windows"])
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(self.child.wait().await.unwrap().success());
    }
}

#[tokio::test]
async fn powershell_commands_and_tus_roundtrip() {
    let mut runner = Runner::start().await;
    let output = timeout(
        Duration::from_secs(20),
        runner
            .client()
            .args([
                "--exec",
                "Write-Output 'hello from PowerShell'",
                "--exec",
                "Get-Location",
            ])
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
    let events: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        events
            .iter()
            .filter(|v| v["event"] == "exit" && v["code"] == 0)
            .count(),
        2
    );
    assert!(events.iter().any(|v| {
        v["event"] == "output"
            && v["data"]
                .as_str()
                .is_some_and(|s| s.contains("hello from PowerShell"))
    }));
    let local = tempfile::tempdir().unwrap();
    let source = local.path().join("source.bin");
    let data: Vec<u8> = (0..(5 * 1024 * 1024 + 17))
        .map(|n| (n % 251) as u8)
        .collect();
    tokio::fs::write(&source, &data).await.unwrap();
    let output = runner
        .client()
        .arg("--upload")
        .arg(&source)
        .args(["--to", "uploaded.bin"])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let target = local.path().join("downloaded.bin");
    let output = runner
        .client()
        .args(["--download", "uploaded.bin", "--output"])
        .arg(&target)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(tokio::fs::read(target).await.unwrap(), data);
    let output = runner
        .client()
        .args(["--exec", "exit 7"])
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    runner.stop().await;
}

#[tokio::test]
async fn cancellation_terminates_windows_job_descendants() {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    let mut runner = Runner::start().await;
    let mut client = runner
        .client()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = client.stdin.take().unwrap();
    let command = "$s=[Diagnostics.ProcessStartInfo]::new(); $s.FileName='powershell.exe'; $s.Arguments='-NoProfile -NonInteractive -Command \"Start-Sleep -Seconds 60\"'; $s.UseShellExecute=$false; $s.CreateNoWindow=$true; $p=[Diagnostics.Process]::Start($s); [IO.File]::WriteAllText((Join-Path (Get-Location) 'descendant.pid'), [string]$p.Id); Start-Sleep -Seconds 60";
    let mut request =
        serde_json::to_vec(&serde_json::json!({"op":"exec","id":1,"command":command})).unwrap();
    request.push(b'\n');
    input.write_all(&request).await.unwrap();
    let path = runner.root.path().join("descendant.pid");
    timeout(Duration::from_secs(20), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    let pid: u32 = tokio::fs::read_to_string(path)
        .await
        .unwrap()
        .parse()
        .unwrap();
    // SAFETY: this PID belongs to the child created by this test; the handle only permits waiting.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    assert!(!handle.is_null());
    // SAFETY: OpenProcess returned a valid owned handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    input
        .write_all(b"{\"op\":\"cancel\",\"id\":1}\n")
        .await
        .unwrap();
    drop(input);
    let output = timeout(Duration::from_secs(10), client.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!output.status.success());
    // SAFETY: handle is live and refers to the test descendant, avoiding PID reuse.
    assert_eq!(
        unsafe { WaitForSingleObject(handle.as_raw_handle(), 5000) },
        0
    );
    runner.stop().await;
}

#[tokio::test]
async fn windows_daemon_start_stop_remove_without_ttl() {
    timeout(Duration::from_secs(60), windows_daemon_lifecycle())
        .await
        .expect("daemon lifecycle must complete without retaining launcher pipes");
}

async fn windows_daemon_lifecycle() {
    let root = tempfile::tempdir().unwrap();
    let cli = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fsc"));
        command
            .env("FSC_STATE_DIR", root.path().join("state"))
            .kill_on_drop(true);
        command
    };
    let output = cli()
        .args([
            "runner",
            "create",
            "--name",
            "background",
            "--transport",
            "tcp",
            "--bind",
            "127.0.0.1",
            "--port",
            "0",
            "--daemon",
        ])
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
    assert_eq!(rows[0]["status"], "running");
    assert!(rows[0]["ttl_secs"].is_null());
    for action in ["stop", "start", "remove"] {
        let output = cli()
            .args(["runner", action, "--name", "background"])
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{action}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let output = cli()
        .args(["runner", "list", "--json"])
        .output()
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        serde_json::json!([])
    );
}
