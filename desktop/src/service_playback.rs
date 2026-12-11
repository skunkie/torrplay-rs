// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! A private loopback relay for native playback from the local service client.
//! Verify each upstream TCP connection before Hyper can send a request or its
//! credentials on that socket.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Context as _, Result};
use http_body_util::{BodyExt as _, Empty, combinators::UnsyncBoxBody};
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::http::uri::PathAndQuery;
use hyper::{Method, Request, Response, StatusCode, Uri, service::service_fn};
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use reqwest::Url;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tower_service::Service;

const MAX_CONNECTIONS: usize = 32;
const MAX_MEDIA_URLS: usize = 16;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
type VerifyPeer = fn(SocketAddr, SocketAddr) -> Result<bool>;
type RelayBody = UnsyncBoxBody<Bytes, hyper::Error>;
type MediaUrls = Mutex<HashMap<String, PathAndQuery>>;

pub(crate) struct ServicePlayback {
    origin: Url,
    api_prefix: String,
    media: Arc<MediaUrls>,
    task: tauri::async_runtime::JoinHandle<()>,
}

pub(crate) struct MediaRegistration {
    key: String,
    media: Arc<MediaUrls>,
}

impl Drop for MediaRegistration {
    fn drop(&mut self) {
        if let Ok(mut media) = self.media.lock() {
            media.remove(&self.key);
        }
    }
}

impl ServicePlayback {
    pub fn start(upstream: SocketAddr, verify: VerifyPeer) -> Result<Self> {
        Self::start_relay(
            upstream,
            verify,
            #[cfg(target_os = "linux")]
            crate::owner::client_uid()?,
        )
    }

    fn start_relay(
        upstream: SocketAddr,
        verify: VerifyPeer,
        #[cfg(target_os = "linux")] client_uid: u32,
    ) -> Result<Self> {
        anyhow::ensure!(
            upstream.ip().is_loopback(),
            "the playback service must use loopback"
        );
        let listener = bind_loopback()?;
        let address = listener.local_addr()?;
        let origin = Url::parse(&format!("http://{address}"))?;
        let api_prefix = format!("/request/{}", nonce()?);
        let media = Arc::new(MediaUrls::default());
        let relay = Arc::new(Relay {
            #[cfg(target_os = "linux")]
            client_uid,
            authority: format!("{upstream}").parse()?,
            host: address.to_string(),
            api_prefix: api_prefix.clone(),
            media: media.clone(),
            client: Client::builder(TokioExecutor::new())
                .pool_timer(TokioTimer::new())
                .pool_max_idle_per_host(4)
                .build(VerifiedConnector { upstream, verify }),
        });
        let task = tauri::async_runtime::spawn(serve(listener, relay));
        Ok(Self {
            origin,
            api_prefix,
            media,
            task,
        })
    }

    pub fn api_url(&self, upstream: &Url) -> Url {
        let mut url = self.origin.clone();
        url.set_path(&format!("{}{}", self.api_prefix, upstream.path()));
        url.set_query(upstream.query());
        url
    }

    pub fn media_url(&self, upstream: &Url) -> Result<(Url, MediaRegistration)> {
        let key = nonce()?;
        let mut url = self.origin.clone();
        url.set_path(&format!("/media/{key}"));
        let path = match upstream.query() {
            Some(query) => format!("{}?{query}", upstream.path()),
            None => upstream.path().to_owned(),
        }
        .parse()?;
        let mut media = self
            .media
            .lock()
            .map_err(|_| anyhow::anyhow!("opening the playback URL table"))?;
        anyhow::ensure!(
            media.len() < MAX_MEDIA_URLS,
            "too many registered playback URLs"
        );
        media.insert(key.clone(), path);
        Ok((
            url,
            MediaRegistration {
                key,
                media: self.media.clone(),
            },
        ))
    }
}

impl Drop for ServicePlayback {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn nonce() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}

fn bind_loopback() -> io::Result<std::net::TcpListener> {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)?;
    #[cfg(windows)]
    exclusive_address(&socket)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into())?;
    socket.listen(MAX_CONNECTIONS as i32)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) fn exclusive_address(socket: &socket2::Socket) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket as _;
    use windows_sys::Win32::Networking::WinSock::{
        SO_EXCLUSIVEADDRUSE, SOCKET_ERROR, SOL_SOCKET, WSAGetLastError, setsockopt,
    };
    let enabled = 1i32;
    // The socket is live and the option reads one WinSock BOOL.
    let result = unsafe {
        setsockopt(
            socket.as_raw_socket() as _,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            (&raw const enabled).cast(),
            size_of::<i32>() as i32,
        )
    };
    if result == SOCKET_ERROR {
        // WinSock reports this thread's last socket error separately.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct VerifiedConnector {
    upstream: SocketAddr,
    verify: VerifyPeer,
}

