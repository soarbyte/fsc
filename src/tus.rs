//! tus 1.0 core + creation + expiration on the runner's existing HTTP listener.
use crate::{
    protocol,
    runner::{self, State},
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use http_body_util::{BodyExt, Full};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use subtle::ConstantTimeEq;
use tempfile::NamedTempFile;
use tokio::{
    fs::File,
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt},
    sync::{Mutex, OwnedSemaphorePermit},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{handshake::server::create_response, protocol::Role},
};

type HttpResponse = Response<Full<Bytes>>;
type HttpResult = std::result::Result<HttpResponse, (StatusCode, String)>;
const VERSION: &str = "1.0.0";

#[derive(Default)]
pub(crate) struct Store(Mutex<HashMap<String, Arc<Mutex<Upload>>>>);

pub(crate) async fn serve<S>(
    mut stream: S,
    state: Arc<State>,
    permit: OwnedSemaphorePermit,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut prefix = [0; 4];
    tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut prefix)).await??;
    if &prefix == crate::wire::MAGIC {
        ensure!(
            matches!(
                state.transport,
                protocol::Transport::Tcp | protocol::Transport::Tls
            ),
            "raw TCP transport is disabled"
        );
        return crate::wire::authorize(stream, state, Arc::new(permit)).await;
    }
    let stream = crate::wire::Prefixed {
        prefix: std::io::Cursor::new(prefix),
        inner: stream,
    };
    let stop = state.stop.clone();
    let permit = Arc::new(permit);
    let service = service_fn(move |request| {
        let state = state.clone();
        let permit = permit.clone();
        async move { Ok::<_, Infallible>(route(request, state, permit).await) }
    });
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(Duration::from_secs(5))
        .max_buf_size(32768);
    let connection = builder
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    tokio::select! { result = connection => { result?; }, _ = stop.cancelled() => {} }
    Ok(())
}

fn response(status: StatusCode, body: impl Into<Bytes>) -> HttpResponse {
    let mut response = Response::new(Full::new(body.into()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert("tus-resumable", VERSION.parse().unwrap());
    response
        .headers_mut()
        .insert("cache-control", "no-store".parse().unwrap());
    response
}

fn header<'a>(request: &'a Request<Incoming>, name: &str) -> Option<&'a str> {
    request.headers().get(name)?.to_str().ok()
}

fn number(
    request: &Request<Incoming>,
    name: &str,
) -> std::result::Result<u64, (StatusCode, String)> {
    header(request, name)
        .and_then(|v| {
            if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
                v.parse().ok()
            } else {
                None
            }
        })
        .ok_or_else(|| (StatusCode::BAD_REQUEST, format!("invalid {name}")))
}

async fn route(
    mut request: Request<Incoming>,
    state: Arc<State>,
    permit: Arc<OwnedSemaphorePermit>,
) -> HttpResponse {
    let expected = format!("Bearer {}", state.token);
    let supplied = request
        .headers()
        .get("authorization")
        .map(|v| v.as_bytes())
        .unwrap_or_default()
        .to_owned();
    if !bool::from(supplied.ct_eq(expected.as_bytes())) {
        return response(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if state.stop.is_cancelled()
        || state
            .deadline
            .is_some_and(|d| tokio::time::Instant::now() >= d)
    {
        return response(StatusCode::GONE, "runner expired");
    }
    if request.uri().query().is_some() {
        return response(StatusCode::BAD_REQUEST, "unexpected query");
    }
    let ws_path = format!("/v1/{}", state.name);
    if request.uri().path() == ws_path {
        if state.transport != protocol::Transport::Wss {
            return response(StatusCode::NOT_FOUND, "websocket transport is disabled");
        }
        let mut handshake = hyper::Request::new(());
        *handshake.method_mut() = request.method().clone();
        *handshake.uri_mut() = request.uri().clone();
        *handshake.version_mut() = request.version();
        *handshake.headers_mut() = request.headers().clone();
        let Ok(upgrade_response) = create_response(&handshake) else {
            return response(StatusCode::BAD_REQUEST, "invalid websocket upgrade");
        };
        let upgrade = hyper::upgrade::on(&mut request);
        let task_state = state.clone();
        let mut tasks = state.background_tasks.lock().expect("session task mutex");
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            let _permit = permit;
            if let Ok(Ok(stream)) = tokio::time::timeout(Duration::from_secs(5), upgrade).await {
                let ws = WebSocketStream::from_raw_socket(
                    TokioIo::new(stream),
                    Role::Server,
                    Some(protocol::ws_config()),
                )
                .await;
                let _ = runner::session(crate::wire::websocket(ws), task_state).await;
            }
        });
        return upgrade_response.map(|_| Full::new(Bytes::new()));
    }
    let base = format!("/tus/{}", state.name);
    if request.uri().path() != base && !request.uri().path().starts_with(&format!("{base}/")) {
        return response(StatusCode::NOT_FOUND, "not found");
    }
    let method = header(&request, "x-http-method-override")
        .unwrap_or(request.method().as_str())
        .to_owned();
    if method == "OPTIONS" {
        let mut result = response(StatusCode::NO_CONTENT, Bytes::new());
        result
            .headers_mut()
            .insert("tus-version", VERSION.parse().unwrap());
        result.headers_mut().insert(
            "tus-extension",
            if state.expires.is_some() {
                "creation,expiration"
            } else {
                "creation"
            }
            .parse()
            .unwrap(),
        );
        result.headers_mut().insert(
            "tus-max-size",
            state.max_upload.to_string().parse().unwrap(),
        );
        return result;
    }
    if header(&request, "tus-resumable") != Some(VERSION) {
        let mut result = response(StatusCode::PRECONDITION_FAILED, "unsupported tus version");
        result
            .headers_mut()
            .insert("tus-version", VERSION.parse().unwrap());
        return result;
    }
    let result = tus_request(request, &method, &base, &state).await;
    match result {
        Ok(result) => result,
        Err((status, message)) => response(status, message),
    }
}

