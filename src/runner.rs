use crate::{
    Create,
    protocol::{self, Event, Request},
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{BufRead, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use tempfile::NamedTempFile;
use tokio::{
    fs::File,
    io::{AsyncRead, AsyncReadExt},
    net::TcpListener,
    process::Command,
    sync::{Semaphore, mpsc},
    task::JoinSet,
    time::{Instant, timeout},
};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use url::Url;

type Sender = mpsc::Sender<Message>;

pub(crate) struct State {
    pub(crate) transport: protocol::Transport,
    pub(crate) name: String,
    pub(crate) token: String,
    pub(crate) root: PathBuf,
    pub(crate) deadline: Option<Instant>,
    pub(crate) expires: Option<SystemTime>,
    jobs: Arc<Semaphore>,
    pub(crate) transfers: Arc<Semaphore>,
    pub(crate) max_upload: u64,
    pub(crate) stop: CancellationToken,
    pub(crate) tus: crate::tus::Store,
    pub(crate) background_tasks: Mutex<JoinSet<()>>,
}

pub async fn run(args: Create, state_dir: &Path) -> Result<()> {
    ensure!(
        protocol::valid_name(&args.name),
        "name must contain 1–64 ASCII letters, digits, underscores or hyphens"
    );
    if args.daemon {
        return daemon(&args.name, state_dir).await;
    }
    let bind = args.bind.unwrap_or_else(|| {
        if (args.domain.is_some() && args.transport == protocol::Transport::Wss)
            || args.local_plaintext
        {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        }
    });
    ensure!(
        !args.local_plaintext || bind.is_loopback(),
        "--local-plaintext requires a loopback bind address"
    );
    ensure!(
        !args.local_plaintext || args.transport == protocol::Transport::Wss,
        "--local-plaintext is only for local WebSocket development"
    );
    ensure!(
        args.transport != protocol::Transport::Tcp || args.tls_cert.is_none(),
        "tcp is plaintext; use --transport tls with certificates"
    );
    let acceptor = match (&args.tls_cert, &args.tls_key) {
        (Some(cert), Some(key)) => Some(crate::tls::acceptor(cert, key)?),
        (None, None) => None,
        _ => bail!("both --tls-cert and --tls-key are required"),
    };
    ensure!(
        acceptor.is_some()
            || args.local_plaintext
            || (args.transport == protocol::Transport::Tcp
                && (bind.is_loopback() || args.allow_insecure))
            || (args.transport == protocol::Transport::Wss
                && args.domain.is_some()
                && bind.is_loopback()),
        "public direct connections require --tls-cert and --tls-key; --domain uses your existing local TLS proxy"
    );
    let root = tokio::fs::canonicalize(&args.root)
        .await
        .context("cannot open runner working directory")?;
    ensure!(root.is_dir(), "--root must be a directory");
    let listener = TcpListener::bind(SocketAddr::new(bind, args.port))
        .await
        .context("cannot bind runner port")?;
    let port = listener.local_addr()?.port();
    let quic = if args.transport == protocol::Transport::Udp {
        Some(crate::wire::quic_server(
            SocketAddr::new(bind, port),
            args.tls_cert
                .as_deref()
                .context("udp requires --tls-cert")?,
            args.tls_key.as_deref().context("udp requires --tls-key")?,
        )?)
    } else {
        None
    };
    let token = hex::encode(rand::random::<[u8; 32]>());
    let link = advertise(&args, bind, port, &token)?;
    let deadline = args
        .ttl
        .map(|seconds| {
            Instant::now()
                .checked_add(Duration::from_secs(seconds))
                .context("TTL is too large")
        })
        .transpose()?;
    let expires = args
        .ttl
        .map(|seconds| {
            SystemTime::now()
                .checked_add(Duration::from_secs(seconds))
                .context("TTL is too large")
        })
        .transpose()?;
    let active = crate::registry::begin(state_dir, &args, expires)?;
    let state = Arc::new(State {
        transport: args.transport,
        name: args.name.clone(),
        token,
        root,
        deadline,
        expires,
        jobs: Arc::new(Semaphore::new(args.max_jobs as usize)),
        transfers: Arc::new(Semaphore::new(args.max_transfers as usize)),
        max_upload: args.max_upload_bytes,
        stop: CancellationToken::new(),
        tus: crate::tus::Store::default(),
        background_tasks: Mutex::new(JoinSet::new()),
    });
    println!("{link}");
    std::io::stdout().flush()?;
    eprintln!(
        "runner={} pid={} listen={} ttl={}",
        args.name,
        std::process::id(),
        listener.local_addr()?,
        args.ttl
            .map(|s| format!("{s}s"))
            .unwrap_or("unlimited".into())
    );
    let connections = Arc::new(Semaphore::new(args.max_connections as usize));
    let mut tasks = JoinSet::new();
    let result: Result<()> = async {
        loop {
            tokio::select! {
                _ = async { if let Some(deadline) = state.deadline { tokio::time::sleep_until(deadline).await; } else { std::future::pending::<()>().await; } } => break,
                _ = state.stop.cancelled() => break,
                _ = shutdown_signal() => break,
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
                control = active.listener.accept() => {
                    let (socket, _) = control?;
                    let instance = active.instance.clone();
                    let stop = state.stop.clone();
                    tasks.spawn(async move { crate::registry::control(socket, instance, stop).await; });
                },
                incoming = async { quic.as_ref().unwrap().accept().await }, if quic.is_some() => {
                    let Some(incoming) = incoming else { break };
                    let Ok(permit) = connections.clone().try_acquire_owned() else { incoming.refuse(); continue };
                    let state = state.clone();
                    tasks.spawn(async move { let _ = crate::wire::accept_quic(incoming, state, permit).await; });
                },
                incoming = listener.accept() => {
                    let (socket, _) = incoming?;
                    let Ok(permit) = connections.clone().try_acquire_owned() else { continue };
                    socket.set_nodelay(true)?;
                    let state = state.clone();
                    let acceptor = acceptor.clone();
                    tasks.spawn(async move {
                        // Authentication failures intentionally omit request/URL/header details.
                        if let Some(acceptor) = acceptor {
                            if let Ok(Ok(stream)) = timeout(Duration::from_secs(5), acceptor.accept(socket)).await {
                                let _ = crate::tus::serve(stream, state, permit).await;
                            }
                        } else { let _ = crate::tus::serve(socket, state, permit).await; }
                    });
                }
            }
        }
        Ok(())
    }.await;
    drop(listener);
    state.stop.cancel();
    if let Some(endpoint) = &quic {
        endpoint.close(0u8.into(), b"runner stopped");
    }
    if timeout(Duration::from_secs(5), async {
        while tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
    let mut background_tasks =
        std::mem::take(&mut *state.background_tasks.lock().expect("session task mutex"));
    if timeout(Duration::from_secs(5), async {
        while background_tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        background_tasks.abort_all();
        while background_tasks.join_next().await.is_some() {}
    }
    eprintln!("runner stopped");
    result
}

fn advertise(args: &Create, bind: IpAddr, port: u16, token: &str) -> Result<String> {
    let extra = if args.local_plaintext {
        "?transport=ws".to_owned()
    } else if args.transport == protocol::Transport::Wss {
        String::new()
    } else {
        format!("?transport={}", args.transport)
    };
    if let Some(domain) = &args.domain {
        let url = Url::parse(domain).context("invalid --domain URL")?;
        ensure!(
            (url.scheme() == args.transport.to_string()
                || (args.transport == protocol::Transport::Udp && url.scheme() == "quic"))
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && (url.path() == "/" || url.path().is_empty())
                && url.query().is_none()
                && url.fragment().is_none(),
            "--domain must match the transport scheme (wss/tls/tcp/udp) and contain only a host and optional public port"
        );
        // The public domain's port is independent of the internal listener port.
        let authority = &url[url::Position::BeforeHost..url::Position::AfterPort];
        return Ok(format!("fsc://{authority}/{}/{token}{extra}", args.name));
    }
    let host = args.host.clone().unwrap_or_else(|| {
        let ip = if bind.is_unspecified() {
            local_ip(bind).unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
        } else {
            bind
        };
        ip.to_string()
    });
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host
    };
    let link = format!("fsc://{host}:{port}/{}/{token}{extra}", args.name);
    protocol::parse_link(&link)?;
    Ok(link)
}

fn local_ip(bind: IpAddr) -> Option<IpAddr> {
    // UDP connect selects a local route; no datagram is sent and no public-IP service is contacted.
    let socket = std::net::UdpSocket::bind(SocketAddr::new(bind, 0)).ok()?;
    let target: SocketAddr = if bind.is_ipv6() {
        "[2001:db8::1]:80"
    } else {
        "192.0.2.1:80"
    }
    .parse()
    .ok()?;
    socket.connect(target).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("signal handler");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn daemon(name: &str, state_dir: &Path) -> Result<()> {
    {
        #[cfg(unix)]
        use std::os::unix::process::CommandExt;
        let log = NamedTempFile::with_prefix("fsc-runner-")?;
        let (log_file, log_path) = log.keep()?;
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command
            .arg("--state-dir")
            .arg(state_dir)
            .args(["runner", "start", "--name", name, "--foreground"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(log_file);
        // SAFETY: setsid is async-signal-safe and touches no Rust allocations after fork.
        #[cfg(unix)]
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::System::Threading::{
                CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
            };
            command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
        }
        let mut child = command.spawn()?;
        let stdout = child.stdout.take().context("missing daemon stdout")?;
        let ready = tokio::task::spawn_blocking(move || {
            let mut line = String::new();
            std::io::BufReader::new(stdout).read_line(&mut line)?;
            Ok::<_, std::io::Error>(line)
        });
        let line = match timeout(Duration::from_secs(10), ready).await {
            Ok(result) => result??,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("daemon startup timed out; inspect {}", log_path.display());
            }
        };
        if !line.starts_with("fsc://") {
            let _ = child.kill();
            let _ = child.wait();
            bail!("daemon failed to start; inspect {}", log_path.display());
        }
        print!("{line}");
        eprintln!("daemon pid={} log={}", child.id(), log_path.display());
        // Reap the daemon if the creating process stays alive (e.g. embedded usage).
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

async fn send(tx: &Sender, event: Event) -> Result<()> {
    tx.send(protocol::json(&event)?)
        .await
        .context("connection closed")
}

pub(crate) async fn session(ws: crate::wire::Connection, state: Arc<State>) -> Result<()> {
    let (mut sink, mut source) = ws.split();
    let stop = state.stop.child_token();
    let _stop_guard = stop.clone().drop_guard();
    let (tx, mut rx) = mpsc::channel::<Message>(protocol::QUEUE);
    let writer_stop = stop.clone();
    let writer = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = writer_stop.cancelled() => break,
                message = rx.recv() => {
                    let Some(message) = message else { break };
                    if !matches!(timeout(Duration::from_secs(15), sink.send(message)).await, Ok(Ok(()))) {
                        writer_stop.cancel(); break;
                    }
                }
            }
        }
    });
    let mut tasks = JoinSet::<u64>::new();
    let mut active = HashMap::<u64, CancellationToken>::new();
    let result: Result<()> = async {
        send(&tx, Event::Hello {
            version: protocol::VERSION,
            ttl_remaining_secs: state.deadline.map(|d| d.saturating_duration_since(Instant::now()).as_secs()),
            max_chunk: protocol::CHUNK,
        }).await?;
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        let mut last_seen = Instant::now();
        loop {
            tokio::select! {
                _ = stop.cancelled() => break,
                Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                    if let Ok(id) = result { active.remove(&id); }
                },
                _ = heartbeat.tick() => {
                    ensure!(last_seen.elapsed() < Duration::from_secs(60), "peer heartbeat timed out");
                    tx.send(Message::Ping(Vec::new().into())).await?;
                },
                message = source.next() => {
                    let Some(message) = message else { break };
                    last_seen = Instant::now();
                    match message? {
                        Message::Text(text) => {
                            ensure!(text.len() <= 65536, "control message too large");
                            let request: Request = match serde_json::from_str(&text) {
                                Ok(request) => request,
                                Err(_) => { send(&tx, Event::Error { id: None, message: "invalid control message".into() }).await?; continue; }
                            };
                            let id = request.id();
                            let result = handle(request, &state, &stop, &tx, &mut tasks, &mut active).await;
                            if let Err(error) = result {
                                send(&tx, Event::Error { id: Some(id), message: error.to_string() }).await?;
                            }
                        },
                        Message::Binary(_) => bail!("uploads use the tus HTTP endpoint"),
                        Message::Ping(data) => { tx.send(Message::Pong(data)).await?; },
                        Message::Close(_) => break,
                        _ => {},
                    }
                }
            }
        }
        Ok(())
    }.await;
    stop.cancel();
    if timeout(Duration::from_secs(3), async {
        while tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
    writer.abort();
    let _ = writer.await;
    result
}

async fn handle(
    request: Request,
    state: &Arc<State>,
    stop: &CancellationToken,
    tx: &Sender,
    tasks: &mut JoinSet<u64>,
    active: &mut HashMap<u64, CancellationToken>,
) -> Result<()> {
    let id = request.id();
    match request {
        Request::Cancel { .. } => {
            if let Some(cancel) = active.get(&id) {
                cancel.cancel();
            } else {
                bail!("unknown active request");
            }
        }
        request => {
            ensure!(!active.contains_key(&id), "request id already active");
            match request {
                Request::Exec {
                    command,
                    cwd,
                    timeout_secs,
                    ..
                } => {
                    ensure!(
                        !command.is_empty() && command.len() <= 32768,
                        "invalid command length"
                    );
                    ensure!(
                        (1..=86400).contains(&timeout_secs),
                        "timeout_secs must be 1..86400"
                    );
                    let permit = state
                        .jobs
                        .clone()
                        .try_acquire_owned()
                        .context("runner command capacity reached")?;
                    let cwd = match cwd {
                        Some(cwd) => state.root.join(cwd),
                        None => state.root.clone(),
                    };
                    let cancel = stop.child_token();
                    active.insert(id, cancel.clone());
                    let tx = tx.clone();
                    tasks.spawn(async move {
                        let _permit = permit;
                        if let Err(error) =
                            execute(id, command, cwd, timeout_secs, &tx, cancel).await
                        {
                            let _ = send(
                                &tx,
                                Event::Error {
                                    id: Some(id),
                                    message: error.to_string(),
                                },
                            )
                            .await;
                        }
                        id
                    });
                }
                Request::Download { path, .. } => {
                    let permit = state
                        .transfers
                        .clone()
                        .try_acquire_owned()
                        .context("runner transfer capacity reached")?;
                    let path = transfer_path(&state.root, &path, true).await?;
                    let cancel = stop.child_token();
                    active.insert(id, cancel.clone());
                    let tx = tx.clone();
                    tasks.spawn(async move {
                        let _permit = permit;
                        let result = tokio::select! {
                            result = download(id, path, &tx) => result,
                            _ = cancel.cancelled() => Err(anyhow::anyhow!("download cancelled")),
                        };
                        if let Err(error) = result {
                            let _ = send(
                                &tx,
                                Event::Error {
                                    id: Some(id),
                                    message: error.to_string(),
                                },
                            )
                            .await;
                        }
                        id
                    });
                }
                _ => unreachable!(),
            }
        }
    }
    Ok(())
}

pub(crate) async fn transfer_path(root: &Path, path: &str, existing: bool) -> Result<PathBuf> {
    let path = Path::new(path);
    ensure!(
        !path.as_os_str().is_empty()
            && path
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
        "transfer path must be relative without '..'"
    );
    let path = root.join(path);
    if existing {
        let path = tokio::fs::canonicalize(path).await?;
        ensure!(
            path.starts_with(root),
            "transfer path resolves outside working directory"
        );
        Ok(path)
    } else {
        let parent = tokio::fs::canonicalize(path.parent().context("missing parent")?).await?;
        ensure!(
            parent.starts_with(root),
            "transfer parent resolves outside working directory"
        );
        Ok(parent.join(path.file_name().context("missing filename")?))
    }
}

#[cfg(unix)]
struct ProcessGroup(u32);
#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: the negative PID targets the process group created for this command.
        unsafe {
            libc::kill(-(self.0 as i32), libc::SIGKILL);
        }
    }
}

async fn execute(
    id: u64,
    command: String,
    cwd: PathBuf,
    seconds: u64,
    tx: &Sender,
    cancel: CancellationToken,
) -> Result<()> {
    #[cfg(unix)]
    let mut builder = {
        let mut shell = Command::new("/bin/sh");
        shell.arg("-c").arg(command);
        shell
    };
    #[cfg(windows)]
    let (mut builder, guard) = {
        use base64::Engine;
        use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let powershell =
            PathBuf::from(system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let script = format!(
            "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); $OutputEncoding=[Console]::OutputEncoding; & {{\n{command}\n}}; if (-not $?) {{ if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}; exit 1 }}"
        );
        let encoded: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(encoded);
        let mut shell = Command::new(powershell);
        shell.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
            &encoded,
        ]);
        shell.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        (shell, crate::windows::Job::new()?)
    };
    builder
        .current_dir(cwd)
        // Do not leak credentials inherited by a long-lived runner into remote jobs.
        .env_remove("FSC_LINK")
        .env_remove("FSC_TLS_KEY")
        .env_remove("FSC_TLS_CERT")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    builder.process_group(0);
    let mut child = builder.spawn().context("cannot spawn shell")?;
    #[cfg(unix)]
    let guard = ProcessGroup(child.id().context("missing child pid")?);
    #[cfg(windows)]
    guard.assign_and_resume(&child)?;
    let stdout = child.stdout.take().context("missing stdout")?;
    let stderr = child.stderr.take().context("missing stderr")?;
    send(tx, Event::Started { id }).await?;
    let result = tokio::select! {
        _ = cancel.cancelled() => (None, "cancelled".to_owned()),
        result = timeout(Duration::from_secs(seconds), async {
            let (_, _, status) = tokio::try_join!(pump(stdout, id, protocol::STDOUT, tx), pump(stderr, id, protocol::STDERR, tx), async { Ok::<_, anyhow::Error>(child.wait().await?) })?;
            Ok::<_, anyhow::Error>(status)
        }) => match result {
            Ok(Ok(status)) => (status.code(), if status.success() { "completed" } else { "failed" }.to_owned()),
            Ok(Err(error)) => return Err(error),
            Err(_) => (None, "timeout".to_owned()),
        },
    };
    drop(guard);
    let _ = child.wait().await;
    send(
        tx,
        Event::Exit {
            id,
            code: result.0,
            reason: result.1,
        },
    )
    .await
}

async fn pump<R: AsyncRead + Unpin>(mut reader: R, id: u64, kind: u8, tx: &Sender) -> Result<()> {
    let mut buffer = vec![0; protocol::CHUNK];
    loop {
        let n = reader.read(&mut buffer).await?;
        if n == 0 {
            return Ok(());
        }
        tx.send(protocol::binary(kind, id, &buffer[..n])).await?;
    }
}

async fn download(id: u64, path: PathBuf, tx: &Sender) -> Result<()> {
    let mut file = File::open(path).await?;
    let metadata = file.metadata().await?;
    ensure!(metadata.is_file(), "download source must be a regular file");
    let size = metadata.len();
    send(tx, Event::DownloadReady { id, size }).await?;
    let mut hash = Sha256::new();
    let mut sent = 0u64;
    let mut buffer = vec![0; protocol::CHUNK];
    while sent < size {
        let max_read = usize::try_from((size - sent).min(protocol::CHUNK as u64))?;
        let n = file.read(&mut buffer[..max_read]).await?;
        ensure!(n != 0, "download source changed during transfer");
        tx.send(protocol::binary(protocol::DOWNLOAD, id, &buffer[..n]))
            .await?;
        hash.update(&buffer[..n]);
        sent += n as u64;
    }
    send(
        tx,
        Event::Downloaded {
            id,
            size: sent,
            sha256: hex::encode(hash.finalize()),
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn transfer_paths_reject_escape() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        assert!(transfer_path(&root, "../escape", false).await.is_err());
        assert!(transfer_path(&root, "/absolute", false).await.is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/tmp", root.join("out")).unwrap();
            assert!(transfer_path(&root, "out/file", false).await.is_err());
        }
    }
}