impl Service<Uri> for VerifiedConnector {
    type Response = TokioIo<TcpStream>;
    type Error = anyhow::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: Uri) -> Self::Future {
        let Self { upstream, verify } = *self;
        Box::pin(async move {
            let socket = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(upstream))
                .await
                .context("connecting to the playback service timed out")??;
            let (peer, local) = (socket.peer_addr()?, socket.local_addr()?);
            anyhow::ensure!(
                tokio::task::spawn_blocking(move || verify(peer, local)).await??,
                "the TorrPlay service does not own the playback connection"
            );
            Ok(TokioIo::new(socket))
        })
    }
}

struct Relay {
    #[cfg(target_os = "linux")]
    client_uid: u32,
    authority: hyper::http::uri::Authority,
    host: String,
    api_prefix: String,
    media: Arc<MediaUrls>,
    client: Client<VerifiedConnector, Incoming>,
}

impl Relay {
    fn upstream_path(&self, request: &Request<Incoming>) -> Option<PathAndQuery> {
        let uri = request.uri();
        if uri.scheme().is_some()
            || uri.authority().is_some()
            || request.headers().get(header::HOST)?.to_str().ok()? != self.host
        {
            return None;
        }
        if let Some(path) = uri
            .path_and_query()?
            .as_str()
            .strip_prefix(&self.api_prefix)
            && path.starts_with("/api/v1/")
        {
            return path.parse().ok();
        }
        if !matches!(*request.method(), Method::GET | Method::HEAD) || uri.query().is_some() {
            return None;
        }
        let key = uri.path().strip_prefix("/media/")?;
        self.media.lock().ok()?.get(key).cloned()
    }

    async fn forward(
        &self,
        mut request: Request<Incoming>,
    ) -> Result<Response<RelayBody>, std::convert::Infallible> {
        let Some(path) = self.upstream_path(&request) else {
            return Ok(empty(StatusCode::NOT_FOUND));
        };
        let Ok(uri) = Uri::builder()
            .scheme("http")
            .authority(self.authority.clone())
            .path_and_query(path)
            .build()
        else {
            return Ok(empty(StatusCode::BAD_REQUEST));
        };
        *request.uri_mut() = uri;
        strip_hop_headers(request.headers_mut());
        if let Ok(host) = HeaderValue::from_str(self.authority.as_str()) {
            request.headers_mut().insert(header::HOST, host);
        }
        match self.client.request(request).await {
            Ok(response)
                if response.status().is_redirection()
                    && response.status() != StatusCode::NOT_MODIFIED =>
            {
                Ok(empty(StatusCode::BAD_GATEWAY))
            }
            Ok(mut response) => {
                strip_hop_headers(response.headers_mut());
                Ok(response.map(|body| body.boxed_unsync()))
            }
            Err(_) => Ok(empty(StatusCode::BAD_GATEWAY)),
        }
    }
}

fn empty(status: StatusCode) -> Response<RelayBody> {
    let mut response = Response::new(Empty::new().map_err(|never| match never {}).boxed_unsync());
    *response.status_mut() = status;
    response
}

