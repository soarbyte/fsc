use crate::{Connect, protocol};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Client, Response, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
};
use url::Url;

const PATCH_SIZE: usize = 4 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
struct Resume {
    url: String,
    source: PathBuf,
    destination: String,
    size: u64,
    sha256: String,
}

pub async fn run(args: &Connect) -> Result<()> {
    let raw = match (&args.link, &args.link_file) {
        (Some(link), _) => link.clone(),
        (_, Some(file)) => tokio::fs::read_to_string(file).await?,
        _ => bail!("connection link required"),
    };
    let link = protocol::parse_link(&raw)?;
    link.check_plaintext(args.allow_insecure)?;
    let mut endpoint = link.http_endpoint()?;
    let runner = endpoint
        .path()
        .strip_prefix("/v1/")
        .context("invalid runner endpoint")?
        .to_owned();
    endpoint.set_path(&format!("/tus/{runner}"));
    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none());
    if let Some(path) = &args.ca_cert {
        for certificate in reqwest::Certificate::from_pem_bundle(&tokio::fs::read(path).await?)? {
            builder = builder.add_root_certificate(certificate);
        }
    }
    let client = builder.build()?;
    let source = tokio::fs::canonicalize(args.upload.as_ref().context("missing --upload")?).await?;
    let destination = args.to.as_ref().context("missing --to")?;
    let mut file = File::open(&source).await?;
    ensure!(
        file.metadata().await?.is_file(),
        "upload source must be a regular file"
    );
    let size = file.metadata().await?.len();
    let digest = hash_file(&mut file).await?;
    ensure!(
        file.metadata().await?.len() == size,
        "upload source changed while hashing"
    );
    let state_path = args.resume_state.clone().unwrap_or_else(|| {
        let mut path = source.as_os_str().to_os_string();
        path.push(".fsc-resume.json");
        PathBuf::from(path)
    });
    let resume = if tokio::fs::try_exists(&state_path).await? {
        let state: Resume = serde_json::from_slice(&tokio::fs::read(&state_path).await?)
            .context("invalid resume state")?;
        ensure!(
            state.source == source
                && state.destination == *destination
                && state.size == size
                && state.sha256 == digest,
            "resume state belongs to a different file or destination"
        );
        let url = Url::parse(&state.url)?;
        ensure!(
            url.origin() == endpoint.origin()
                && url.path().starts_with(&format!("{}/", endpoint.path()))
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none(),
            "resume URL does not belong to this runner"
        );
        state
    } else {
        let response = client
            .post(endpoint.clone())
            .bearer_auth(&link.token)
            .header("Tus-Resumable", "1.0.0")
            .header("Upload-Length", size)
            .header(
                "Upload-Metadata",
                format!(
                    "path {},sha256 {}",
                    STANDARD.encode(destination),
                    STANDARD.encode(&digest)
                ),
            )
            .body(Vec::new())
            .send()
            .await
            .context("tus creation failed")?;
        ensure!(
            response.status() == StatusCode::CREATED,
            "tus creation returned {}",
            response.status()
        );
        check_version(&response)?;
        let location = response
            .headers()
            .get("location")
            .context("missing tus Location")?
            .to_str()?;
        let url = endpoint.join(location)?;
        ensure!(
            url.origin() == endpoint.origin()
                && url.path().starts_with(&format!("{}/", endpoint.path()))
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "unsafe tus Location"
        );
        let state = Resume {
            url: url.to_string(),
            source,
            destination: destination.clone(),
            size,
            sha256: digest.clone(),
        };
        save(&state_path, &state).await?;
        state
    };
    let mut failures = 0u8;
    loop {
        let attempt: Result<bool> = async {
            let response = client.head(&resume.url).bearer_auth(&link.token).header("Tus-Resumable", "1.0.0").send().await?;
            if response.status() == StatusCode::CONFLICT {
                tokio::time::sleep(Duration::from_millis(100)).await;
                return Ok(false);
            }
            transient_or_success(&response)?;
            check_version(&response)?;
            let mut offset = numeric_header(&response, "upload-offset")?;
            ensure!(numeric_header(&response, "upload-length")? == size && offset <= size, "invalid tus upload length/offset");
            crate::client::print_json(&serde_json::json!({"event": "upload_resumed", "offset": offset, "size": size})).await?;
            if offset == size {
                ensure!(response.headers().get("x-fsc-sha256").and_then(|h| h.to_str().ok()) == Some(digest.as_str()), "missing or mismatched completed upload digest");
                return Ok(true);
            }
            file.seek(std::io::SeekFrom::Start(offset)).await?;
            let mut buffer = vec![0; PATCH_SIZE];
            while offset < size {
                let n = usize::try_from((size - offset).min(PATCH_SIZE as u64))?;
                file.read_exact(&mut buffer[..n]).await.context("upload source changed")?;
                let response = client.patch(&resume.url).bearer_auth(&link.token)
                    .header("Tus-Resumable", "1.0.0").header("Upload-Offset", offset)
                    .header("Content-Type", "application/offset+octet-stream")
                    .body(buffer[..n].to_vec()).send().await?;
                transient_or_success(&response)?;
                ensure!(response.status() == StatusCode::NO_CONTENT, "unexpected tus PATCH response");
                check_version(&response)?;
                ensure!(numeric_header(&response, "upload-offset")? == offset + n as u64, "invalid tus PATCH offset");
                offset += n as u64;
                failures = 0;
                crate::client::print_json(&serde_json::json!({"event": "upload_progress", "offset": offset, "size": size})).await?;
            }
            // HEAD also resolves a lost final PATCH response and verifies the receipt.
            Ok(false)
        }.await;
        match attempt {
            Ok(true) => break,
            Ok(false) => continue,
            Err(error) => {
                failures += 1;
                if failures >= 8 || error.downcast_ref::<Fatal>().is_some() {
                    bail!(
                        "upload interrupted: {error}; resume with the same command and state file {}",
                        state_path.display()
                    );
                }
                eprintln!("upload connection interrupted; retry {failures}/8");
                tokio::time::sleep(Duration::from_secs(u64::from(failures).min(5))).await;
            }
        }
    }
    tokio::fs::remove_file(&state_path).await?;
    crate::client::print_json(
        &serde_json::json!({"event": "uploaded", "size": size, "sha256": digest}),
    )
    .await
}

