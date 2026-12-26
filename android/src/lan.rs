// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

use jni::{
    JNIEnv,
    objects::{JObject, JString},
    sys::jboolean,
};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use axum::{Router, body::Body, extract::ConnectInfo};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{net::TcpListener, runtime::Handle, task::JoinSet};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use torrplay::{AllowedHosts, LanBinding};
use tower::ServiceExt;

pub(crate) static GATE: Mutex<Option<std::sync::Weak<crate::gate::Gate>>> = Mutex::new(None);
const CONNECTION_LIMIT: usize = 32;

#[derive(Default)]
pub(crate) struct Listener {
    interface: Option<String>,
    pub services: OnceLock<Arc<dyn torrplay::MobileServices>>,
    pub runtime: OnceLock<Handle>,
    state: Mutex<State>,
    // Retired generations own this through the last client join. Admitted
    // mutations outlive their connection and share a separate budget.
    serving: Arc<tokio::sync::Mutex<()>>,
    published: tokio::sync::Notify,
    pub slots: OnceLock<Arc<tokio::sync::Semaphore>>,
    pub tasks: TaskTracker,
}

fn hosts(input: &str) -> Option<AllowedHosts> {
    if input.len() > 1024 {
        return None;
    }
    if input.is_empty() {
        return Some(AllowedHosts::new(vec![]));
    }
    let names = input
        .split(',')
        .map(|s| AllowedHosts::normalize(s.trim()))
        .collect::<Option<Vec<_>>>()?;
    Some(AllowedHosts::new(names))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn bind(address: SocketAddr, interface: &str) -> anyhow::Result<socket2::Socket> {
    use socket2::{Domain, Socket, Type};
    anyhow::ensure!(!interface.is_empty());
    let socket = Socket::new(Domain::for_address(address), Type::STREAM, None)?;
    if address.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.set_tcp_user_timeout(Some(Duration::from_secs(45)))?;
    // Android may reject this for an unprivileged process. Never retry
    // without the device constraint, even for a private IPv4 address.
    socket.bind_device(Some(interface.as_bytes()))?;
    socket.bind(&address.into())?;
    anyhow::ensure!(socket.device()?.as_deref() == Some(interface.as_bytes()));
    Ok(socket)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn bind(_: SocketAddr, _: &str) -> anyhow::Result<socket2::Socket> {
    anyhow::bail!("device binding unavailable")
}

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Prepared {
        id: i64,
        socket: socket2::Socket,
        binding: LanBinding,
    },
    Listening {
        id: i64,
        listener: TcpListener,
        binding: LanBinding,
    },
    Staged {
        id: i64,
        session: Arc<Session>,
        api: Router,
        credential: Option<String>,
    },
    Authorized {
        id: i64,
        session: Arc<Session>,
        api: Router,
    },
    Running(Arc<Session>),
}

impl State {
    fn ticket(&self) -> Option<i64> {
        match self {
            Self::Idle => None,
            Self::Prepared { id, .. }
            | Self::Listening { id, .. }
            | Self::Staged { id, .. }
            | Self::Authorized { id, .. } => Some(*id),
            Self::Running(session) => Some(session.ticket),
        }
    }

    fn stop(&mut self) {
        if let Self::Running(session) = std::mem::take(self) {
            session.close();
        }
    }
}

struct Session {
    ticket: i64,
    owner: torrplay::TransferOwner,
    address: SocketAddr,
    ready: std::sync::atomic::AtomicBool,
    socket: Mutex<Option<TcpListener>>,
    stop: CancellationToken,
    goodbye: Arc<OnceLock<GoodbyePermission>>,
}

type GoodbyePermission = Box<dyn Fn() -> bool + Send + Sync>;

impl Session {
    // Drop the listener before returning to Android. In particular, a
    // hosts-only replacement needs the same port immediately.
    fn close(&self) {
        self.owner.retire();
        self.stop.cancel();
        if let Ok(mut socket) = self.socket.lock() {
            socket.take();
        }
    }

    async fn accept(&self) -> std::io::Result<(tokio::net::TcpStream, SocketAddr)> {
        std::future::poll_fn(|cx| {
            let guard = self
                .socket
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match guard.as_ref() {
                Some(socket) => socket.poll_accept(cx),
                None => std::task::Poll::Ready(Err(std::io::ErrorKind::ConnectionAborted.into())),
            }
        })
        .await
    }
}

impl Listener {
    pub fn new(interface: Option<String>) -> Self {
        Self {
            interface,
            ..Self::default()
        }
    }
    pub fn active(&self) -> bool {
        self.while_active(|| true)
    }

    fn ready(&self) -> bool {
        self.state.lock().is_ok_and(|state| {
            matches!(&*state, State::Running(session)
                if session.ready.load(std::sync::atomic::Ordering::Acquire)
                    && !session.stop.is_cancelled())
        })
    }

    // The accept loop owns serving through reader release and discovery
    // shutdown. Policy preparation can proceed once it is free or the
    // current generation holds it. Waiting on the mutex alone would also
    // wait for the *new* listener to stop.
    pub(crate) async fn await_retirement(&self) {
        loop {
            let published = self.published.notified();
            if self.ready() {
                return;
            }
            tokio::select! {
                _guard = self.serving.lock() => return,
                () = published => {}
            }
        }
    }

    pub(crate) fn while_active(&self, f: impl FnOnce() -> bool) -> bool {
        self.state.lock().is_ok_and(|state| {
            matches!(&*state, State::Running(session) if !session.stop.is_cancelled()) && f()
        })
    }

    // Check liveness and retire under one lock. A listener that failed
    // before a temporary block must never be approved for automatic resume.
    pub fn stop(&self) -> bool {
        self.state.lock().is_ok_and(|mut state| {
            let live = matches!(&*state, State::Running(session) if !session.stop.is_cancelled());
            state.stop();
            live
        })
    }

    fn stop_ticket(&self, ticket: i64, goodbye: Option<GoodbyePermission>) -> bool {
        self.state.lock().is_ok_and(|mut state| {
            if state.ticket() != Some(ticket) {
                return false;
            }
            let live = matches!(&*state, State::Running(session) if !session.stop.is_cancelled());
            if live
                && let State::Running(session) = &*state
                && let Some(check) = goodbye
            {
                let _ = session.goodbye.set(check);
            }
            state.stop();
            live
        })
    }

    pub async fn shutdown(&self) {
        self.tasks.close();
        self.stop();
        self.tasks.wait().await;
    }
}

impl crate::gate::Gate {
    fn setup_app(&self, credential: Option<&str>) -> anyhow::Result<Arc<torrplay::PrivateApp>> {
        let app = self
            .app
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| anyhow::anyhow!("backend stopped"))?;
        // Only native resumption of a temporarily blocked session can
        // omit the credential. Ordinary open access supplies an empty string.
        if let Some(value) = credential {
            let token = if value.is_empty() {
                None
            } else {
                Some(
                    value
                        .strip_prefix("Bearer ")
                        .ok_or_else(|| anyhow::anyhow!("invalid authorization"))?,
                )
            };
            anyhow::ensure!(app.permits_listener_setup(token));
        }
        Ok(app)
    }

    pub fn prepare_lan(
        &self,
        address: &str,
        device: &str,
        port: i32,
        names: &str,
        credential: Option<&str>,
    ) -> anyhow::Result<i64> {
        use std::sync::atomic::{AtomicI64, Ordering};
        static NEXT: AtomicI64 = AtomicI64::new(1);
        self.setup_app(credential)?;
        let interface = self
            .lan
            .interface
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("no network"))?;
        // Android selects an address from the current network. The backend
        // still owns the interface it started with until replacement finishes.
        anyhow::ensure!(interface == device);
        let address = SocketAddr::new(address.parse()?, port.try_into()?);
        anyhow::ensure!(
            address.port() != 0 && !address.ip().is_unspecified() && !address.ip().is_multicast()
        );
        let hosts = hosts(names).ok_or_else(|| anyhow::anyhow!("invalid host"))?;
        let mut state = self
            .lan
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("listener unavailable"))?;
        anyhow::ensure!(!self.lan.tasks.is_closed());
        state.stop();
        let socket = bind(address, interface)?;
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        *state = State::Prepared {
            id,
            socket,
            binding: LanBinding {
                address,
                hosts,
                owner: Default::default(),
            },
        };
        Ok(id)
    }

    // Permission callbacks can arrive after replacement or while the main
    // thread is busy. Serialize revocation with publication of this ticket.
    pub(crate) fn revoke_lan(&self, ticket: i64) {
        let Ok(mut state) = self.lan.state.lock() else {
            return;
        };
        if state.ticket() == Some(ticket) {
            let running = matches!(*state, State::Running(_));
            state.stop();
            if running {
                self.listener_failed();
            }
        }
    }

    pub fn listen_lan(&self, id: i64) -> anyhow::Result<()> {
        let lan = &self.lan;
        let runtime = lan
            .runtime
            .get()
            .ok_or_else(|| anyhow::anyhow!("backend starting"))?;
        let _entered = runtime.enter();
        let mut state = lan
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("listener unavailable"))?;
        anyhow::ensure!(
            !lan.tasks.is_closed()
                && matches!(&*state,State::Prepared{id:ticket,..} if *ticket==id)
        );
        let State::Prepared {
            socket, binding, ..
        } = std::mem::take(&mut *state)
        else {
            unreachable!()
        };
        socket.listen(CONNECTION_LIMIT as i32)?;
        let listener = TcpListener::from_std(socket.into())?;
        *state = State::Listening {
            id,
            listener,
            binding,
        };
        Ok(())
    }

    // No accept task exists while Android is committing the listener choice.
    pub fn activate_lan(&self, id: i64, credential: Option<&str>) -> anyhow::Result<()> {
        let app = self.setup_app(credential)?;
        let lan = &self.lan;
        let mut state = lan
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("listener unavailable"))?;
        anyhow::ensure!(
            !lan.tasks.is_closed()
                && matches!(&*state,State::Listening{id:ticket,..} if *ticket==id)
        );
        let State::Listening {
            listener, binding, ..
        } = std::mem::take(&mut *state)
        else {
            unreachable!()
        };
        let owner = binding.owner.clone();
        let address = binding.address;
        let api = self.mobile(torrplay::lan_router(app, binding));
        let session = Arc::new(Session {
            ticket: id,
            owner,
            address,
            ready: Default::default(),
            socket: Mutex::new(Some(listener)),
            stop: CancellationToken::new(),
            goodbye: Default::default(),
        });
        *state = State::Staged {
            id,
            session,
            api,
            credential: credential.map(str::to_owned),
        };
        Ok(())
    }

    // Commit authorization before the preference write. The approved
    // listener no longer depends on the setup token or retains its value.
    pub fn authorize_lan(&self, id: i64, confirmed_dlna: bool) -> anyhow::Result<()> {
        let lan = &self.lan;
        let mut state = lan
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("listener unavailable"))?;
        anyhow::ensure!(matches!(&*state, State::Staged { id: ticket, .. } if *ticket == id));
        let State::Staged {
            session,
            api,
            credential,
            ..
        } = std::mem::take(&mut *state)
        else {
            unreachable!()
        };
        anyhow::ensure!(!lan.tasks.is_closed());
        let app = self.setup_app(credential.as_deref())?;
        if credential.is_some() {
            anyhow::ensure!(app.confirms_dlna(confirmed_dlna));
        }
        *state = State::Authorized { id, session, api };
        Ok(())
    }

    pub fn publish_lan(&self, id: i64, prepared_revision: u64) -> anyhow::Result<()> {
        let lan = &self.lan;
        let runtime = lan
            .runtime
            .get()
            .ok_or_else(|| anyhow::anyhow!("backend starting"))?;
        let _entered = runtime.enter();
        let mut state = lan
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("listener unavailable"))?;
        anyhow::ensure!(
            !lan.tasks.is_closed()
                && matches!(&*state, State::Authorized { id: ticket, .. } if *ticket == id)
        );
        let State::Authorized { session, api, .. } = std::mem::take(&mut *state) else {
            unreachable!()
        };
        anyhow::ensure!(self.admit_listener(prepared_revision));
        *state = State::Running(session.clone());
        lan.tasks.spawn(serve(session, api, self.clone()));
        Ok(())
    }

    #[cfg(test)]
    pub fn start_lan(
        &self,
        address: &str,
        port: i32,
        names: &str,
        credential: &str,
    ) -> anyhow::Result<()> {
        let id = self.prepare_lan(address, "lo", port, names, Some(credential))?;
        self.listen_lan(id)?;
        self.activate_lan(id, Some(credential))?;
        self.authorize_lan(
            id,
            self.setup_app(None)?
                .settings()
                .explicit
                .effective()
                .dlna_enabled,
        )?;
        self.publish_lan(id, 0)
    }
}