fn failure(error: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, error.to_string())
}
fn internal(error: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

async fn tus_request(
    mut request: Request<Incoming>,
    method: &str,
    base: &str,
    state: &Arc<State>,
) -> HttpResult {
    if method == "POST" && request.uri().path() == base {
        let length = number(&request, "upload-length")?;
        if length > state.max_upload {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "upload exceeds configured size limit".into(),
            ));
        }
        if request.headers().contains_key("upload-defer-length")
            || request.headers().contains_key("upload-concat")
            || request.headers().contains_key("transfer-encoding")
            || header(&request, "content-length").is_some_and(|v| v != "0")
        {
            return Err((
                StatusCode::BAD_REQUEST,
                "creation requires an empty body and a known length".into(),
            ));
        }
        let metadata = header(&request, "upload-metadata")
            .unwrap_or_default()
            .to_owned();
        let fields = parse_metadata(&metadata).map_err(failure)?;
        let path = fields
            .get("path")
            .or_else(|| fields.get("filename"))
            .context("path or filename metadata is required")
            .map_err(failure)?;
        let path = std::str::from_utf8(path).map_err(failure)?;
        let destination = runner::transfer_path(&state.root, path, false)
            .await
            .map_err(failure)?;
        let digest = fields
            .get("sha256")
            .map(|v| String::from_utf8(v.clone()))
            .transpose()
            .map_err(failure)?;
        if let Some(digest) = &digest
            && (digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(failure("invalid sha256 metadata"));
        }
        let mut store = state.tus.0.lock().await;
        if store.len() >= 128 {
            let completed = store.iter().find_map(|(id, upload)| {
                upload
                    .try_lock()
                    .ok()
                    .filter(|u| u.complete)
                    .map(|_| id.clone())
            });
            if let Some(id) = completed {
                store.remove(&id);
            }
        }
        if store.len() >= 128 {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "runner upload resource capacity reached".into(),
            ));
        }
        let mut upload = Upload::new(destination, length, metadata, digest)
            .await
            .map_err(failure)?;
        if length == 0 {
            upload.finish().await.map_err(internal)?;
        }
        let id = hex::encode(rand::random::<[u8; 16]>());
        store.insert(id.clone(), Arc::new(Mutex::new(upload)));
        let mut result = response(StatusCode::CREATED, Bytes::new());
        result
            .headers_mut()
            .insert("location", format!("{base}/{id}").parse().unwrap());
        if let Some(expires) = state.expires {
            result.headers_mut().insert(
                "upload-expires",
                httpdate::fmt_http_date(expires).parse().unwrap(),
            );
        }
        return Ok(result);
    }
    let id = request
        .uri()
        .path()
        .strip_prefix(&format!("{base}/"))
        .unwrap_or_default()
        .to_owned();
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err((StatusCode::NOT_FOUND, "upload not found".into()));
    }
    let resource = state
        .tus
        .0
        .lock()
        .await
        .get(&id)
        .cloned()
        .ok_or((StatusCode::NOT_FOUND, "upload not found".into()))?;
    let mut upload = resource.try_lock().map_err(|_| {
        (
            StatusCode::CONFLICT,
            "upload is busy; query HEAD again".into(),
        )
    })?;
    upload.recover().await.map_err(internal)?;
    if method == "HEAD" {
        if upload.offset == upload.length && !upload.complete {
            if !upload.finishing {
                upload.finishing = true;
                finalize(id.clone(), resource.clone(), state);
            }
            return Err((
                StatusCode::CONFLICT,
                "upload is finalizing; retry HEAD".into(),
            ));
        }
        let mut result = response(StatusCode::OK, Bytes::new());
        upload.headers(&mut result, state);
        return Ok(result);
    }
    if method != "PATCH" {
        return Err((
            StatusCode::METHOD_NOT_ALLOWED,
            "expected HEAD or PATCH".into(),
        ));
    }
    if header(&request, "content-type") != Some("application/offset+octet-stream") {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "expected application/offset+octet-stream".into(),
        ));
    }
    if request.headers().contains_key("upload-checksum") {
        return Err(failure(
            "checksum extension is not supported; use sha256 metadata for whole-file validation",
        ));
    }
    let offset = number(&request, "upload-offset")?;
    if offset != upload.offset {
        return Err((StatusCode::CONFLICT, "upload offset mismatch".into()));
    }
    if request.headers().contains_key("content-length")
        && number(&request, "content-length")? > upload.length - upload.offset
    {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "PATCH exceeds upload length".into(),
        ));
    }
    let _permit = state.transfers.clone().try_acquire_owned().map_err(|_| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "runner transfer capacity reached".into(),
        )
    })?;
    while let Some(frame) =
        tokio::time::timeout(Duration::from_secs(30), request.body_mut().frame())
            .await
            .map_err(failure)?
    {
        let frame = frame.map_err(failure)?;
        if let Ok(bytes) = frame.into_data() {
            if bytes.len() as u64 > upload.length - upload.offset {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "PATCH exceeds upload length".into(),
                ));
            }
            if upload.complete && !bytes.is_empty() {
                return Err((StatusCode::CONFLICT, "upload already completed".into()));
            }
            let mut remaining = bytes.as_ref();
            while !remaining.is_empty() {
                let n = upload.file.write(remaining).await.map_err(internal)?;
                if n == 0 {
                    return Err(internal("failed to write upload data"));
                }
                upload.offset += n as u64;
                remaining = &remaining[n..];
            }
        }
    }
    upload.file.flush().await.map_err(internal)?;
    // Completing a file is idempotent, including after a lost final response.
    if upload.offset == upload.length && !upload.complete && !upload.finishing {
        upload.finishing = true;
        finalize(id, resource.clone(), state);
    }
    let mut result = response(StatusCode::NO_CONTENT, Bytes::new());
    upload.headers(&mut result, state);
    Ok(result)
}