#[derive(Debug)]
struct Fatal(StatusCode);
impl std::fmt::Display for Fatal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "tus returned {}", self.0)
    }
}
impl std::error::Error for Fatal {}

fn transient_or_success(response: &Response) -> Result<()> {
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    if status == StatusCode::CONFLICT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
    {
        bail!("temporary tus error: {status}");
    }
    Err(Fatal(status).into())
}

fn check_version(response: &Response) -> Result<()> {
    ensure!(
        response
            .headers()
            .get("tus-resumable")
            .is_some_and(|v| v == "1.0.0"),
        "unsupported tus version"
    );
    Ok(())
}

fn numeric_header(response: &Response, name: &str) -> Result<u64> {
    Ok(response
        .headers()
        .get(name)
        .with_context(|| format!("missing {name}"))?
        .to_str()?
        .parse()?)
}

async fn hash_file(file: &mut File) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; protocol::CHUNK];
    loop {
        let n = file.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(hex::encode(hash.finalize()))
}

async fn save(path: &Path, state: &Resume) -> Result<()> {
    let path = path.to_path_buf();
    let bytes = serde_json::to_vec(state)?;
    tokio::task::spawn_blocking(move || -> Result<()> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut temp = tempfile::NamedTempFile::with_prefix_in(".fsc-resume-", parent)?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(path)?;
        Ok(())
    })
    .await?
}
