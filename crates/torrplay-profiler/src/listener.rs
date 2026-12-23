// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::ffi::OsString;
use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, WWW_AUTHENTICATE};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use subtle::ConstantTimeEq;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tokio_util::task::task_tracker::TaskTrackerToken;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};

use crate::collector::{self, Tracker};
use crate::platform::{self, Mapping};

const TOKEN_FILE_VARIABLE: &str = "TORRPLAY_PROFILER_TOKEN_FILE";
const PORT_VARIABLE: &str = "TORRPLAY_PROFILER_PORT";
const PORT_DEFAULT: u16 = 8643;
const BUNDLE: &str = "/debug/pprof/bundle";
const ROUTE: &str = "/debug/pprof/heap";
const TOKEN_LENGTH: usize = 64;
const CONNECTION_LIMIT: usize = 16;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(1);
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

type Reply = Response<Full<Bytes>>;
type Capture = fn(
    &Tracker,
    &[Mapping],
    SystemTime,
    &AtomicBool,
    Instant,
) -> io::Result<crate::profile::HeapCapture>;
type Observe = fn(&[u64], bool, &AtomicBool, Instant) -> io::Result<NativeObservation>;

struct NativeObservation {
    mappings: Vec<Mapping>,
    memory: platform::Memory,
}

fn observe(
    addresses: &[u64],
    bundle: bool,
    cancelled: &AtomicBool,
    deadline: Instant,
) -> io::Result<NativeObservation> {
    collector::check_capture(cancelled, deadline)?;
    let mappings = platform::mappings(addresses, cancelled, deadline)?;
    collector::check_capture(cancelled, deadline)?;
    let memory = if bundle {
        platform::memory()
    } else {
        platform::Memory::default()
    };
    collector::check_capture(cancelled, deadline)?;
    Ok(NativeObservation { mappings, memory })
}

/// Application counters sampled together before native memory observation.
pub struct ApplicationSnapshot {
    pub cache: serde_json::Value,
    pub peer_tables: Option<serde_json::Value>,
}

pub type SnapshotProvider = Box<dyn Fn() -> Option<ApplicationSnapshot> + Send + Sync>;

struct Options {
    token: [u8; TOKEN_LENGTH],
    capture: Capture,
    observe: Observe,
    context: crate::report::Context,
    delivery_timeout: Duration,
}

struct State {
    options: Options,
    slot: Arc<Semaphore>,
    native_slot: Arc<Semaphore>,
    blocking_submission: Arc<Semaphore>,
    workers: TaskTracker,
}

impl State {
    fn new(options: Options) -> Self {
        Self {
            options,
            slot: Arc::new(Semaphore::new(1)),
            native_slot: Arc::new(Semaphore::new(1)),
            blocking_submission: Arc::new(Semaphore::new(1)),
            workers: TaskTracker::new(),
        }
    }
}

// The data is dropped before its permit, even when Tokio discards a
// completed result after its waiting connection has been canceled.
struct Report<T> {
    data: T,
    permit: Arc<OwnedSemaphorePermit>,
}

impl<T> Report<T> {
    fn try_map<U>(self, transform: impl FnOnce(T) -> io::Result<U>) -> io::Result<Report<U>> {
        let Self { data, permit } = self;
        let data = transform(data)?;
        Ok(Report { data, permit })
    }
}

struct WorkResult<T> {
    data: T,
    _tracked: Option<TaskTrackerToken>,
}

#[derive(Clone)]
struct Delivery {
    deadline: tokio::time::Instant,
    _permit: Arc<OwnedSemaphorePermit>,
}

struct CancelCapture(Arc<AtomicBool>);

impl Drop for CancelCapture {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// An independently bound diagnostics server owned by one TorrPlay run.
pub struct Listener {
    address: SocketAddr,
    stop: CancellationToken,
    task: JoinHandle<io::Result<()>>,
}

/// Startup inputs for the optional profiler.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    token_file: Option<OsString>,
    port: Option<OsString>,
}

impl Settings {
    pub fn from_environment() -> Self {
        Self::from_lookup(|name| std::env::var_os(name))
    }

    pub fn from_lookup(mut lookup: impl FnMut(&str) -> Option<OsString>) -> Self {
        Self {
            token_file: lookup(TOKEN_FILE_VARIABLE),
            port: lookup(PORT_VARIABLE),
        }
    }

    /// Starts sampling before the runtime and engine allocate.
    pub fn enable_startup_sampling(&self) {
        if self.token_file.is_some() {
            crate::enable();
        }
    }
}

impl Listener {
    /// Starts the loopback listener when a token file is configured.
    pub async fn from_settings(
        settings: Settings,
        stop: CancellationToken,
        run_id: String,
        version: &'static str,
        target: &'static str,
        application: SnapshotProvider,
    ) -> io::Result<Option<Self>> {
        let Settings { token_file, port } = settings;
        let Some(file) = token_file else {
            if port.is_some() {
                return Err(io::Error::other(
                    "profiler port requires a profiler token file",
                ));
            }
            return Ok(None);
        };
        let port = parse_port(port)?;
        let token = tokio::task::spawn_blocking(move || read_token(Path::new(&file)))
            .await
            .map_err(io::Error::other)??;
        crate::enable();
        let options = Options {
            token,
            capture: crate::profile::capture,
            observe,
            context: crate::report::Context {
                run_id,
                version,
                target,
                application,
            },
            delivery_timeout: DELIVERY_TIMEOUT,
        };
        Self::start(port, options, stop).await.map(Some)
    }

