use crate::{Create, protocol, runner};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::{
    fs::{File, OpenOptions, TryLockError},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

#[derive(Serialize, Deserialize)]
struct Entry {
    config: Create,
    runtime: Option<Runtime>,
}
#[derive(Serialize, Deserialize)]
struct Runtime {
    pid: u32,
    control: std::net::SocketAddr,
    instance: String,
    expires_unix: Option<u64>,
}

pub fn directory(configured: Option<PathBuf>) -> Result<PathBuf> {
    #[cfg(unix)]
    let path = configured
        .or_else(|| std::env::var_os("XDG_STATE_HOME").map(|p| PathBuf::from(p).join("fsc")))
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/state/fsc")))
        .context("set --state-dir or FSC_STATE_DIR")?;
    #[cfg(windows)]
    let path = configured
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("fsc")))
        .context("set --state-dir or FSC_STATE_DIR")?;
    Ok(if path.is_absolute() {
        path
    } else {
        std::env::current_dir()?.join(path)
    })
}

fn secure_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        let metadata = std::fs::metadata(path)?;
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0,
            "runner state directory must be owned by this user with mode 0700"
        );
    }
    #[cfg(windows)]
    std::fs::create_dir_all(path)?;
    Ok(())
}

fn entry_path(directory: &Path, name: &str) -> Result<PathBuf> {
    ensure!(protocol::valid_name(name), "invalid runner name");
    Ok(directory.join(format!("{name}.json")))
}

fn load(directory: &Path, name: &str) -> Result<Entry> {
    let entry: Entry = serde_json::from_slice(
        &std::fs::read(entry_path(directory, name)?)
            .with_context(|| format!("runner '{name}' not found"))?,
    )?;
    ensure!(entry.config.name == name, "runner state name mismatch");
    Ok(entry)
}

fn write_entry(directory: &Path, entry: &Entry, new: bool) -> Result<()> {
    let mut temporary = tempfile::NamedTempFile::with_prefix_in(".state-", directory)?;
    temporary.write_all(&serde_json::to_vec_pretty(entry)?)?;
    temporary.as_file().sync_all()?;
    let path = entry_path(directory, &entry.config.name)?;
    if new {
        temporary
            .persist_noclobber(path)
            .context("runner already exists; use start or remove")?;
    } else {
        temporary.persist(path)?;
    }
    Ok(())
}