fn finalize(id: String, resource: Arc<Mutex<Upload>>, state: &Arc<State>) {
    let task_state = state.clone();
    let mut tasks = state
        .background_tasks
        .lock()
        .expect("background task mutex");
    while tasks.try_join_next().is_some() {}
    tasks.spawn(async move {
        let result = tokio::select! {
            _ = task_state.stop.cancelled() => return,
            result = async {
                let mut upload = resource.lock().await;
                let _permit = task_state.transfers.clone().acquire_owned().await?;
                upload.finish().await
            } => result,
        };
        if result.is_err() {
            task_state.tus.0.lock().await.remove(&id);
        }
    });
}

fn parse_metadata(raw: &str) -> Result<HashMap<String, Vec<u8>>> {
    ensure!(raw.len() <= 8192, "metadata too large");
    let mut fields = HashMap::new();
    let mut keys = HashSet::new();
    if raw.is_empty() {
        return Ok(fields);
    }
    for pair in raw.split(',') {
        let (key, value) = pair.split_once(' ').unwrap_or((pair, ""));
        ensure!(
            !key.is_empty() && key.bytes().all(|c| c.is_ascii_graphic() && c != b','),
            "invalid metadata key"
        );
        ensure!(keys.insert(key), "duplicate metadata key");
        fields.insert(key.to_owned(), STANDARD.decode(value)?);
    }
    Ok(fields)
}