fn strip_hop_headers(headers: &mut HeaderMap) {
    let named: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-connection",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

async fn serve(listener: std::net::TcpListener, relay: Arc<Relay>) {
    let listener = match TcpListener::from_std(listener) {
        Ok(listener) => listener,
        Err(error) => {
            tracing::warn!(%error, "could not start the service playback relay");
            return;
        }
    };
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = connections.join_next(), if !connections.is_empty() => {}
            client = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                match client {
                    Ok((socket, _peer)) => {
                        let relay = relay.clone();
                        connections.spawn(async move {
                            #[cfg(target_os = "linux")]
                            {
                                let Ok(local) = socket.local_addr() else { return };
                                let uid = relay.client_uid;
                                if !matches!(
                                    tokio::task::spawn_blocking(move || {
                                        crate::owner::client_connection(_peer, local, uid)
                                    }).await,
                                    Ok(Ok(true))
                                ) {
                                    return;
                                }
                            }
                            let _ = hyper::server::conn::http1::Builder::new()
                                .timer(TokioTimer::new())
                                .header_read_timeout(Duration::from_secs(5))
                                .max_buf_size(32 * 1024)
                                .serve_connection(TokioIo::new(socket), service_fn(move |request| {
                                    let relay = relay.clone();
                                    async move { relay.forward(request).await }
                                }))
                                .await;
                        });
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::Full;
    use tokio::io::AsyncReadExt as _;

    fn test_client() -> Result<reqwest::Client> {
        Ok(reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()?)
    }

    #[tokio::test]
    async fn a_rejected_peer_receives_no_http_bytes() -> Result<()> {
        let replacement = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = replacement.local_addr()?;
        let relay = ServicePlayback::start(address, |_, _| Ok(false))?;
        let original = Url::parse(&format!("http://{address}/api/v1/profiles"))?;
        let client = test_client()?;
        let call = async {
            client
                .get(relay.api_url(&original))
                .bearer_auth("test credential")
                .send()
                .await
        };
        let capture = async {
            let (mut socket, _) = replacement.accept().await?;
            let mut data = Vec::new();
            socket.read_to_end(&mut data).await?;
            Ok::<_, io::Error>(data)
        };
        let (reply, captured) = tokio::time::timeout(Duration::from_secs(6), async {
            tokio::join!(call, capture)
        })
        .await?;
        assert_eq!(reply?.status(), StatusCode::BAD_GATEWAY);
        assert!(
            captured?.is_empty(),
            "the rejected peer received request bytes"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_media_url_cannot_be_used_by_a_socket_owned_by_another_user() -> Result<()> {
        let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = upstream.local_addr()?;
        let other_uid = crate::owner::client_uid()?.wrapping_add(1);
        let relay = ServicePlayback::start_relay(address, |_, _| Ok(true), other_uid)?;
        let original = Url::parse(&format!("http://{address}/api/v1/torrents/example/content"))?;
        let (playback, _registration) = relay.media_url(&original)?;
        tokio::select! {
            reply = test_client()?.get(playback).header(header::RANGE, "bytes=2-4").send() => {
                let error = reply.err().context("the relay accepted a request from the wrong user")?;
                assert!(!error.is_timeout(), "the relay did not close the rejected connection");
            }
            connection = upstream.accept() => {
                panic!("the relay connected upstream for the wrong user: {connection:?}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_verified_peer_serves_ranges_without_putting_the_grant_in_the_player_url()
    -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        #[cfg(target_os = "linux")]
        let verify = crate::owner::trusted_connection;
        #[cfg(not(target_os = "linux"))]
        let verify: VerifyPeer = |peer, local| {
            Ok(peer.ip().is_loopback() && local.ip().is_loopback() && peer.port() != local.port())
        };
        let relay = ServicePlayback::start(address, verify)?;
        let original = Url::parse(&format!(
            "http://{address}/api/v1/torrents/example/content?token=service-grant"
        ))?;
        let (playback, active) = relay.media_url(&original)?;
        for _ in 0..(MAX_MEDIA_URLS + 1) {
            let (_url, _rejected_handoff) = relay.media_url(&original)?;
        }
        assert!(playback.query().is_none());
        #[cfg(windows)]
        let playlist = crate::player_choice::windows_playlist(playback.as_str())?;
        #[cfg(windows)]
        let playback = {
            use std::io::Read as _;
            use std::os::windows::fs::OpenOptionsExt as _;

            const FILE_SHARE_READ: u32 = 1;
            let mut content = String::new();
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(&playlist)?
                .read_to_string(&mut content)?;
            let mut lines = content.lines();
            assert_eq!(lines.next(), Some("#EXTM3U"));
            let player_url = Url::parse(lines.next().context("the playlist has no media URL")?)?;
            assert_eq!(player_url, playback);
            assert!(lines.next().is_none());
            player_url
        };
        let upstream = async move {
            let (socket, _) = listener.accept().await?;
            hyper::server::conn::http1::Builder::new()
                .serve_connection(
                    TokioIo::new(socket),
                    service_fn(|request: Request<Incoming>| async move {
                        assert_eq!(request.uri().query(), Some("token=service-grant"));
                        assert_eq!(request.headers()[header::RANGE], "bytes=2-4");
                        assert_eq!(request.headers()[header::HOST], address.to_string());
                        Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(header::CONTENT_RANGE, "bytes 2-4/6")
                            .header(header::CONTENT_LENGTH, "3")
                            .header(header::CONNECTION, "close")
                            .body(Full::new(Bytes::from_static(b"cde")))
                    }),
                )
                .await?;
            Ok::<_, anyhow::Error>(())
        };
        let client = test_client()?;
        let request = async {
            let response = client
                .get(playback.clone())
                .header(header::RANGE, "bytes=2-4")
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 2-4/6");
            assert_eq!(response.bytes().await?.as_ref(), b"cde");
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(6), async {
            tokio::try_join!(upstream, request)
        })
        .await??;
        drop(active);
        assert_eq!(
            client.get(playback).send().await?.status(),
            StatusCode::NOT_FOUND
        );
        Ok(())
    }
}
