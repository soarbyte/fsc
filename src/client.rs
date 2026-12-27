use crate::{
    Connect,
    protocol::{self, Event, Request},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{collections::HashSet, path::PathBuf, time::Duration};
use tempfile::NamedTempFile;
use tokio::{
    fs::File,
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::mpsc,
    time::{Instant, timeout},
};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

type Sender = mpsc::Sender<Message>;

pub async fn run(args: Connect) -> Result<()> {
    if args.upload.is_some() {
        return crate::tus_client::run(&args).await;
    }
    let raw = match (&args.link, &args.link_file) {
        (Some(link), _) => link.clone(),
        (_, Some(file)) => tokio::fs::read_to_string(file)
            .await
            .context("cannot read link file")?,
        _ => bail!("--link, FSC_LINK or --link-file is required"),
    };
    let link = protocol::parse_link(&raw)?;
    let ws = timeout(
        Duration::from_secs(10),
        crate::wire::connect(&link, args.ca_cert.as_deref(), args.allow_insecure),
    )
    .await
    .context("connection timed out")?
    .context("connection or authentication failed")?;
    let (mut sink, mut source) = ws.split();
    let (tx, mut rx) = mpsc::channel::<Message>(protocol::QUEUE);
    let stop = CancellationToken::new();
    let _stop_guard = stop.clone().drop_guard();
    let writer_stop = stop.clone();
    let writer = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = writer_stop.cancelled() => return Ok::<(), anyhow::Error>(()),
                message = rx.recv() => {
                    let Some(message) = message else { return Ok(()) };
                    if let Err(error) = async { timeout(Duration::from_secs(15), sink.send(message)).await??; Ok::<_, anyhow::Error>(()) }.await {
                        writer_stop.cancel(); return Err(error);
                    }
                }
            }
        }
    });
    let result: Result<()> = async {
        let hello = timeout(Duration::from_secs(10), async {
            loop {
                match source.next().await.context("runner disconnected before hello")?? {
                    Message::Text(text) => {
                        let event: Event = serde_json::from_str(&text)?;
                        ensure!(matches!(event, Event::Hello { version: protocol::VERSION, .. }), "unsupported runner protocol");
                        return Ok::<_, anyhow::Error>(event);
                    },
                    Message::Ping(data) => tx.send(Message::Pong(data)).await?,
                    _ => bail!("expected runner hello"),
                }
            }
        }).await.context("runner hello timed out")??;
        print_json(&hello).await?;
        let interactive = args.commands.is_empty() && args.upload.is_none() && args.download.is_none();
        let mut pending = HashSet::new();
        let mut failed = false;
        let mut download = None;
        for (index, command) in args.commands.iter().enumerate() {
            let id = (index + 1) as u64;
            pending.insert(id);
            send(&tx, &Request::Exec { id, command: command.clone(), cwd: None, timeout_secs: 300 }).await?;
        }
        if let Some(path) = &args.download {
            download = Some(Download::new(args.output.clone().context("missing --output")?).await?);
            pending.insert(1);
            send(&tx, &Request::Download { id: 1, path: path.clone() }).await?;
        }
        let mut stdin = BufReader::new(tokio::io::stdin()).take(65537);
        let mut line = Vec::new();
        let mut stdin_closed = !interactive;
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        let mut last_seen = Instant::now();
        loop {
            if stdin_closed && pending.is_empty() { break }
            tokio::select! {
                _ = stop.cancelled() => bail!("connection writer stopped"),
                _ = tokio::signal::ctrl_c() => bail!("interrupted"),
                _ = heartbeat.tick() => {
                    ensure!(last_seen.elapsed() < Duration::from_secs(60), "runner heartbeat timed out");
                    tx.send(Message::Ping(Vec::new().into())).await?;
                },
                result = stdin.read_until(b'\n', &mut line), if !stdin_closed => {
                    let n = result?;
                    if n == 0 { stdin_closed = true; continue }
                    ensure!(line.len() <= 65536, "stdin control line too large");
                    let request: Request = serde_json::from_slice(&line).context("invalid stdin JSON control message")?;
                    line.clear();
                    stdin.set_limit(65537);
                    match &request {
                        Request::Exec { id, .. } => { ensure!(pending.insert(*id), "request id already active"); },
                        Request::Cancel { id } => { ensure!(pending.contains(id), "cannot cancel unknown request id"); },
                        _ => bail!("stdin mode accepts exec and cancel; use --upload or --download for files"),
                    }
                    send(&tx, &request).await?;
                },
                message = source.next() => {
                    let Some(message) = message else { bail!("runner disconnected with unfinished requests") };
                    last_seen = Instant::now();
                    match message? {
                        Message::Text(text) => {
                            let event: Event = serde_json::from_str(&text)?;
                            match &event {
                                Event::Hello { .. } => bail!("duplicate runner hello"),
                                Event::Exit { id, code, reason } => {
                                    ensure!(pending.remove(id), "exit for unknown request");
                                    failed |= *code != Some(0) || reason != "completed";
                                },
                                Event::Error { id, .. } => {
                                    failed = true;
                                    if let Some(id) = id { pending.remove(id); }
                                },
                                Event::DownloadReady { id, size } => {
                                    ensure!(*id == 1, "unexpected download id");
                                    let file = download.as_mut().context("unexpected download_ready")?;
                                    ensure!(file.expected.is_none(), "duplicate download_ready");
                                    file.expected = Some(*size);
                                },
                                Event::Downloaded { id, size, sha256 } => {
                                    ensure!(*id == 1 && pending.remove(id), "unexpected downloaded event");
                                    download.take().context("unexpected downloaded event")?.commit(*size, sha256).await?;
                                },
                                Event::Started { id } => ensure!(pending.contains(id), "started for unknown request"),
                            }
                            print_json(&event).await?;
                        },
                        Message::Binary(bytes) => {
                            let (kind, id, data) = protocol::parse_binary(&bytes)?;
                            ensure!(pending.contains(&id), "binary data for unknown request");
                            match kind {
                                protocol::STDOUT | protocol::STDERR => {
                                    let (encoding, value) = match std::str::from_utf8(data) {
                                        Ok(text) => ("utf8", text.to_owned()),
                                        Err(_) => ("base64", STANDARD.encode(data)),
                                    };
                                    print_json(&serde_json::json!({"event": "output", "id": id,
                                        "stream": if kind == protocol::STDOUT { "stdout" } else { "stderr" },
                                        "encoding": encoding, "data": value})).await?;
                                },
                                protocol::DOWNLOAD => {
                                    ensure!(id == 1, "unexpected download data id");
                                    download.as_mut().context("unexpected download data")?.write(data).await?;
                                },
                                _ => bail!("unexpected binary message kind"),
                            }
                        },
                        Message::Ping(data) => tx.send(Message::Pong(data)).await?,
                        Message::Close(_) => bail!("runner closed connection with unfinished requests"),
                        _ => {},
                    }
                }
            }
        }
        ensure!(!failed, "one or more remote requests failed");
        Ok(())
    }.await;
    stop.cancel();
    writer.abort();
    let _ = writer.await;
    result
}

