use crate::{
    protocol::{self, ConnectionLink, Transport},
    runner::{self, State},
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use hyper::body::Bytes;
use serde::{Deserialize, Serialize};
use std::{
    io,
    net::SocketAddr,
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::TcpStream,
    sync::OwnedSemaphorePermit,
};
use tokio_tungstenite::{
    WebSocketStream, connect_async_tls_with_config,
    tungstenite::{Message, client::IntoClientRequest, http::HeaderValue},
};
use tokio_util::codec::LengthDelimitedCodec;
use url::Url;

pub trait Socket:
    Stream<Item = Result<Message>> + Sink<Message, Error = anyhow::Error> + Unpin + Send
{
}
impl<T> Socket for T where
    T: Stream<Item = Result<Message>> + Sink<Message, Error = anyhow::Error> + Unpin + Send
{
}
pub type Connection = Box<dyn Socket>;
pub const MAGIC: &[u8; 4] = b"FSC1";

pub fn websocket<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    ws: WebSocketStream<S>,
) -> Connection {
    Box::new(
        ws.sink_map_err(anyhow::Error::from)
            .map(|item| item.map_err(anyhow::Error::from)),
    )
}

fn framed<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(stream: S) -> Connection {
    let codec = LengthDelimitedCodec::builder()
        .length_field_length(4)
        .max_frame_length(protocol::MAX_MESSAGE + 1)
        .new_framed(stream);
    let socket = SinkExt::<Bytes>::sink_map_err(codec, anyhow::Error::from)
        .with(|message: Message| std::future::ready(encode(message)))
        .map(|item| {
            item.map_err(anyhow::Error::from)
                .and_then(|frame| decode(&frame))
        });
    Box::new(socket)
}

fn encode(message: Message) -> Result<Bytes> {
    let (kind, data): (u8, Bytes) = match message {
        Message::Text(text) => (0, text.as_bytes().to_vec().into()),
        Message::Binary(data) => (1, data),
        Message::Ping(data) => (2, data),
        Message::Pong(data) => (3, data),
        Message::Close(_) => (4, Bytes::new()),
        _ => bail!("unsupported frame"),
    };
    ensure!(data.len() <= protocol::MAX_MESSAGE, "frame too large");
    let mut frame = Vec::with_capacity(data.len() + 1);
    frame.push(kind);
    frame.extend_from_slice(&data);
    Ok(frame.into())
}

fn decode(frame: &[u8]) -> Result<Message> {
    let (&kind, data) = frame.split_first().context("empty frame")?;
    ensure!(data.len() <= protocol::MAX_MESSAGE, "frame too large");
    Ok(match kind {
        0 => Message::Text(std::str::from_utf8(data)?.to_owned().into()),
        1 => Message::Binary(data.to_vec().into()),
        2 if data.len() <= 125 => Message::Ping(data.to_vec().into()),
        3 if data.len() <= 125 => Message::Pong(data.to_vec().into()),
        4 if data.is_empty() => Message::Close(None),
        _ => bail!("invalid frame kind or payload"),
    })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Auth {
    version: u16,
    runner: String,
    token: String,
}

pub async fn authorize<S>(
    stream: S,
    state: Arc<State>,
    _permit: Arc<OwnedSemaphorePermit>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut socket = framed(stream);
    let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await?
        .context("missing authentication")??;
    let Message::Text(text) = message else {
        bail!("authentication required")
    };
    ensure!(text.len() <= 1024, "authentication too large");
    let auth: Auth =
        serde_json::from_str(&text).map_err(|_| anyhow::anyhow!("invalid authentication"))?;
    ensure!(
        auth.version == protocol::VERSION
            && auth.runner == state.name
            && bool::from(auth.token.as_bytes().ct_eq(state.token.as_bytes())),
        "unauthorized"
    );
    ensure!(
        state
            .deadline
            .is_none_or(|d| tokio::time::Instant::now() < d)
            && !state.stop.is_cancelled(),
        "runner expired"
    );
    runner::session(socket, state).await
}

pub async fn connect(
    link: &ConnectionLink,
    ca: Option<&Path>,
    allow_insecure: bool,
) -> Result<Connection> {
    link.check_plaintext(allow_insecure)?;
    if link.transport == Transport::Wss {
        let mut request = link.endpoint.as_str().into_client_request()?;
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", link.token))?;
        authorization.set_sensitive(true);
        request.headers_mut().insert("authorization", authorization);
        let (ws, _) = connect_async_tls_with_config(
            request,
            Some(protocol::ws_config()),
            true,
            crate::tls::connector(ca)?,
        )
        .await?;
        return Ok(websocket(ws));
    }
    let endpoint = Url::parse(&link.endpoint)?;
    let host = endpoint
        .host_str()
        .context("missing host")?
        .trim_matches(['[', ']']);
    let port = endpoint
        .port()
        .unwrap_or(if link.transport == Transport::Tcp {
            80
        } else {
            443
        });
    let runner = endpoint
        .path()
        .strip_prefix("/v1/")
        .context("missing runner name")?;
    let mut socket = if link.transport == Transport::Udp {
        let address = tokio::net::lookup_host((host, port))
            .await?
            .next()
            .context("host resolved to no addresses")?;
        let bind = if address.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        }
        .parse()?;
        let mut endpoint = quinn::Endpoint::client(bind)?;
        let mut config = crate::tls::client_config(ca)?;
        config.alpn_protocols = vec![b"fsc/1".to_vec()];
        let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(config)?;
        let mut client = quinn::ClientConfig::new(Arc::new(crypto));
        client.transport_config(quic_transport());
        endpoint.set_default_client_config(client);
        let connection = endpoint.connect(address, host)?.await?;
        let (send, recv) = connection.open_bi().await?;
        let mut stream = QuicStream {
            send,
            recv,
            _connection: connection,
            _endpoint: Some(endpoint),
        };
        stream.write_all(MAGIC).await?;
        framed(stream)
    } else {
        let tcp = TcpStream::connect((host, port)).await?;
        tcp.set_nodelay(true)?;
        if link.transport == Transport::Tls {
            let connector =
                tokio_rustls::TlsConnector::from(Arc::new(crate::tls::client_config(ca)?));
            let name = rustls::pki_types::ServerName::try_from(host.to_owned())?;
            let mut stream = connector.connect(name, tcp).await?;
            stream.write_all(MAGIC).await?;
            framed(stream)
        } else {
            let mut stream = tcp;
            stream.write_all(MAGIC).await?;
            framed(stream)
        }
    };
    socket
        .send(protocol::json(&Auth {
            version: protocol::VERSION,
            runner: runner.to_owned(),
            token: link.token.clone(),
        })?)
        .await?;
    Ok(socket)
}

