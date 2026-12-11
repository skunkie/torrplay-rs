// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! A file-scoped relay keeps remote service credentials out of TorrPlayer.

use std::convert::Infallible;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use futures_util::TryStreamExt as _;
use http_body_util::{BodyExt as _, Empty, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use reqwest::{Client, Url};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

type Body = UnsyncBoxBody<Bytes, reqwest::Error>;

pub(crate) struct RemoteMedia {
    url: Url,
    task: tokio::task::JoinHandle<()>,
}

impl RemoteMedia {
    pub(crate) fn start(
        upstream: Url,
        client: Client,
        credential: Option<String>,
        approval: super::ApprovalLease,
    ) -> Result<Self> {
        approval.check()?;
        let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)?;
        #[cfg(windows)]
        crate::service_playback::exclusive_address(&socket)?;
        socket.bind(&std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into())?;
        socket.listen(8)?;
        socket.set_nonblocking(true)?;
        let listener = TcpListener::from_std(socket.into())?;
        let host = listener.local_addr()?.to_string();
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|error| anyhow::anyhow!("{error}"))?;
        let path = format!("/media/{:032x}", u128::from_ne_bytes(nonce));
        let url = Url::parse(&format!("http://{host}{path}"))?;
        let relay = Arc::new(Relay {
            upstream,
            client,
            credential,
            host,
            path,
            approval: approval.clone(),
        });
        let task = tokio::spawn(async move {
            tokio::select! {
                biased;
                () = approval.revoked() => {},
                () = serve(listener, relay) => {},
            }
        });
        Ok(Self { url, task })
    }

    pub(crate) fn url(&self) -> &Url {
        &self.url
    }
}

impl Drop for RemoteMedia {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Relay {
    upstream: Url,
    client: Client,
    credential: Option<String>,
    host: String,
    path: String,
    approval: super::ApprovalLease,
}

const REQUEST_HEADERS: &[header::HeaderName] = &[
    header::RANGE,
    header::IF_RANGE,
    header::IF_MATCH,
    header::IF_NONE_MATCH,
    header::IF_MODIFIED_SINCE,
    header::IF_UNMODIFIED_SINCE,
];
const RESPONSE_HEADERS: &[header::HeaderName] = &[
    header::ACCEPT_RANGES,
    header::CONTENT_LENGTH,
    header::CONTENT_RANGE,
    header::CONTENT_TYPE,
    header::CONTENT_ENCODING,
    header::ETAG,
    header::LAST_MODIFIED,
];

impl Relay {
    async fn forward(&self, request: Request<Incoming>) -> Result<Response<Body>> {
        let headers = request.headers();
        ensure!(
            matches!(*request.method(), Method::GET | Method::HEAD)
                && request.uri().scheme().is_none()
                && request.uri().authority().is_none()
                && request
                    .uri()
                    .path_and_query()
                    .is_some_and(|path| path.as_str() == self.path)
                && headers
                    .get(header::HOST)
                    .is_some_and(|host| host == self.host.as_str()),
            "unknown media request"
        );
        let mut upstream = self
            .client
            .request(request.method().clone(), self.upstream.clone());
        if let Some(token) = &self.credential {
            upstream = upstream.bearer_auth(token);
        }
        for header in REQUEST_HEADERS {
            for value in headers.get_all(header) {
                upstream = upstream.header(header, value);
            }
        }
        self.approval.check()?;
        let response = upstream.send().await?;
        ensure!(
            matches!(
                response.status(),
                StatusCode::OK
                    | StatusCode::PARTIAL_CONTENT
                    | StatusCode::NOT_MODIFIED
                    | StatusCode::RANGE_NOT_SATISFIABLE
                    | StatusCode::PRECONDITION_FAILED
            ),
            "media service rejected the request"
        );
        let mut outgoing = Response::builder().status(response.status());
        for name in RESPONSE_HEADERS {
            for value in response.headers().get_all(name) {
                outgoing = outgoing.header(name, value);
            }
        }
        let body = StreamBody::new(response.bytes_stream().map_ok(Frame::data)).boxed_unsync();
        Ok(outgoing.body(body)?)
    }
}

async fn serve(listener: TcpListener, relay: Arc<Relay>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = connections.join_next(), if !connections.is_empty() => {}
            socket = listener.accept(), if connections.len() < 8 => {
                let Ok((socket, _)) = socket else {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let relay = relay.clone();
                connections.spawn(async move {
                    let service = hyper::service::service_fn(move |request| {
                        let relay = relay.clone();
                        async move {
                            Ok::<_, Infallible>(relay.forward(request).await.unwrap_or_else(|_| {
                                let mut response = Response::new(Empty::new().map_err(|never| match never {}).boxed_unsync());
                                *response.status_mut() = StatusCode::BAD_GATEWAY;
                                response
                            }))
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(5))
                        .max_buf_size(32 * 1024)
                        .serve_connection(TokioIo::new(socket), service)
                        .await;
                });
            }
        }
    }
}