struct Upload {
    file: File,
    temp: Option<NamedTempFile>,
    destination: PathBuf,
    length: u64,
    offset: u64,
    metadata: String,
    expected_hash: Option<String>,
    digest: Option<String>,
    complete: bool,
    finishing: bool,
    failed: bool,
}

impl Upload {
    async fn new(
        destination: PathBuf,
        length: u64,
        metadata: String,
        expected_hash: Option<String>,
    ) -> Result<Self> {
        ensure!(
            !tokio::fs::try_exists(&destination).await?,
            "destination already exists"
        );
        let parent = destination
            .parent()
            .context("missing parent")?
            .to_path_buf();
        let temp = tokio::task::spawn_blocking(move || {
            NamedTempFile::with_prefix_in(".fsc-upload-", parent)
        })
        .await??;
        let file = File::from_std(temp.reopen()?);
        Ok(Self {
            file,
            temp: Some(temp),
            destination,
            length,
            offset: 0,
            metadata,
            expected_hash,
            digest: None,
            complete: false,
            finishing: false,
            failed: false,
        })
    }

    async fn recover(&mut self) -> Result<()> {
        ensure!(
            !self.failed,
            "upload failed validation; create a new upload"
        );
        if !self.complete {
            // Disk length is authoritative even when a PATCH future was dropped
            // between an asynchronous write and updating the in-memory offset.
            self.file.flush().await?;
            self.offset = self.file.metadata().await?.len();
            ensure!(self.offset <= self.length, "invalid stored upload length");
            self.file
                .seek(std::io::SeekFrom::Start(self.offset))
                .await?;
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        self.file.flush().await?;
        self.file.sync_all().await?;
        let mut reader = File::from_std(
            self.temp
                .as_ref()
                .context("upload has no temporary file")?
                .reopen()?,
        );
        let mut hash = Sha256::new();
        let mut buffer = vec![0; protocol::CHUNK];
        loop {
            let n = reader.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
        }
        let digest = hex::encode(hash.finalize());
        if self
            .expected_hash
            .as_ref()
            .is_some_and(|expected| !expected.eq_ignore_ascii_case(&digest))
        {
            self.failed = true;
            self.temp.take();
            anyhow::bail!("upload SHA-256 mismatch");
        }
        let temp = self.temp.take().context("upload has no temporary file")?;
        let destination = self.destination.clone();
        if let Err(error) =
            tokio::task::spawn_blocking(move || temp.persist_noclobber(destination)).await?
        {
            self.failed = true;
            return Err(error.into());
        }
        self.digest = Some(digest);
        self.complete = true;
        Ok(())
    }

    fn headers(&self, result: &mut HttpResponse, state: &State) {
        let headers = result.headers_mut();
        headers.insert("upload-offset", self.offset.to_string().parse().unwrap());
        headers.insert("upload-length", self.length.to_string().parse().unwrap());
        if let Some(expires) = state.expires {
            headers.insert(
                "upload-expires",
                httpdate::fmt_http_date(expires).parse().unwrap(),
            );
        }
        if !self.metadata.is_empty() {
            headers.insert("upload-metadata", self.metadata.parse().unwrap());
        }
        if let Some(digest) = &self.digest {
            headers.insert("x-fsc-sha256", digest.parse().unwrap());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn metadata_rejects_duplicate_and_invalid_values() {
        assert!(parse_metadata("path YQ==,path Yg==").is_err());
        assert!(parse_metadata("path !!!").is_err());
        assert_eq!(parse_metadata("path YQ==,empty").unwrap()["path"], b"a");
    }
    #[tokio::test]
    async fn recovery_uses_disk_offset_and_publishes_only_on_completion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let digest = hex::encode(Sha256::digest(b"abcdef"));
        let mut upload = Upload::new(path.clone(), 6, String::new(), Some(digest))
            .await
            .unwrap();
        upload.file.write_all(b"abc").await.unwrap();
        upload.recover().await.unwrap();
        assert_eq!(upload.offset, 3);
        assert!(!path.exists());
        upload.file.write_all(b"def").await.unwrap();
        upload.recover().await.unwrap();
        assert_eq!(upload.offset, 6);
        upload.finish().await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"abcdef");
    }
}