async fn accept_client<T, F: Future<Output = std::io::Result<T>>>(
    mut accept: impl FnMut() -> F,
) -> std::io::Result<T> {
    use std::io::ErrorKind;
    loop {
        match accept().await {
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::ConnectionAborted
                        | ErrorKind::ConnectionReset
                        | ErrorKind::Interrupted
                        | ErrorKind::WouldBlock
                        | ErrorKind::ConnectionRefused
                        | ErrorKind::TimedOut
                ) =>
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            result => return result,
        }
    }
}

async fn serve(session: Arc<Session>, api: Router, gate: crate::gate::Gate) {
    let _finished = session.stop.clone().drop_guard();
    let _owner = tokio::select! {
        biased;
        () = session.stop.cancelled() => return,
        owner = gate.lan.serving.lock() => owner,
    };
    let discovery = match gate.lan.interface.clone().zip(gate.setup_app(None).ok()) {
        Some((device, app)) => {
            let goodbye = session.goodbye.clone();
            let Some(worker) = app
                .bind_lan(
                    session.address,
                    device,
                    session.stop.clone(),
                    Some(Arc::new(move || {
                        goodbye.get().is_some_and(|allowed| allowed())
                    })),
                )
                .await
            else {
                return;
            };
            Some(tokio::spawn(worker))
        }
        None => None,
    };
    session
        .ready
        .store(true, std::sync::atomic::Ordering::Release);
    gate.lan.published.notify_waiters();
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = session.stop.cancelled() => break,
            Some(result) = clients.join_next(), if !clients.is_empty() => report_connection(result),
            accepted = accept_client(|| session.accept()), if clients.len() < CONNECTION_LIMIT => {
                let Ok((stream, peer)) = accepted else { break };
                clients.spawn(connection(stream, peer, api.clone(), session.stop.clone()));
            }
        }
    }
    if let Ok(mut state) = gate.lan.state.lock()
        && matches!(&*state, State::Running(current) if Arc::ptr_eq(current, &session))
    {
        state.stop();
        gate.listener_failed();
    }
    session.stop.cancel();
    clients.abort_all();
    while let Some(result) = clients.join_next().await {
        report_connection(result);
    }
    if let Ok(app) = gate.setup_app(None) {
        app.release_lan(&session.owner).await;
    }
    if let Some(worker) = discovery
        && let Err(error) = worker.await
    {
        eprintln!("LAN discovery task failed: {error}");
    }
}