async fn send(tx: &Sender, request: &Request) -> Result<()> {
    tx.send(protocol::json(request)?)
        .await
        .context("connection closed")
}

pub(crate) async fn print_json(value: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    let mut stdout = tokio::io::stdout();
    stdout.write_all(&bytes).await?;
    stdout.flush().await?;
    Ok(())
}

struct Download {
    file: File,
    temp: NamedTempFile,
    destination: PathBuf,
    expected: Option<u64>,
    received: u64,
    hash: Sha256,
}

impl Download {
    async fn new(destination: PathBuf) -> Result<Self> {
        ensure!(
            !tokio::fs::try_exists(&destination).await?,
            "download destination already exists"
        );
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."))
            .to_path_buf();
        let temp = tokio::task::spawn_blocking(move || {
            NamedTempFile::with_prefix_in(".fsc-download-", parent)
        })
        .await??;
        let file = File::from_std(temp.reopen()?);
        Ok(Self {
            file,
            temp,
            destination,
            expected: None,
            received: 0,
            hash: Sha256::new(),
        })
    }

    async fn write(&mut self, data: &[u8]) -> Result<()> {
        let size = self
            .expected
            .context("download data before download_ready")?;
        ensure!(
            data.len() as u64 <= size - self.received,
            "download exceeds declared size"
        );
        self.file.write_all(data).await?;
        self.hash.update(data);
        self.received += data.len() as u64;
        Ok(())
    }

    async fn commit(mut self, size: u64, expected_hash: &str) -> Result<()> {
        ensure!(
            self.expected == Some(size) && self.received == size,
            "download size mismatch"
        );
        ensure!(
            hex::encode(self.hash.finalize()) == expected_hash,
            "download SHA-256 mismatch"
        );
        self.file.flush().await?;
        self.file.sync_all().await?;
        drop(self.file);
        tokio::task::spawn_blocking(move || self.temp.persist_noclobber(self.destination))
            .await??;
        Ok(())
    }
}
