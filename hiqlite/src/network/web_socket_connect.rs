use crate::network::handshake::HandshakeSecret;
use crate::network::tcp_socket::configure_tcp_stream;
use crate::{Error, NodeId, tls};
use axum::http::Request;
use axum::http::header::{CONNECTION, UPGRADE};
use bytes::Bytes;
use fastwebsockets::{Frame, WebSocket};
use http_body_util::Empty;
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tracing::{debug, warn};

struct SpawnExecutor;

impl<Fut> hyper::rt::Executor<Fut> for SpawnExecutor
where
    Fut: Future + Send + 'static,
    Fut::Output: Send + 'static,
{
    fn execute(&self, fut: Fut) {
        tokio::task::spawn(fut);
    }
}

pub async fn try_connect(
    node_id: NodeId,
    addr: &str,
    path: &str,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    secret: &[u8],
) -> Result<WebSocket<TokioIo<Upgraded>>, Error> {
    tokio::time::timeout(
        Duration::from_secs(5),
        try_connect_stream(node_id, addr, path, tls_config, secret),
    )
    .await
    .map_err(|_| {
        Error::Connect("Could not open WebSocket stream after timeout of 5 seconds".to_string())
    })?
}

async fn try_connect_stream(
    node_id: NodeId,
    addr: &str,
    path: &str,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    secret: &[u8],
) -> Result<WebSocket<TokioIo<Upgraded>>, Error> {
    let scheme = if tls_config.is_some() {
        "https"
    } else {
        "http"
    };
    let uri = format!("{scheme}://{addr}{path}");
    debug!("Trying to connect to: {uri}");

    let req = Request::builder()
        .method("GET")
        .uri(&uri)
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "upgrade")
        .header(
            "Sec-WebSocket-Key",
            fastwebsockets::handshake::generate_key(),
        )
        .header("Sec-WebSocket-Version", "13")
        .body(Empty::<Bytes>::new())
        .map_err(|err| {
            debug!("Error connecting to {uri}: {err:?}");
            Error::Connect(err.to_string())
        })?;

    debug!("Opening TcpStream to: {addr}");
    let mut stream = TcpStream::connect(addr)
        .await
        .map_err(|err| Error::Connect(err.to_string()))?;

    configure_tcp_stream(&mut stream);

    let (mut ws, _) = if let Some(config) = tls_config {
        let (addr, _) = addr.split_once(':').unwrap_or((addr, ""));
        let stream = tls::into_tls_stream(addr, stream, config).await?;
        fastwebsockets::handshake::client(&SpawnExecutor, req, stream).await
    } else {
        fastwebsockets::handshake::client(&SpawnExecutor, req, stream).await
    }
    .map_err(|err| {
        debug!("Error opening WebSocket stream: {err:?}");
        Error::Connect(err.to_string())
    })?;
    ws.set_auto_close(true);
    debug!("WebSocket connection established");

    if let Err(err) = HandshakeSecret::client(&mut ws, secret, node_id).await {
        // Two nodes whose secret does not match can never form a cluster, so this is worth a line
        // that survives the quiet default.
        warn!("API WebSocket handshake to {addr} was refused: {err:?}");
        let _ = ws
            .write_frame(Frame::close(1000, b"Invalid Handshake"))
            .await;
        Err(Error::Connect(format!(
            "Error during API WebSocket handshake to {addr}: {err}"
        )))
    } else {
        debug!("WebSocket stream connected to: {addr}");
        Ok(ws)
    }
}