    async fn start(port: u16, options: Options, stop: CancellationToken) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        let address = listener.local_addr()?;
        let task = tokio::spawn(serve(listener, options, stop.clone()));
        Ok(Self {
            address,
            stop,
            task,
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub async fn close(mut self) -> io::Result<()> {
        self.stop.cancel();
        match tokio::time::timeout(SHUTDOWN_TIMEOUT, &mut self.task).await {
            Ok(result) => result.map_err(io::Error::other)?,
            Err(_) => {
                self.task.abort();
                Err(io::ErrorKind::TimedOut.into())
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

fn parse_port(value: Option<OsString>) -> io::Result<u16> {
    value.map_or(Ok(PORT_DEFAULT), |value| {
        value
            .to_str()
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| io::Error::other("invalid profiler port"))
    })
}

fn read_token(path: &Path) -> io::Result<[u8; TOKEN_LENGTH]> {
    let file = crate::platform::open_regular(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other("profiler token file must be private"));
        }
    }
    let mut bytes = Vec::with_capacity(TOKEN_LENGTH + 3);
    file.take((TOKEN_LENGTH + 3) as u64)
        .read_to_end(&mut bytes)?;
    let bytes = bytes
        .strip_suffix(b"\r\n")
        .or_else(|| bytes.strip_suffix(b"\n"))
        .unwrap_or(&bytes);
    if bytes.len() != TOKEN_LENGTH
        || !bytes
            .iter()
            .all(|&byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(io::Error::other(
            "profiler token must contain 64 lowercase hex digits",
        ));
    }
    let mut token = [0; TOKEN_LENGTH];
    token.copy_from_slice(bytes);
    Ok(token)
}

async fn serve(listener: TcpListener, options: Options, stop: CancellationToken) -> io::Result<()> {
    let state = Arc::new(State::new(options));
    let mut connections = JoinSet::new();
    let mut retry_at = tokio::time::Instant::now();
    let result = loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => break Ok(()),
            Some(result) = connections.join_next() => {
                if let Err(error) = result {
                    tracing::warn!(%error, "profiler connection task failed");
                }
            }
            accepted = async {
                tokio::time::sleep_until(retry_at).await;
                listener.accept().await
            } => {
                match accepted {
                    Ok((socket, _)) if connections.len() < CONNECTION_LIMIT => {
                        connections.spawn(connection(socket, Arc::clone(&state), stop.clone()));
                    }
                    Ok(_) => {}
                    Err(error) if recoverable_accept_error(&error) => {
                        tracing::debug!(%error, "profiler accept failed temporarily");
                        retry_at = tokio::time::Instant::now() + Duration::from_millis(100);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "profiler listener stopped");
                        break Err(error);
                    }
                }
            }
        }
    };
    stop.cancel();
    drop(listener);
    while let Some(result) = connections.join_next().await {
        if let Err(error) = result {
            tracing::warn!(%error, "profiler connection task failed during shutdown");
        }
    }
    state.workers.close();
    state.workers.wait().await;
    result
}

fn recoverable_accept_error(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::OutOfMemory
    ) {
        return true;
    }
    #[cfg(unix)]
    if matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    ) {
        return true;
    }
    #[cfg(windows)]
    if matches!(error.raw_os_error(), Some(10024 | 10055)) {
        // WSAEMFILE and WSAENOBUFS.
        return true;
    }
    false
}

async fn connection(socket: TcpStream, state: Arc<State>, stop: CancellationToken) {
    // Bound queued kernel bytes as well as the single in-process report.
    if let Err(error) = socket2::SockRef::from(&socket).set_send_buffer_size(16 * 1024) {
        tracing::debug!(%error, "could not configure the profiler socket");
        return;
    }
    deliver_http(socket, state, stop).await;
}

async fn deliver_http(
    socket: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    state: Arc<State>,
    stop: CancellationToken,
) {
    let cancel = CancelCapture(Arc::new(AtomicBool::new(false)));
    let (notify, mut delivery) = watch::channel(None::<Delivery>);
    let service = hyper::service::service_fn(|request| {
        let state = Arc::clone(&state);
        let cancelled = Arc::clone(&cancel.0);
        let notify = notify.clone();
        async move {
            Ok::<_, std::convert::Infallible>(respond(request, state, cancelled, notify).await)
        }
    });
    let mut http = hyper::server::conn::http1::Builder::new();
    http.keep_alive(false)
        .max_buf_size(8192)
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(5));
    let mut connection = std::pin::pin!(http.serve_connection(TokioIo::new(socket), service));
    tokio::select! {
        biased;
        () = stop.cancelled() => {}
        Ok(()) = delivery.changed() => {
            let deadline = delivery.borrow().as_ref().map(|delivery| delivery.deadline);
            if let Some(deadline) = deadline {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => {}
                    () = tokio::time::sleep_until(deadline) => {}
                    _ = connection.as_mut() => {}
                }
            }
        }
        _ = connection.as_mut() => {}
    }
    // The connection and its body are destroyed before the delivery channel
    // drops the permit. An encoder still running owns its own permit reference.
}