fn quic_transport() -> Arc<quinn::TransportConfig> {
    let mut transport = quinn::TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(1u8.into())
        .max_concurrent_uni_streams(0u8.into())
        .max_idle_timeout(Some(Duration::from_secs(60).try_into().unwrap()))
        .keep_alive_interval(Some(Duration::from_secs(15)));
    Arc::new(transport)
}

pub fn quic_server(address: SocketAddr, cert: &Path, key: &Path) -> Result<quinn::Endpoint> {
    let mut config = crate::tls::server_config(cert, key)?;
    config.alpn_protocols = vec![b"fsc/1".to_vec()];
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(config)?;
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    server.transport_config(quic_transport());
    Ok(quinn::Endpoint::server(server, address)?)
}

pub async fn accept_quic(
    incoming: quinn::Incoming,
    state: Arc<State>,
    permit: OwnedSemaphorePermit,
) -> Result<()> {
    let connection = tokio::time::timeout(Duration::from_secs(5), incoming).await??;
    let (send, recv) =
        tokio::time::timeout(Duration::from_secs(5), connection.accept_bi()).await??;
    let mut stream = QuicStream {
        send,
        recv,
        _connection: connection,
        _endpoint: None,
    };
    let mut magic = [0; 4];
    tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut magic)).await??;
    ensure!(&magic == MAGIC, "invalid FSC preface");
    authorize(stream, state, Arc::new(permit)).await
}

struct QuicStream {
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    _connection: quinn::Connection,
    _endpoint: Option<quinn::Endpoint>,
}

impl AsyncRead for QuicStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.recv), cx, buf)
    }
}
impl AsyncWrite for QuicStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.send), cx, data)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.send), cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.send), cx)
    }
}

pub struct Prefixed<S> {
    pub prefix: std::io::Cursor<[u8; 4]>,
    pub inner: S,
}
impl<S: AsyncRead + Unpin> AsyncRead for Prefixed<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.prefix.position() < 4 {
            AsyncRead::poll_read(Pin::new(&mut self.prefix), cx, buf)
        } else {
            AsyncRead::poll_read(Pin::new(&mut self.inner), cx, buf)
        }
    }
}
impl<S: AsyncWrite + Unpin> AsyncWrite for Prefixed<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frame_validation() {
        assert!(decode(&[]).is_err());
        assert!(decode(&[255]).is_err());
        assert!(decode(&[0, 255]).is_err());
        let Message::Text(text) = decode(&encode(Message::Text("hi".into())).unwrap()).unwrap()
        else {
            panic!()
        };
        assert_eq!(text, "hi");
    }
}