fn lock(directory: &Path, name: &str) -> Result<Option<File>> {
    entry_path(directory, name)?;
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options.open(directory.join(format!("{name}.lock")))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

pub async fn create(mut config: Create, directory: &Path) -> Result<()> {
    secure_directory(directory)?;
    entry_path(directory, &config.name)?;
    config.root = tokio::fs::canonicalize(&config.root)
        .await
        .context("cannot open runner working directory")?;
    for path in [&mut config.tls_cert, &mut config.tls_key]
        .into_iter()
        .flatten()
    {
        *path = tokio::fs::canonicalize(&*path).await?;
    }
    let mut saved = config.clone();
    saved.daemon = false;
    write_entry(
        directory,
        &Entry {
            config: saved,
            runtime: None,
        },
        true,
    )?;
    runner::run(config, directory).await
}

pub async fn start(directory: &Path, name: &str, foreground: bool) -> Result<()> {
    secure_directory(directory)?;
    let mut config = load(directory, name)?.config;
    ensure!(
        lock(directory, name)?.is_some(),
        "runner '{name}' is already running"
    );
    config.daemon = !foreground;
    runner::run(config, directory).await
}

pub struct Active {
    pub listener: TcpListener,
    pub instance: String,
    directory: PathBuf,
    entry: Entry,
    _lock: File,
}

pub fn begin(directory: &Path, config: &Create, expires: Option<SystemTime>) -> Result<Active> {
    let lock = lock(directory, &config.name)?.context("runner is already running")?;
    let socket = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    socket.set_nonblocking(true)?;
    let control = socket.local_addr()?;
    let listener = TcpListener::from_std(socket)?;
    let instance = hex::encode(rand::random::<[u8; 32]>());
    let entry = Entry {
        config: load(directory, &config.name)?.config,
        runtime: Some(Runtime {
            pid: std::process::id(),
            control,
            instance: instance.clone(),
            expires_unix: expires
                .map(|t| t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()),
        }),
    };
    write_entry(directory, &entry, false)?;
    Ok(Active {
        listener,
        instance,
        directory: directory.to_path_buf(),
        entry,
        _lock: lock,
    })
}

impl Drop for Active {
    fn drop(&mut self) {
        self.entry.runtime = None;
        let _ = write_entry(&self.directory, &self.entry, false);
    }
}

#[derive(Deserialize, Serialize)]
struct Control {
    action: String,
    instance: String,
}

pub async fn control(mut socket: TcpStream, expected: String, stop: CancellationToken) {
    let result: Result<()> = async {
        let mut bytes = Vec::new();
        let mut input = BufReader::new(&mut socket).take(2049);
        timeout(Duration::from_secs(1), input.read_until(b'\n', &mut bytes)).await??;
        ensure!(bytes.len() <= 2048, "control request too large");
        let request: Control = serde_json::from_slice(&bytes)?;
        ensure!(
            bool::from(request.instance.as_bytes().ct_eq(expected.as_bytes()))
                && request.action == "stop",
            "invalid control request"
        );
        socket.write_all(b"stopping\n").await?;
        stop.cancel();
        Ok(())
    }
    .await;
    let _ = result;
}

pub async fn stop(directory: &Path, name: &str) -> Result<()> {
    let entry = load(directory, name)?;
    secure_directory(directory)?;
    if lock(directory, name)?.is_some() {
        println!("{name}: already stopped");
        return Ok(());
    }
    let runtime = entry
        .runtime
        .context("runner is starting; retry stop shortly")?;
    let mut socket = timeout(Duration::from_secs(2), TcpStream::connect(runtime.control)).await??;
    let mut bytes = serde_json::to_vec(&Control {
        action: "stop".into(),
        instance: runtime.instance,
    })?;
    bytes.push(b'\n');
    socket.write_all(&bytes).await?;
    let mut reply = String::new();
    timeout(
        Duration::from_secs(2),
        BufReader::new(socket).read_line(&mut reply),
    )
    .await??;
    ensure!(reply == "stopping\n", "runner did not acknowledge stop");
    timeout(Duration::from_secs(12), async {
        loop {
            if lock(directory, name)?.is_some() {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .context("runner acknowledged stop but cleanup is still in progress")??;
    println!("{name}: stopped");
    Ok(())
}

pub async fn remove(directory: &Path, name: &str) -> Result<()> {
    stop(directory, name).await?;
    let _lock = lock(directory, name)?.context("runner restarted during remove; retry")?;
    std::fs::remove_file(entry_path(directory, name)?)?;
    // Keep the lock inode: unlinking it would allow concurrent processes to lock different files.
    println!("{name}: removed");
    Ok(())
}

pub async fn list(directory: &Path, json: bool) -> Result<()> {
    if !directory.exists() {
        println!("{}", if json { "[]" } else { "No runners registered." });
        return Ok(());
    }
    secure_directory(directory)?;
    let mut names: Vec<_> = std::fs::read_dir(directory)?
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if path.extension()? != "json" {
                return None;
            }
            path.file_stem()?.to_str().map(str::to_owned)
        })
        .collect();
    names.sort();
    let mut rows = Vec::new();
    for name in names {
        let entry = load(directory, &name)?;
        let running = lock(directory, &name)?.is_none();
        let runtime = entry.runtime.as_ref().filter(|_| running);
        rows.push(serde_json::json!({"name": name, "status": if running { "running" } else { "stopped" },
            "transport": entry.config.transport, "port": entry.config.port, "domain": entry.config.domain,
            "pid": runtime.map(|r| r.pid), "ttl_secs": entry.config.ttl, "expires_unix": runtime.and_then(|r| r.expires_unix)}));
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else if rows.is_empty() {
        println!("No runners registered.");
    } else {
        println!(
            "{:<24} {:<9} {:<6} {:<7} {:<8} TTL",
            "NAME", "STATUS", "MODE", "PORT", "PID"
        );
        for row in rows {
            let ttl = row["ttl_secs"]
                .as_u64()
                .map(|n| format!("{n}s"))
                .unwrap_or("unlimited".into());
            let pid = row["pid"]
                .as_u64()
                .map(|n| n.to_string())
                .unwrap_or("-".into());
            println!(
                "{:<24} {:<9} {:<6} {:<7} {:<8} {}",
                row["name"].as_str().unwrap(),
                row["status"].as_str().unwrap(),
                row["transport"].as_str().unwrap(),
                row["port"].as_u64().unwrap(),
                pid,
                ttl
            );
        }
    }
    Ok(())
}