async fn respond(
    request: Request<Incoming>,
    state: Arc<State>,
    cancelled: Arc<AtomicBool>,
    notify: watch::Sender<Option<Delivery>>,
) -> Reply {
    let bundle = match request.uri().path() {
        ROUTE => false,
        BUNDLE => true,
        _ => return reply(StatusCode::NOT_FOUND, "Not found"),
    };
    if !authorized(&request, &state.options.token) {
        let mut response = reply(StatusCode::UNAUTHORIZED, "Profiler credential required");
        response.headers_mut().insert(
            WWW_AUTHENTICATE,
            hyper::header::HeaderValue::from_static("Bearer"),
        );
        return response;
    }
    if request.method() != Method::GET {
        let mut response = reply(StatusCode::METHOD_NOT_ALLOWED, "Use GET");
        response.headers_mut().insert(
            hyper::header::ALLOW,
            hyper::header::HeaderValue::from_static("GET"),
        );
        return response;
    }
    let Ok(permit) = Arc::clone(&state.slot).try_acquire_owned() else {
        return reply(StatusCode::SERVICE_UNAVAILABLE, "Profiler is busy");
    };
    let permit = Arc::new(permit);
    let deadline = Instant::now() + CAPTURE_TIMEOUT;
    let result = tokio::time::timeout_at(
        deadline.into(),
        capture_report(
            Arc::clone(&state),
            Arc::clone(&permit),
            Arc::clone(&cancelled),
            bundle,
            deadline,
        ),
    )
    .await;
    let Ok(result) = result else {
        cancelled.store(true, Ordering::Relaxed);
        return reply(
            StatusCode::SERVICE_UNAVAILABLE,
            "Profiler capture unavailable",
        );
    };
    let report = match result {
        Ok(Ok(result)) => result.data,
        Ok(Err(error))
            if matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) =>
        {
            return reply(
                StatusCode::SERVICE_UNAVAILABLE,
                "Profiler capture unavailable",
            );
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::WriteZero => {
            return reply(
                StatusCode::SERVICE_UNAVAILABLE,
                "Profiler report exceeded its limit",
            );
        }
        Ok(Err(error)) => {
            if let Some(limit) = error
                .get_ref()
                .and_then(|error| error.downcast_ref::<platform::MappingLimit>())
            {
                return reply(StatusCode::SERVICE_UNAVAILABLE, limit.to_string());
            }
            tracing::debug!(%error, "profiler capture failed");
            return reply(StatusCode::INTERNAL_SERVER_ERROR, "Profiler capture failed");
        }
        Err(error) => {
            tracing::warn!(%error, "profiler worker failed");
            return reply(StatusCode::INTERNAL_SERVER_ERROR, "Profiler capture failed");
        }
    };
    let _ = notify.send(Some(Delivery {
        deadline: tokio::time::Instant::now() + state.options.delivery_timeout,
        _permit: report.permit,
    }));
    let mut response = reply(StatusCode::OK, report.data);
    response.headers_mut().insert(
        CONTENT_TYPE,
        hyper::header::HeaderValue::from_static(if bundle {
            "application/zip"
        } else {
            "application/octet-stream"
        }),
    );
    response
}

async fn capture_report(
    state: Arc<State>,
    permit: Arc<OwnedSemaphorePermit>,
    cancelled: Arc<AtomicBool>,
    bundle: bool,
    deadline: Instant,
) -> Result<io::Result<WorkResult<Report<Vec<u8>>>>, tokio::task::JoinError> {
    let Ok(native_permit) = Arc::clone(&state.native_slot).try_acquire_owned() else {
        return Ok(Err(io::ErrorKind::WouldBlock.into()));
    };
    let preparation_cancelled = Arc::clone(&cancelled);
    let prepare_state = Arc::clone(&state);
    let prepare = run_blocking(
        &state.blocking_submission,
        Some(&state.workers),
        move || {
            collector::without_sampling(|| {
                collector::check_capture(&preparation_cancelled, deadline)?;
                // Keep the bounded tracker copy off the async connection stack.
                let snapshot = collector::snapshot()?;
                let captured = SystemTime::now();
                let application = bundle
                    .then(|| {
                        (prepare_state.options.context.application)()
                            .ok_or(io::ErrorKind::WouldBlock)
                    })
                    .transpose()?;
                let addresses = platform::sampled_addresses(&snapshot);
                Ok((
                    Report {
                        data: (snapshot, captured, application),
                        permit,
                    },
                    addresses,
                ))
            })
        },
    );
    let (prepared, addresses) = match prepare.await? {
        Ok(prepared) => prepared.data,
        Err(error) => return Ok(Err(error)),
    };
    let observe = state.options.observe;
    let native_cancelled = Arc::clone(&cancelled);
    // OS calls can block in the loader or kernel. This observation owns only
    // bounded addresses and its own permit. Dropping the async request never
    // leaves a report, a heap snapshot, or the capture slot on this worker.
    let native = run_blocking(&state.blocking_submission, None, move || {
        let _native_permit = native_permit;
        collector::without_sampling(|| observe(&addresses, bundle, &native_cancelled, deadline))
    });
    let NativeObservation { mappings, memory } = match native.await? {
        Ok(observation) => observation.data,
        Err(error) => return Ok(Err(error)),
    };
    if let Err(error) = collector::check_capture(&cancelled, deadline) {
        return Ok(Err(error));
    }
    let capture_state = Arc::clone(&state);
    let encoder = run_blocking(
        &state.blocking_submission,
        Some(&state.workers),
        move || {
            prepared.try_map(|(snapshot, captured, application)| {
                collector::without_sampling(|| {
                    let heap = (capture_state.options.capture)(
                        &snapshot, &mappings, captured, &cancelled, deadline,
                    )?;
                    if let Some(application) = application {
                        crate::report::bundle(
                            heap,
                            &capture_state.options.context,
                            application,
                            memory,
                            captured,
                            &cancelled,
                            deadline,
                        )
                    } else {
                        Ok(heap.bytes)
                    }
                })
            })
        },
    );
    encoder.await
}