fn connection_failure(
    result: Result<(), tokio::task::JoinError>,
) -> Option<tokio::task::JoinError> {
    result.err().filter(|error| !error.is_cancelled())
}

fn report_connection(result: Result<(), tokio::task::JoinError>) {
    if let Some(error) = connection_failure(result) {
        eprintln!("LAN connection task failed: {error}");
    }
}

async fn connection(
    stream: tokio::net::TcpStream,
    peer: SocketAddr,
    api: Router,
    stop: CancellationToken,
) {
    let (channel, mut changes) = tokio::sync::watch::channel::<Option<CancellationToken>>(None);
    let service = hyper::service::service_fn(move |mut request| {
        let api = api.clone();
        let channel = channel.clone();
        let stop = stop.clone();
        async move {
            if stop.is_cancelled() {
                return Err(std::io::ErrorKind::ConnectionAborted.into());
            }
            channel.send_replace(None);
            request.extensions_mut().insert(channel);
            request.extensions_mut().insert(ConnectInfo(peer));
            Ok::<_, std::io::Error>(
                api.oneshot(request.map(Body::new))
                    .await
                    .unwrap_or_else(|never| match never {}),
            )
        }
    });
    let mut builder = hyper::server::conn::http1::Builder::new();
    let connection = builder
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(15))
        .serve_connection(TokioIo::new(stream), service);
    tokio::pin!(connection);
    loop {
        let retired = changes.borrow_and_update().clone().unwrap_or_default();
        tokio::select! {
            biased;
            result=changes.changed()=>if result.is_err(){break},
            ()=retired.cancelled()=>break,
            _=&mut connection=>break,
        }
    }
}

