use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};
use url::Url;

pub const VERSION: u16 = 1;
pub const CHUNK: usize = 256 * 1024;
pub const MAX_MESSAGE: usize = CHUNK + 9;
pub const STDOUT: u8 = 2;
pub const STDERR: u8 = 3;
pub const DOWNLOAD: u8 = 4;
pub const QUEUE: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Wss,
    Tls,
    Tcp,
    Udp,
}

impl std::fmt::Display for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Wss => "wss",
            Self::Tls => "tls",
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        })
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Exec {
        id: u64,
        command: String,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default = "default_timeout")]
        timeout_secs: u64,
    },
    Cancel {
        id: u64,
    },
    Download {
        id: u64,
        path: String,
    },
}

fn default_timeout() -> u64 {
    300
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Hello {
        version: u16,
        ttl_remaining_secs: Option<u64>,
        max_chunk: usize,
    },
    Started {
        id: u64,
    },
    Exit {
        id: u64,
        code: Option<i32>,
        reason: String,
    },
    Error {
        id: Option<u64>,
        message: String,
    },
    DownloadReady {
        id: u64,
        size: u64,
    },
    Downloaded {
        id: u64,
        size: u64,
        sha256: String,
    },
}

impl Request {
    pub fn id(&self) -> u64 {
        match self {
            Self::Exec { id, .. } | Self::Cancel { id } | Self::Download { id, .. } => *id,
        }
    }
}

pub fn json(value: &impl Serialize) -> Result<Message> {
    Ok(Message::Text(serde_json::to_string(value)?.into()))
}

pub fn binary(kind: u8, id: u64, data: &[u8]) -> Message {
    let mut bytes = Vec::with_capacity(data.len() + 9);
    bytes.push(kind);
    bytes.extend_from_slice(&id.to_be_bytes());
    bytes.extend_from_slice(data);
    Message::Binary(bytes.into())
}

pub fn parse_binary(bytes: &[u8]) -> Result<(u8, u64, &[u8])> {
    ensure!(
        bytes.len() >= 9 && bytes.len() <= MAX_MESSAGE,
        "invalid binary frame length"
    );
    let id = u64::from_be_bytes(bytes[1..9].try_into()?);
    Ok((bytes[0], id, &bytes[9..]))
}

pub fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
        .write_buffer_size(CHUNK)
        .max_write_buffer_size(CHUNK * 4)
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

pub struct ConnectionLink {
    pub endpoint: String,
    pub token: String,
    pub transport: Transport,
}

impl ConnectionLink {
    pub fn check_plaintext(&self, allow_insecure: bool) -> Result<()> {
        let url = Url::parse(&self.endpoint)?;
        let loopback = url.host_str().is_some_and(|host| {
            host.trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
        });
        ensure!(
            self.transport != Transport::Tcp || loopback || allow_insecure,
            "public plaintext TCP requires --allow-insecure; use tls for encrypted TCP"
        );
        Ok(())
    }

    pub fn http_endpoint(&self) -> Result<Url> {
        let (scheme, rest) = self
            .endpoint
            .split_once("://")
            .context("invalid endpoint")?;
        let scheme = if scheme == "tcp" || scheme == "ws" {
            "http"
        } else {
            "https"
        };
        Ok(Url::parse(&format!("{scheme}://{rest}"))?)
    }
}

pub fn parse_link(raw: &str) -> Result<ConnectionLink> {
    // Do not attach parser errors: they may contain the secret link.
    let link = Url::parse(raw.trim()).map_err(|_| anyhow::anyhow!("invalid connection link"))?;
    ensure!(link.scheme() == "fsc", "expected fsc:// connection link");
    ensure!(
        link.username().is_empty() && link.password().is_none() && link.fragment().is_none(),
        "invalid link authority or fragment"
    );
    let segments: Vec<_> = link
        .path_segments()
        .context("missing runner path")?
        .collect();
    ensure!(
        segments.len() == 2 && valid_name(segments[0]),
        "invalid runner path"
    );
    ensure!(
        segments[1].len() == 64 && segments[1].bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid connection token"
    );
    let host = link.host_str().context("missing connection host")?;
    let query: Vec<_> = link.query_pairs().collect();
    let (transport, scheme) = match query.as_slice() {
        [] => (Transport::Wss, "wss"),
        [(key, value)] if key == "transport" && value == "wss" => (Transport::Wss, "wss"),
        [(key, value)] if key == "transport" && value == "ws" => (Transport::Wss, "ws"),
        [(key, value)] if key == "transport" && value == "tls" => (Transport::Tls, "tls"),
        [(key, value)] if key == "transport" && value == "tcp" => (Transport::Tcp, "tcp"),
        [(key, value)] if key == "transport" && value == "udp" => (Transport::Udp, "quic"),
        _ => bail!("unsupported link options"),
    };
    let host_ip = host.trim_matches(['[', ']']).parse::<IpAddr>();
    ensure!(
        scheme != "ws" || host_ip.is_ok_and(|ip| ip.is_loopback()),
        "plaintext connections require a literal loopback IP"
    );
    let authority = &link[url::Position::BeforeHost..url::Position::AfterPort];
    let endpoint = format!("{scheme}://{authority}/v1/{}", segments[0]);
    Ok(ConnectionLink {
        endpoint,
        token: segments[1].to_owned(),
        transport,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn link_routes_public_domain_without_internal_port() {
        let link = parse_link(&format!(
            "fsc://runner.example.com/deply_runner/{}",
            "ab".repeat(32)
        ))
        .unwrap();
        assert_eq!(link.endpoint, "wss://runner.example.com/v1/deply_runner");
        assert!(!link.endpoint.contains(&link.token));
    }
    #[test]
    fn plaintext_is_loopback_only_and_ipv6_works() {
        let token = "ab".repeat(32);
        assert!(parse_link(&format!("fsc://example.com/a/{token}?transport=ws")).is_err());
        assert!(parse_link(&format!("fsc://127.0.0.1:30653/a/{token}?transport=ws")).is_ok());
        assert_eq!(
            parse_link(&format!("fsc://[::1]:30653/a/{token}"))
                .unwrap()
                .endpoint,
            "wss://[::1]:30653/v1/a"
        );
        assert!(parse_link(&format!("fsc://a/b/{token}?unknown=yes")).is_err());
    }
    #[test]
    fn binary_roundtrip_and_bounds() {
        let Message::Binary(frame) = binary(STDOUT, 17, b"hello") else {
            panic!()
        };
        assert_eq!(parse_binary(&frame).unwrap(), (STDOUT, 17, &b"hello"[..]));
        assert!(parse_binary(&[0; 8]).is_err());
        assert!(parse_binary(&vec![0; MAX_MESSAGE + 1]).is_err());
    }
}