/// Keeps work and its resources in the requesting future until the blocking
/// pool has a thread ready to receive it. A canceled queue entry retains
/// only the submission permit and empty channels until the pool removes it.
async fn run_blocking<F, T>(
    blocking_submission: &Arc<Semaphore>,
    tracker: Option<&TaskTracker>,
    work: F,
) -> Result<io::Result<WorkResult<T>>, tokio::task::JoinError>
where
    F: FnOnce() -> io::Result<T> + Send + 'static,
    T: Send + 'static,
{
    let Ok(queued) = Arc::clone(blocking_submission).try_acquire_owned() else {
        return Ok(Err(io::ErrorKind::WouldBlock.into()));
    };
    let (ready, waiting) = oneshot::channel();
    let (dispatch, receive) = oneshot::channel();
    let worker = AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
        drop(queued);
        ready
            .send(())
            .map_err(|()| io::Error::from(io::ErrorKind::Interrupted))?;
        let (work, tracked): (F, _) = receive
            .blocking_recv()
            .map_err(|_| io::Error::from(io::ErrorKind::Interrupted))?;
        work().map(|data| WorkResult {
            data,
            _tracked: tracked,
        })
    }));
    if waiting.await.is_ok() {
        let _ = dispatch.send((work, tracker.map(TaskTracker::token)));
    }
    worker.await
}

fn authorized(request: &Request<Incoming>, token: &[u8; TOKEN_LENGTH]) -> bool {
    let mut values = request.headers().get_all(AUTHORIZATION).iter();
    let Some(value) = values.next() else {
        return false;
    };
    let Some((scheme, credential)) = value.as_bytes().split_at_checked(6) else {
        return false;
    };
    let Some(mut credential) = credential.strip_prefix(b" ") else {
        return false;
    };
    while let Some(rest) = credential.strip_prefix(b" ") {
        credential = rest;
    }
    values.next().is_none()
        && scheme.eq_ignore_ascii_case(b"Bearer")
        && credential.len() == TOKEN_LENGTH
        && bool::from(credential.ct_eq(token))
}