fn gate() -> Option<Arc<crate::gate::Gate>> {
    GATE.lock().ok()?.as_ref()?.upgrade()
}

fn credential(env: &mut JNIEnv, value: JString) -> jni::errors::Result<Option<String>> {
    if value.is_null() {
        return Ok(None);
    }
    Ok(Some(env.get_string(&value)?.into()))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_LanAccess_discoveryEnabled(
    _: JNIEnv,
    _: JObject,
) -> jboolean {
    gate()
        .and_then(|g| g.setup_app(None).ok())
        .is_some_and(|app| app.settings().explicit.effective().dlna_enabled)
        .into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_LanAccess_lanReady(
    _: JNIEnv,
    _: JObject,
) -> jboolean {
    gate().is_some_and(|gate| gate.lan.ready()).into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_LanAccess_validateLan(
    mut env: JNIEnv,
    _: JObject,
    names: JString,
    auth: JString,
) -> jboolean {
    let Ok(names) = env.get_string(&names) else {
        return 0;
    };
    let Ok(auth) = credential(&mut env, auth) else {
        return 0;
    };
    (hosts(&String::from(names)).is_some()
        && gate().is_some_and(|g| g.setup_app(auth.as_deref()).is_ok()))
    .into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_LanAccess_prepareLan(
    mut env: JNIEnv,
    _: JObject,
    address: JString,
    device: JString,
    port: i32,
    names: JString,
    auth: JString,
) -> i64 {
    let Ok(device) = env.get_string(&device) else {
        return 0;
    };
    let Ok(address) = env.get_string(&address) else {
        return 0;
    };
    let Ok(names) = env.get_string(&names) else {
        return 0;
    };
    let Ok(auth) = credential(&mut env, auth) else {
        return 0;
    };
    gate()
        .and_then(|g| {
            g.prepare_lan(
                &String::from(address),
                &String::from(device),
                port,
                &String::from(names),
                auth.as_deref(),
            )
            .ok()
        })
        .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_LanAccess_listenLan(
    _: JNIEnv,
    _: JObject,
    id: i64,
) -> jboolean {
    gate()
        .is_some_and(|gate| gate.listen_lan(id).is_ok())
        .into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_LanAccess_activateLan(
    mut env: JNIEnv,
    _: JObject,
    id: i64,
    auth: JString,
) -> jboolean {
    let Ok(auth) = credential(&mut env, auth) else {
        return 0;
    };
    gate()
        .is_some_and(|g| g.activate_lan(id, auth.as_deref()).is_ok())
        .into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_LanAccess_authorizeLan(
    _: JNIEnv,
    _: JObject,
    id: i64,
    confirmed_dlna: jboolean,
) -> jboolean {
    gate()
        .is_some_and(|g| g.authorize_lan(id, confirmed_dlna != 0).is_ok())
        .into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_LanAccess_publishLan(
    _: JNIEnv,
    _: JObject,
    id: i64,
    prepared_revision: i64,
) -> jboolean {
    gate()
        .is_some_and(|g| g.publish_lan(id, prepared_revision as u64).is_ok())
        .into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_LanAccess_revokeLan(
    _: JNIEnv,
    _: JObject,
    ticket: i64,
) {
    if let Some(gate) = gate() {
        gate.revoke_lan(ticket);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_LanAccess_stopLan(
    env: JNIEnv,
    access: JObject,
    orderly: jboolean,
    ticket: i64,
) -> jboolean {
    let permission = (orderly != 0)
        .then(|| Goodbye::callback(&env, access, ticket).ok())
        .flatten();
    let watched = permission.is_some();
    let live = gate().is_some_and(|gate| gate.lan.stop_ticket(ticket, permission));
    (live && (orderly == 0 || watched)).into()
}

// The discovery worker owns the original approval through its last
// datagram, including when the Kotlin controller has changed listeners.
struct Goodbye {
    vm: jni::JavaVM,
    access: jni::objects::GlobalRef,
    ticket: i64,
}

impl Goodbye {
    fn callback(
        env: &JNIEnv,
        access: JObject,
        ticket: i64,
    ) -> jni::errors::Result<GoodbyePermission> {
        let watch = Self {
            vm: env.get_java_vm()?,
            access: env.new_global_ref(access)?,
            ticket,
        };
        Ok(Box::new(move || watch.allowed()))
    }

    fn allowed(&self) -> bool {
        let Ok(mut env) = self.vm.attach_current_thread() else {
            return false;
        };
        let result = env
            .call_method(
                self.access.as_obj(),
                "goodbyeAllowed",
                "(J)Z",
                &[jni::objects::JValue::Long(self.ticket)],
            )
            .and_then(|value| value.z());
        if result.is_err() {
            let _ = env.exception_clear();
        }
        result.unwrap_or(false)
    }
}

impl Drop for Goodbye {
    fn drop(&mut self) {
        if let Ok(mut env) = self.vm.attach_current_thread()
            && env
                .call_method(
                    self.access.as_obj(),
                    "goodbyeFinished",
                    "(J)V",
                    &[jni::objects::JValue::Long(self.ticket)],
                )
                .is_err()
        {
            let _ = env.exception_clear();
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_LanAccess_lanActive(
    _: JNIEnv,
    _: JObject,
) -> jboolean {
    GATE.lock()
        .ok()
        .and_then(|g| g.as_ref()?.upgrade())
        .is_some_and(|gate| gate.lan.active())
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn connection_reaper_distinguishes_panics_from_listener_shutdown() {
        assert!(connection_failure(Ok(())).is_none());
        let stopped = tokio::spawn(std::future::pending::<()>());
        stopped.abort();
        assert!(connection_failure(stopped.await).is_none());
        let failed = tokio::spawn(async { panic!("connection failed") });
        assert!(connection_failure(failed.await).unwrap().is_panic());
    }

    #[tokio::test]
    async fn new_generation_waits_for_retiring_connections() -> anyhow::Result<()> {
        let socket = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = socket.local_addr()?;
        let gate = crate::gate::Gate::new(&crate::gate::nonce()?)?;
        let serving = gate.lan.serving.clone();
        let retiring = serving.lock().await;
        let owner = Default::default();
        let session = Arc::new(Session {
            ticket: 42,
            owner,
            address,
            socket: Mutex::new(Some(socket)),
            ready: Default::default(),
            stop: CancellationToken::new(),
            goodbye: Default::default(),
        });
        *gate.lan.state.lock().unwrap() = State::Running(session.clone());
        let worker = tokio::spawn(serve(session.clone(), Router::new(), gate.clone()));
        let _client = tokio::net::TcpStream::connect(address).await?;
        tokio::task::yield_now().await;
        assert!(!session.ready.load(std::sync::atomic::Ordering::Acquire));
        let mut preparation = std::pin::pin!(gate.lan.await_retirement());
        assert!(futures_util::poll!(&mut preparation).is_pending());
        drop(retiring);
        tokio::time::timeout(Duration::from_secs(2), &mut preparation).await?;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !session.ready.load(std::sync::atomic::Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        gate.revoke_lan(41);
        assert!(!gate.lan.stop_ticket(41, Some(Box::new(|| true))));
        assert!(session.goodbye.get().is_none());
        assert!(gate.lan.ready());
        gate.revoke_lan(42);
        assert!(session.owner.retired());
        assert!(session.stop.is_cancelled());
        assert!(!gate.lan.stop_ticket(42, Some(Box::new(|| true))));
        assert!(session.goodbye.get().is_none());
        assert!(!gate.lan.active());
        worker.await?;
        Ok(())
    }

    #[tokio::test]
    async fn only_the_current_listener_can_authorize_an_orderly_goodbye() -> anyhow::Result<()> {
        let listener = Listener::default();
        let socket = TcpListener::bind(("127.0.0.1", 0)).await?;
        let session = Arc::new(Session {
            ticket: 42,
            owner: Default::default(),
            address: socket.local_addr()?,
            socket: Mutex::new(Some(socket)),
            ready: Default::default(),
            stop: CancellationToken::new(),
            goodbye: Default::default(),
        });
        *listener.state.lock().unwrap() = State::Running(session.clone());
        assert!(!listener.stop_ticket(41, Some(Box::new(|| false))));
        assert!(listener.active());
        assert!(listener.stop_ticket(42, Some(Box::new(|| true))));
        assert!(session.stop.is_cancelled());
        assert!(session.goodbye.get().unwrap()());
        assert!(!listener.active());
        Ok(())
    }

    #[tokio::test]
    async fn private_policy_waits_for_retirement_without_a_replacement() {
        let listener = Listener::default();
        let retiring = listener.serving.lock().await;
        let mut preparation = std::pin::pin!(listener.await_retirement());
        assert!(futures_util::poll!(&mut preparation).is_pending());
        drop(retiring);
        preparation.await;
    }

    #[tokio::test]
    async fn transient_accept_errors_do_not_retire_the_listener() {
        use std::io::ErrorKind;
        let mut sequence = [
            Err(ErrorKind::ConnectionAborted.into()),
            Err(ErrorKind::Interrupted.into()),
            Ok(7),
        ]
        .into_iter();
        let result = accept_client(|| std::future::ready(sequence.next().unwrap())).await;
        assert_eq!(result.unwrap(), 7);
        let failed =
            accept_client(|| std::future::ready(Err::<(), _>(ErrorKind::InvalidInput.into())))
                .await;
        assert_eq!(failed.unwrap_err().kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn reject_invalid_host_list_as_a_unit() {
        assert!(
            hosts("tv.example, *.home.example")
                .unwrap()
                .allows("a.home.example")
        );
        for bad in ["tv.example,", "tv.example, http://bad", "*"] {
            assert!(hosts(bad).is_none());
        }
    }
}