fn reply(status: StatusCode, body: impl Into<Bytes>) -> Reply {
    let mut response = Response::new(Full::new(body.into()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CACHE_CONTROL,
        hyper::header::HeaderValue::from_static("no-store"),
    );
    response
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const REPORT: usize = crate::profile::GZIP_MAX_BYTES;
    const DELIVERY_BUFFER_BYTES: usize = 4096;

    #[tokio::test]
    async fn listener_requires_a_token_file_even_if_a_port_is_set() {
        let start = |settings| {
            Listener::from_settings(
                settings,
                CancellationToken::new(),
                "test-run".to_owned(),
                "test-build",
                "test-target",
                Box::new(|| None),
            )
        };
        assert!(matches!(start(Settings::default()).await, Ok(None)));
        let port_only = Settings::from_lookup(|name| (name == PORT_VARIABLE).then(|| "0".into()));
        assert!(start(port_only).await.is_err());
    }

    fn fake_capture(
        _: &Tracker,
        _: &[Mapping],
        _: SystemTime,
        _: &AtomicBool,
        _: Instant,
    ) -> io::Result<crate::profile::HeapCapture> {
        Ok(crate::profile::HeapCapture {
            bytes: vec![b'x'; REPORT],
            build_id: Some("test-id".to_owned()),
            live: 3,
            dropped: 7,
            possibly_truncated: 2,
        })
    }

    fn fake_observe(
        _: &[u64],
        _: bool,
        _: &AtomicBool,
        _: Instant,
    ) -> io::Result<NativeObservation> {
        Ok(NativeObservation {
            mappings: Vec::new(),
            memory: platform::Memory {
                os: serde_json::json!({}),
                ..Default::default()
            },
        })
    }

    async fn start(capture: Capture, delivery_timeout: Duration) -> Listener {
        start_with_snapshot(
            capture,
            delivery_timeout,
            Box::new(|| {
                Some(ApplicationSnapshot {
                    cache: serde_json::json!({"usage_bytes": 16384}),
                    peer_tables: Some(serde_json::json!({"rows": [[42, 99]]})),
                })
            }),
        )
        .await
    }

    async fn start_with_snapshot(
        capture: Capture,
        delivery_timeout: Duration,
        application: SnapshotProvider,
    ) -> Listener {
        start_with_observer(capture, delivery_timeout, application, fake_observe).await
    }

    async fn start_with_observer(
        capture: Capture,
        delivery_timeout: Duration,
        application: SnapshotProvider,
        observe: Observe,
    ) -> Listener {
        let options = test_options(capture, delivery_timeout, application, observe);
        Listener::start(0, options, CancellationToken::new())
            .await
            .unwrap()
    }

    fn test_options(
        capture: Capture,
        delivery_timeout: Duration,
        application: SnapshotProvider,
        observe: Observe,
    ) -> Options {
        Options {
            token: *TOKEN.as_bytes().first_chunk::<TOKEN_LENGTH>().unwrap(),
            capture,
            observe,
            context: crate::report::Context {
                run_id: "test-run".to_owned(),
                version: "test-build",
                target: "test-target",
                application,
            },
            delivery_timeout,
        }
    }

    async fn request(
        socket: &mut (impl tokio::io::AsyncWrite + Unpin),
        path: &str,
        credential: &str,
    ) {
        let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n{credential}\r\n");
        socket.write_all(request.as_bytes()).await.unwrap();
    }

    async fn headers(socket: &mut (impl tokio::io::AsyncRead + Unpin)) -> String {
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut bytes = Vec::new();
            while !bytes.ends_with(b"\r\n\r\n") {
                bytes.push(socket.read_u8().await.unwrap());
            }
            String::from_utf8(bytes).unwrap()
        })
        .await
        .unwrap()
    }

    fn bearer(token: &str) -> String {
        format!("Authorization: Bearer {token}\r\n")
    }

    async fn status(listener: &Listener, path: &str, credential: &str) -> String {
        let mut socket = TcpStream::connect(listener.address()).await.unwrap();
        request(&mut socket, path, credential).await;
        headers(&mut socket).await
    }

    fn delivery_state(timeout: Duration) -> Arc<State> {
        Arc::new(State::new(test_options(
            fake_capture,
            timeout,
            Box::new(|| None),
            fake_observe,
        )))
    }

    fn delivery_connection(
        state: &Arc<State>,
        stop: &CancellationToken,
    ) -> (DuplexStream, JoinHandle<()>) {
        // A fixed-capacity transport stalls writes independently of TCP buffering.
        let (server, client) = tokio::io::duplex(DELIVERY_BUFFER_BYTES);
        let task = tokio::spawn(deliver_http(server, Arc::clone(state), stop.clone()));
        (client, task)
    }

    async fn assert_capture_busy(state: &Arc<State>, stop: &CancellationToken, path: &str) {
        let (mut client, task) = delivery_connection(state, stop);
        request(&mut client, path, &bearer(TOKEN)).await;
        assert!(headers(&mut client).await.starts_with("HTTP/1.1 503"));
        let mut body = String::new();
        tokio::time::timeout(Duration::from_secs(2), client.read_to_string(&mut body))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(body, "Profiler is busy");
        task.await.unwrap();
    }

    async fn wait_until_available(listener: &Listener) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let status = status(listener, ROUTE, &bearer(TOKEN)).await;
                if status.starts_with("HTTP/1.1 200") {
                    return;
                }
                assert!(status.starts_with("HTTP/1.1 503"), "{status}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn authenticates_independently_on_loopback() {
        let listener = start(fake_capture, Duration::from_secs(2)).await;
        assert_eq!(listener.address().ip(), Ipv4Addr::LOCALHOST);
        for credential in [
            String::new(),
            bearer("wrong"),
            bearer(TOKEN) + &bearer(TOKEN),
        ] {
            let status = status(&listener, ROUTE, &credential).await;
            assert!(status.starts_with("HTTP/1.1 401"), "{status}");
            assert!(
                status
                    .to_ascii_lowercase()
                    .contains("www-authenticate: bearer")
            );
        }
        assert!(
            status(&listener, "/metrics", &bearer(TOKEN))
                .await
                .starts_with("HTTP/1.1 404")
        );
        assert!(
            status(
                &listener,
                ROUTE,
                &format!("Authorization: bEaReR  {TOKEN}\r\n")
            )
            .await
            .starts_with("HTTP/1.1 200")
        );
        listener.close().await.unwrap();
    }

    #[tokio::test]
    async fn cancels_delivery_on_disconnect_and_releases_capture_slot() {
        let state = delivery_state(Duration::from_secs(20));
        let stop = CancellationToken::new();
        let (mut stalled, delivery) = delivery_connection(&state, &stop);
        request(&mut stalled, ROUTE, &bearer(TOKEN)).await;
        assert!(headers(&mut stalled).await.starts_with("HTTP/1.1 200"));
        assert_capture_busy(&state, &stop, ROUTE).await;
        drop(stalled);
        tokio::time::timeout(SHUTDOWN_TIMEOUT, async {
            delivery.await.unwrap();

            let (mut fresh, delivery) = delivery_connection(&state, &stop);
            request(&mut fresh, ROUTE, &bearer(TOKEN)).await;
            assert!(headers(&mut fresh).await.starts_with("HTTP/1.1 200"));
            let mut report = Vec::new();
            fresh.read_to_end(&mut report).await.unwrap();
            assert_eq!(report.len(), REPORT);
            delivery.await.unwrap();
            state.workers.close();
            state.workers.wait().await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn rejects_concurrent_capture_and_cancels_slow_delivery_on_shutdown() {
        let state = delivery_state(Duration::from_secs(20));
        let stop = CancellationToken::new();
        let (mut stalled, delivery) = delivery_connection(&state, &stop);
        request(&mut stalled, ROUTE, &bearer(TOKEN)).await;
        assert!(headers(&mut stalled).await.starts_with("HTTP/1.1 200"));
        assert_capture_busy(&state, &stop, BUNDLE).await;
        stop.cancel();
        tokio::time::timeout(SHUTDOWN_TIMEOUT, async {
            delivery.await.unwrap();
            state.workers.close();
            state.workers.wait().await;
        })
        .await
        .unwrap();
        let mut received = Vec::new();
        stalled.read_to_end(&mut received).await.unwrap();
        assert!(received.len() < REPORT);
        assert!(state.slot.try_acquire().is_ok());
    }

    #[tokio::test]
    async fn serves_bounded_bundle_with_heap_and_diagnostics() {
        let listener = start(fake_capture, Duration::from_secs(20)).await;
        assert!(
            status(&listener, BUNDLE, "")
                .await
                .starts_with("HTTP/1.1 401")
        );
        let mut client = TcpStream::connect(listener.address()).await.unwrap();
        request(&mut client, BUNDLE, &bearer(TOKEN)).await;
        let response = headers(&mut client).await;
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.contains("content-type: application/zip"));
        let mut bytes = Vec::new();
        client.read_to_end(&mut bytes).await.unwrap();
        let mut report = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        assert_eq!(report.len(), 2);
        let mut heap = Vec::new();
        report
            .by_name("heap.pb.gz")
            .unwrap()
            .read_to_end(&mut heap)
            .unwrap();
        assert_eq!(heap, vec![b'x'; REPORT]);
        let metadata: serde_json::Value =
            serde_json::from_reader(report.by_name("metadata.json").unwrap()).unwrap();
        assert_eq!(metadata["process_id"], std::process::id());
        assert_eq!(metadata["run_id"], "test-run");
        assert_eq!(metadata["version"], "test-build");
        assert_eq!(metadata["build_id"], "test-id");
        assert_eq!(metadata["target"], "test-target");
        assert_eq!(metadata["sampling"]["period_bytes"], crate::SAMPLE_BYTES);
        assert_eq!(metadata["sampling"]["max_frames"], 16);
        assert_eq!(metadata["sampling"]["dropped_since_startup"], 7);
        assert_eq!(metadata["sampling"]["possibly_truncated_live_stacks"], 2);
        assert_eq!(metadata["cache"]["usage_bytes"], 16384);
        assert_eq!(metadata["peer_tables"]["rows"][0][1], 99);
        assert!(metadata["captured_unix_ms"].is_u64());
        assert!(metadata["os_memory"].is_object());
        assert_eq!(metadata.get("allocator"), Some(&serde_json::Value::Null));
        assert_eq!(metadata["sampling"]["live_samples"], 3);
        assert_eq!(metadata["sampling"]["capacity"], 4096);
        listener.close().await.unwrap();
    }

    #[tokio::test]
    async fn bundle_uses_cache_accounting_from_before_native_observation() {
        static OBSERVED: AtomicBool = AtomicBool::new(false);

        fn observe(
            addresses: &[u64],
            bundle: bool,
            cancelled: &AtomicBool,
            deadline: Instant,
        ) -> io::Result<NativeObservation> {
            OBSERVED.store(true, Ordering::Release);
            fake_observe(addresses, bundle, cancelled, deadline)
        }

        let listener = start_with_observer(
            fake_capture,
            Duration::from_secs(20),
            Box::new(|| {
                let usage = if OBSERVED.load(Ordering::Acquire) {
                    16384
                } else {
                    8192
                };
                Some(ApplicationSnapshot {
                    cache: serde_json::json!({"usage_bytes": usage}),
                    peer_tables: None,
                })
            }),
            observe,
        )
        .await;
        let mut client = TcpStream::connect(listener.address()).await.unwrap();
        request(&mut client, BUNDLE, &bearer(TOKEN)).await;
        assert!(headers(&mut client).await.starts_with("HTTP/1.1 200"));
        let mut bytes = Vec::new();
        client.read_to_end(&mut bytes).await.unwrap();
        let mut report = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let metadata: serde_json::Value =
            serde_json::from_reader(report.by_name("metadata.json").unwrap()).unwrap();
        assert!(OBSERVED.load(Ordering::Acquire));
        assert_eq!(metadata["cache"]["usage_bytes"], 8192);
        listener.close().await.unwrap();
    }

    #[tokio::test]
    async fn refuses_a_bundle_without_cache_accounting() {
        let listener =
            start_with_snapshot(fake_capture, Duration::from_secs(20), Box::new(|| None)).await;
        assert!(
            status(&listener, BUNDLE, &bearer(TOKEN))
                .await
                .starts_with("HTTP/1.1 503")
        );
        wait_until_available(&listener).await;
        listener.close().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_signal_closes_listener_while_teardown_is_pending() {
        let mut listener = start(fake_capture, Duration::from_secs(20)).await;
        let (finish_teardown, wait_for_teardown) = tokio::sync::oneshot::channel();
        let stop = listener.stop.clone();
        let teardown = tokio::spawn(async move {
            stop.cancel();
            wait_for_teardown.await.unwrap();
        });
        tokio::time::timeout(SHUTDOWN_TIMEOUT, &mut listener.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        // Rebinding proves the socket was released without waiting for a TCP connect to fail.
        let _rebound = std::net::TcpListener::bind(listener.address()).unwrap();
        assert!(!teardown.is_finished());
        finish_teardown.send(()).unwrap();
        teardown.await.unwrap();
    }

    #[tokio::test]
    async fn partial_progress_does_not_extend_delivery_deadline() {
        let deadline = Duration::from_millis(300);
        let state = delivery_state(deadline);
        let stop = CancellationToken::new();
        let (mut slow, delivery) = delivery_connection(&state, &stop);
        request(&mut slow, ROUTE, &bearer(TOKEN)).await;
        assert!(headers(&mut slow).await.starts_with("HTTP/1.1 200"));
        let start = Instant::now();

        assert_capture_busy(&state, &stop, ROUTE).await;

        let mut buffer = [0; 1024];
        let mut received = 0;
        while start.elapsed() < deadline {
            match tokio::time::timeout(Duration::from_millis(100), slow.read(&mut buffer)).await {
                Ok(Ok(0)) => break,
                Ok(Ok(bytes)) => received += bytes,
                Ok(Err(error)) => panic!("trickle read failed: {error}"),
                Err(_) => {}
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The transport cannot hold more than DELIVERY_BUFFER_BYTES unread at once.
        // Reading past this amount proves the server wrote during trickling.
        assert!(
            received > DELIVERY_BUFFER_BYTES && received < REPORT,
            "{received}"
        );
        tokio::time::timeout(Duration::from_millis(100), delivery)
            .await
            .unwrap()
            .unwrap();
        assert!(
            state.slot.try_acquire().is_ok(),
            "delivery released the capture slot"
        );
        state.workers.close();
        state.workers.wait().await;
    }

    #[tokio::test]
    async fn reports_mapping_limit_to_the_client() {
        fn too_many_mappings(
            _: &[u64],
            _: bool,
            _: &AtomicBool,
            _: Instant,
        ) -> io::Result<NativeObservation> {
            Err(platform::mapping_limit())
        }

        let listener = start_with_observer(
            fake_capture,
            Duration::from_secs(20),
            Box::new(|| None),
            too_many_mappings,
        )
        .await;
        let mut client = TcpStream::connect(listener.address()).await.unwrap();
        request(&mut client, ROUTE, &bearer(TOKEN)).await;
        assert!(headers(&mut client).await.starts_with("HTTP/1.1 503"));
        let mut body = String::new();
        client.read_to_string(&mut body).await.unwrap();
        assert!(body.contains("128 executable mappings"), "{body}");
        listener.close().await.unwrap();
    }

    #[test]
    fn cancellation_releases_report_work_queued_on_busy_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (started, ready) = oneshot::channel();
            let (unblock, wait) = oneshot::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                wait.blocking_recv().unwrap();
            });
            ready.await.unwrap();
            let tracker = TaskTracker::new();
            let slot = Arc::new(Semaphore::new(1));
            let permit = Arc::clone(&slot).try_acquire_owned().unwrap();
            let report = Arc::new(vec![0_u8; REPORT]);
            let retained_report = Arc::downgrade(&report);
            let submission = Arc::new(Semaphore::new(1));
            let work = run_blocking(&submission, Some(&tracker), move || -> io::Result<()> {
                drop((report, permit));
                panic!("canceled report must not be encoded");
            });
            assert!(
                tokio::time::timeout(Duration::from_millis(20), work)
                    .await
                    .is_err()
            );
            assert!(retained_report.upgrade().is_none());
            assert!(slot.try_acquire().is_ok());
            assert!(
                submission.try_acquire().is_err(),
                "the canceled queue entry still counts"
            );
            for _ in 0..8 {
                let rejected = tokio::time::timeout(
                    Duration::from_millis(100),
                    run_blocking(&submission, Some(&tracker), || -> io::Result<()> {
                        panic!("another report must not queue behind a canceled one");
                    }),
                )
                .await
                .unwrap()
                .unwrap();
                assert!(
                    matches!(rejected, Err(error) if error.kind() == io::ErrorKind::WouldBlock)
                );
            }
            tracker.close();
            tokio::time::timeout(Duration::from_millis(100), tracker.wait())
                .await
                .unwrap();
            unblock.send(()).unwrap();
            blocker.await.unwrap();
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    if submission.try_acquire().is_ok() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the canceled queue entry released its submission permit");
            assert!(
                run_blocking(&submission, None, || Ok(()))
                    .await
                    .unwrap()
                    .is_ok()
            );
        });
    }

    #[tokio::test]
    async fn abandoned_worker_result_drops_its_data_before_releasing_capture_slot() {
        struct CheckDrop(Arc<Semaphore>);

        impl Drop for CheckDrop {
            fn drop(&mut self) {
                assert!(
                    self.0.try_acquire().is_err(),
                    "report data must be dropped first"
                );
            }
        }

        let tracker = TaskTracker::new();
        let slot = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&slot).try_acquire_owned().unwrap();
        let data = CheckDrop(Arc::clone(&slot));
        let permit = Arc::new(permit);
        let submission = Arc::new(Semaphore::new(1));
        let result = run_blocking(&submission, Some(&tracker), move || {
            Ok(Report { data, permit })
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(tracker.len(), 1, "completed output is still tracked");
        assert!(slot.try_acquire().is_err());
        drop(result);
        assert!(tracker.is_empty());
        assert!(slot.try_acquire().is_ok());
    }

    #[tokio::test]
    async fn stalled_native_observation_cannot_hold_a_report_or_delay_shutdown() {
        use std::sync::atomic::AtomicUsize;

        static CALLS: AtomicUsize = AtomicUsize::new(0);
        static RELEASE: AtomicBool = AtomicBool::new(false);
        static FINISHED: AtomicBool = AtomicBool::new(false);

        fn stalled(
            _: &[u64],
            _: bool,
            _: &AtomicBool,
            _: Instant,
        ) -> io::Result<NativeObservation> {
            CALLS.fetch_add(1, Ordering::Relaxed);
            let deadline = Instant::now() + Duration::from_secs(4);
            while !RELEASE.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::park_timeout(Duration::from_millis(5));
            }
            FINISHED.store(true, Ordering::Release);
            Err(io::ErrorKind::Interrupted.into())
        }

        fn unexpected_capture(
            _: &Tracker,
            _: &[Mapping],
            _: SystemTime,
            _: &AtomicBool,
            _: Instant,
        ) -> io::Result<crate::profile::HeapCapture> {
            panic!("report encoding must not start before native observation finishes");
        }

        let listener = start_with_observer(
            unexpected_capture,
            Duration::from_secs(20),
            Box::new(|| None),
            stalled,
        )
        .await;
        assert!(
            status(&listener, ROUTE, &bearer(TOKEN))
                .await
                .starts_with("HTTP/1.1 503")
        );
        assert_eq!(CALLS.load(Ordering::Relaxed), 1);
        let mut second = TcpStream::connect(listener.address()).await.unwrap();
        request(&mut second, ROUTE, &bearer(TOKEN)).await;
        assert!(headers(&mut second).await.starts_with("HTTP/1.1 503"));
        let mut body = String::new();
        second.read_to_string(&mut body).await.unwrap();
        assert_eq!(
            body, "Profiler capture unavailable",
            "the report slot was released"
        );
        assert_eq!(
            CALLS.load(Ordering::Relaxed),
            1,
            "native calls did not queue"
        );
        tokio::time::timeout(Duration::from_secs(1), listener.close())
            .await
            .unwrap()
            .unwrap();
        assert!(
            !FINISHED.load(Ordering::Acquire),
            "shutdown must not wait on the OS call"
        );
        RELEASE.store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !FINISHED.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn shutdown_joins_cancelled_capture_worker() {
        static STARTED: AtomicBool = AtomicBool::new(false);
        static CANCELLED: AtomicBool = AtomicBool::new(false);
        fn wait_for_cancel(
            _: &Tracker,
            _: &[Mapping],
            _: SystemTime,
            cancel: &AtomicBool,
            deadline: Instant,
        ) -> io::Result<crate::profile::HeapCapture> {
            STARTED.store(true, Ordering::Relaxed);
            while !cancel.load(Ordering::Relaxed) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            CANCELLED.store(cancel.load(Ordering::Relaxed), Ordering::Relaxed);
            Err(io::ErrorKind::Interrupted.into())
        }

        let listener = start(wait_for_cancel, Duration::from_secs(20)).await;
        let mut client = TcpStream::connect(listener.address()).await.unwrap();
        request(&mut client, ROUTE, &bearer(TOKEN)).await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while !STARTED.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        listener.close().await.unwrap();
        assert!(CANCELLED.load(Ordering::Relaxed));
    }

    #[test]
    fn loads_a_private_hex_token_and_rejects_malformed_contents() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), format!("{TOKEN}\r\n")).unwrap();
        assert_eq!(read_token(file.path()).unwrap(), TOKEN.as_bytes());
        std::fs::write(file.path(), format!("{TOKEN}a")).unwrap();
        assert!(read_token(file.path()).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(file.path(), TOKEN).unwrap();
            std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(read_token(file.path()).is_err());
        }
    }
}
