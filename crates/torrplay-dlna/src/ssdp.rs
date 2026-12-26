// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! SSDP: announcing the media server and answering searches, as the
//! contract's Discovery section describes.
//!
//! One task owns the socket. It answers each `M-SEARCH` after a random
//! delay, from a bounded set of pending answers, re-announces
//! periodically, and on stop says goodbye before it ends, so stopping
//! releases the socket predictably.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};
use std::sync::Arc;
use tokio::net::UdpSocket;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::description::DEVICE_TYPE;
use crate::services::{CONNECTION_MANAGER, CONTENT_DIRECTORY};

/// The SSDP multicast group.
pub const SSDP_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);

/// The SSDP port.
pub const SSDP_PORT: u16 = 1900;

/// How long announcements stay valid.
const MAX_AGE_SECONDS: u64 = 1800;

/// The most search answers waiting for their delay at once; further
/// searches wait for the next one.
const PENDING_ANSWER_LIMIT: usize = 64;

/// The largest datagram read.
const DATAGRAM_BYTES: usize = 2048;

/// Only local UDP queue admission can block. Bound each of the five
/// datagrams in an announcement, including the final goodbye.
const SEND_TIMEOUT: Duration = Duration::from_millis(250);

/// How an [`Announcer`] runs.
#[derive(Clone, Debug)]
pub struct Config {
    /// The device's UUID, without the `uuid:` prefix.
    pub uuid: String,
    /// The device description's URL.
    pub location: String,
    /// The `SERVER` header's product tokens.
    pub server: String,
    /// The local address the socket binds: `0.0.0.0:1900` in production.
    pub bind: SocketAddrV4,
    /// The interface to join the multicast group on and send from, or
    /// `None` not to join, for tests.
    pub interface: Option<Ipv4Addr>,
    /// Where announcements go: the multicast group in production.
    pub announce_to: SocketAddr,
    /// How often to announce again.
    pub announce_every: Duration,
    /// The longest delay before answering a search, below the request's
    /// `MX`.
    pub answer_delay_limit: Duration,
}

impl Config {
    /// The production configuration for a device at `location`, announced
    /// from `interface`.
    pub fn new(uuid: String, location: String, interface: Ipv4Addr) -> Self {
        Self {
            uuid,
            location,
            server: format!(
                "{}/1 UPnP/1.0 TorrPlay/{}",
                std::env::consts::OS,
                env!("CARGO_PKG_VERSION")
            ),
            bind: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, SSDP_PORT),
            interface: Some(interface),
            announce_to: SocketAddr::V4(SocketAddrV4::new(SSDP_GROUP, SSDP_PORT)),
            announce_every: Duration::from_secs(300),
            answer_delay_limit: Duration::from_secs(5),
        }
    }

    /// Every notification type, with its unique service name.
    fn targets(&self) -> Vec<(String, String)> {
        let udn = format!("uuid:{}", self.uuid);
        let mut targets = vec![
            (
                "upnp:rootdevice".to_owned(),
                format!("{udn}::upnp:rootdevice"),
            ),
            (udn.clone(), udn.clone()),
        ];
        for kind in [DEVICE_TYPE, CONTENT_DIRECTORY, CONNECTION_MANAGER] {
            targets.push((kind.to_owned(), format!("{udn}::{kind}")));
        }
        targets
    }

    fn notify(&self, target: &str, usn: &str, alive: bool) -> String {
        if alive {
            format!(
                "NOTIFY * HTTP/1.1\r\nHOST: {SSDP_GROUP}:{SSDP_PORT}\r\nCACHE-CONTROL: max-age={MAX_AGE_SECONDS}\r\nLOCATION: {}\r\nNT: {target}\r\nNTS: ssdp:alive\r\nSERVER: {}\r\nUSN: {usn}\r\n\r\n",
                self.location, self.server
            )
        } else {
            format!(
                "NOTIFY * HTTP/1.1\r\nHOST: {SSDP_GROUP}:{SSDP_PORT}\r\nNT: {target}\r\nNTS: ssdp:byebye\r\nUSN: {usn}\r\n\r\n"
            )
        }
    }

    fn answer(&self, target: &str, usn: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age={MAX_AGE_SECONDS}\r\nEXT:\r\nLOCATION: {}\r\nSERVER: {}\r\nST: {target}\r\nUSN: {usn}\r\n\r\n",
            self.location, self.server
        )
    }
}

/// A search request: what it searches for and its `MX` delay.
#[derive(Debug, PartialEq, Eq)]
struct Search {
    target: String,
    mx: Duration,
}

/// Reads an `M-SEARCH` request; `None` for any other datagram.
fn parse_search(datagram: &[u8]) -> Option<Search> {
    let text = std::str::from_utf8(datagram).ok()?;
    let mut lines = text.split("\r\n");
    if !lines
        .next()?
        .trim()
        .eq_ignore_ascii_case("M-SEARCH * HTTP/1.1")
    {
        return None;
    }
    let (mut man, mut target, mut mx) = (None, None, None);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_uppercase().as_str() {
            "MAN" => man = Some(value.trim_matches('"').to_owned()),
            "ST" => target = Some(value.to_owned()),
            "MX" => mx = value.parse::<u64>().ok(),
            _ => {}
        }
    }
    if man.as_deref() != Some("ssdp:discover") {
        return None;
    }
    Some(Search {
        target: target?,
        // A unicast search may omit MX, and is answered at once.
        mx: Duration::from_secs(mx.unwrap_or(0)),
    })
}

/// A running SSDP announcer.
#[derive(Debug)]
pub struct Announcer {
    local: SocketAddr,
    stop: tokio_util::sync::DropGuard,
    rename: Arc<tokio::sync::Notify>,
    ended: CancellationToken,
    task: JoinHandle<io::Result<()>>,
}

/// A retiring listener can authorize only its final goodbye, and must
/// revalidate its original network before every datagram.
pub type GoodbyePermission = Arc<dyn Fn() -> bool + Send + Sync>;

/// A bound discovery socket. No traffic is emitted until activation.
pub struct Prepared(UdpSocket, Config);

impl Prepared {
    pub async fn activate(self, network: CancellationToken) -> io::Result<Announcer> {
        self.activate_with_goodbye(network, None).await
    }

    pub async fn activate_with_goodbye(
        self,
        network: CancellationToken,
        goodbye: Option<GoodbyePermission>,
    ) -> io::Result<Announcer> {
        let Self(socket, config) = self;
        let local = socket.local_addr()?;
        let activity = network.child_token();
        let stop = activity.clone().drop_guard();
        let socket = DiscoverySocket {
            socket: Arc::new(socket),
            activity,
            network,
            goodbye,
        };
        for _ in 0..2 {
            announce(&socket, &config, true).await?;
        }
        let rename = Arc::new(tokio::sync::Notify::new());
        let ended = socket.activity.child_token();
        let guard = ended.clone().drop_guard();
        let renamed = rename.clone();
        let task = tokio::spawn(async move {
            let _guard = guard;
            run(socket, config, renamed).await
        });
        Ok(Announcer {
            local,
            stop,
            task,
            ended,
            rename,
        })
    }
}

impl Announcer {
    /// Binds the socket, announces the device twice, and runs until
    /// [`stop`](Self::stop).
    pub async fn start(config: Config) -> io::Result<Self> {
        Self::prepare(config, None)?
            .activate(CancellationToken::new())
            .await
    }

    pub fn renamed(&self) {
        self.rename.notify_one();
    }

    /// Cancel admission on network loss or worker exit, including a panic.
    pub fn lifetime(&self) -> CancellationToken {
        self.ended.child_token()
    }

    pub fn finished(&self) -> bool {
        self.ended.is_cancelled() || self.task.is_finished()
    }

    pub fn prepare(config: Config, device: Option<&str>) -> io::Result<Prepared> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        // Other UPnP programs on the host, such as media players, bind the
        // port too. BSD systems, macOS among them, share a bound port only
        // between sockets that all set SO_REUSEPORT; without it, a player
        // started later cannot discover any server. Linux shares it through
        // SO_REUSEADDR alone, and there SO_REUSEPORT would instead spread
        // unicast searches across the sockets.
        if let Some(device) = device {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            socket.bind_device(Some(device.as_bytes()))?;
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                device.to_owned(),
            ));
        }
        socket.set_reuse_address(true)?;
        #[cfg(any(
            target_vendor = "apple",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        ))]
        socket.set_reuse_port(true)?;
        socket.set_nonblocking(true)?;
        socket.bind(&SocketAddr::V4(config.bind).into())?;
        if let Some(interface) = config.interface {
            socket.join_multicast_v4(&SSDP_GROUP, &interface)?;
            socket.set_multicast_if_v4(&interface)?;
            // UPnP's default, which keeps announcements on the local network.
            socket.set_multicast_ttl_v4(2)?;
        }
        let socket = UdpSocket::from_std(socket.into())?;
        Ok(Prepared(socket, config))
    }

    /// The socket's local address.
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// Says goodbye and waits for the task, reporting its failure.
    pub async fn stop(self) -> io::Result<()> {
        drop(self.stop);
        self.task
            .await
            .map_err(|error| io::Error::other(format!("the SSDP task panicked: {error}")))?
    }
}

struct DiscoverySocket {
    socket: Arc<UdpSocket>,
    activity: CancellationToken,
    network: CancellationToken,
    goodbye: Option<GoodbyePermission>,
}

impl DiscoverySocket {
    async fn goodbye(&self, config: &Config) -> io::Result<()> {
        for (target, usn) in config.targets() {
            let packet = config.notify(&target, &usn, false);
            let deadline = tokio::time::Instant::now() + SEND_TIMEOUT;
            let send = async {
                loop {
                    self.socket.writable().await?;
                    let result = if self.network.is_cancelled() {
                        let Some(allowed) = self.goodbye.clone() else {
                            return Ok(false);
                        };
                        // Keep the Binder check and nonblocking send together.
                        // A timed-out check cannot keep the socket open or send
                        // a late packet after its caller has withdrawn.
                        let socket = Arc::downgrade(&self.socket);
                        let peer = config.announce_to;
                        let packet = packet.clone();
                        let expired = CancellationToken::new();
                        let _guard = expired.clone().drop_guard();
                        let sent = tokio::task::spawn_blocking(move || {
                            if !allowed()
                                || expired.is_cancelled()
                                || tokio::time::Instant::now() >= deadline
                            {
                                return None;
                            }
                            Some(socket.upgrade()?.try_send_to(packet.as_bytes(), peer))
                        })
                        .await
                        .map_err(io::Error::other)?;
                        let Some(sent) = sent else { return Ok(false) };
                        sent
                    } else {
                        self.socket
                            .try_send_to(packet.as_bytes(), config.announce_to)
                    };
                    match result {
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                        Err(error) => return Err(error),
                        Ok(_) => return Ok(true),
                    }
                }
            };
            if !tokio::time::timeout_at(deadline, send)
                .await
                .map_err(|_| io::ErrorKind::TimedOut)??
            {
                break;
            }
        }
        Ok(())
    }

    // Also fence each send in a batch and each delayed search response.
    async fn send_to(&self, bytes: &[u8], peer: SocketAddr) -> io::Result<usize> {
        self.send(self.socket.send_to(bytes, peer)).await
    }

    async fn send(&self, operation: impl Future<Output = io::Result<usize>>) -> io::Result<usize> {
        tokio::select! {
            biased;
            () = self.activity.cancelled() => Err(io::ErrorKind::Interrupted.into()),
            sent = tokio::time::timeout(SEND_TIMEOUT, operation) => {
                sent.map_err(|_| io::ErrorKind::TimedOut)?
            }
        }
    }
}

async fn announce(socket: &DiscoverySocket, config: &Config, alive: bool) -> io::Result<()> {
    for (target, usn) in config.targets() {
        socket
            .send_to(
                config.notify(&target, &usn, alive).as_bytes(),
                config.announce_to,
            )
            .await?;
    }
    Ok(())
}

async fn run(
    socket: DiscoverySocket,
    config: Config,
    rename: Arc<tokio::sync::Notify>,
) -> io::Result<()> {
    let socket = Arc::new(socket);
    let mut interval = tokio::time::interval(config.announce_every);
    // The first tick is at once, and start already announced.
    interval.tick().await;
    let mut answers = JoinSet::new();
    let random = RandomState::new();
    let mut buffer = [0; DATAGRAM_BYTES];
    let result = loop {
        tokio::select! {
            () = socket.activity.cancelled() => break Ok(()),
            _ = rename.notified() => {
                if let Err(error)=announce(&socket,&config,false).await {break Err(error)}
                if let Err(error)=announce(&socket,&config,true).await {break Err(error)}
            }
            _ = interval.tick() => {
                if let Err(error) = announce(&socket, &config, true).await {
                    break Err(error);
                }
            }
            Some(answered) = answers.join_next(), if !answers.is_empty() => {
                if let Ok(Err(error)) = answered {
                    tracing::debug!(%error, "an SSDP answer could not be sent");
                }
            }
            received = socket.socket.recv_from(&mut buffer), if answers.len() < PENDING_ANSWER_LIMIT => {
                let (length, from) = match received {
                    Ok(received) => received,
                    Err(error) => {
                        break Err(error);
                    }
                };
                let Some(search) = parse_search(&buffer[..length]) else {
                    continue;
                };
                let replies: Vec<String> = config
                    .targets()
                    .into_iter()
                    .filter(|(target, _)| search.target == "ssdp:all" || *target == search.target)
                    .map(|(target, usn)| config.answer(&target, &usn))
                    .collect();
                if replies.is_empty() {
                    continue;
                }
                let limit = search.mx.min(config.answer_delay_limit);
                let delay = if limit.is_zero() {
                    Duration::ZERO
                } else {
                    let millis = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
                    Duration::from_millis(random.hash_one((from, answers.len())) % millis)
                };
                let socket = Arc::clone(&socket);
                answers.spawn(async move {
                    tokio::time::sleep(delay).await;
                    for reply in replies {
                        socket.send_to(reply.as_bytes(), from).await?;
                    }
                    io::Result::Ok(())
                });
            }
        }
    };
    answers.shutdown().await;
    // Cancellation also interrupts a rename or periodic burst already in
    // progress. Only the goodbye may outlive ordinary discovery traffic.
    if !socket.activity.is_cancelled() {
        result?;
    }
    socket.goodbye(&config).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn stalled_datagram_fails_while_the_network_remains_authorized() {
        let socket = DiscoverySocket {
            socket: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            network: CancellationToken::new(),
            activity: CancellationToken::new(),
            goodbye: None,
        };
        let started = tokio::time::Instant::now();
        let result =
            tokio::time::timeout(Duration::from_secs(1), socket.send(std::future::pending()))
                .await
                .unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(started.elapsed(), SEND_TIMEOUT);
        assert!(!socket.network.is_cancelled());
    }

    #[tokio::test(start_paused = true)]
    async fn disable_interrupts_pending_sends_before_the_datagram_timeout() {
        let network = CancellationToken::new();
        let socket = DiscoverySocket {
            socket: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            activity: network.child_token(),
            network: network.clone(),
            goodbye: None,
        };
        let started = tokio::time::Instant::now();
        let (result, ()) = tokio::join!(
            biased;
            socket.send(std::future::pending()),
            async { socket.activity.cancel() }
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(!network.is_cancelled());
    }

    #[tokio::test]
    async fn delayed_authorization_cannot_send_after_goodbye_cancellation() {
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut config = Config::new("id".into(), "location".into(), Ipv4Addr::LOCALHOST);
        config.announce_to = peer.local_addr().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let ready = entered.clone();
        let (resume, wait) = std::sync::mpsc::channel();
        let wait = std::sync::Mutex::new(wait);
        let network = CancellationToken::new();
        network.cancel();
        let check: GoodbyePermission = Arc::new(move || {
            ready.notify_one();
            wait.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            true
        });
        let socket = DiscoverySocket {
            socket: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            activity: network.child_token(),
            network,
            goodbye: Some(check.clone()),
        };
        tokio::select! {
            () = entered.notified() => {},
            result = socket.goodbye(&config) => panic!("early goodbye {result:?}"),
        }
        resume.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while Arc::strong_count(&check) > 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            peer.try_recv_from(&mut [0; 1024]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[tokio::test]
    async fn only_authorized_goodbyes_survive_listener_retirement() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        for retire_after in [None, Some(1), Some(5)] {
            let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let mut config = Config::new("id".into(), "location".into(), Ipv4Addr::LOCALHOST);
            config.bind = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
            config.interface = None;
            config.announce_to = peer.local_addr().unwrap();
            let count = config.targets().len();
            let network = CancellationToken::new();
            let checks = AtomicUsize::new(0);
            let worker = Announcer::prepare(config, None)
                .unwrap()
                .activate_with_goodbye(
                    network.clone(),
                    Some(Arc::new(move || {
                        checks.fetch_add(1, Ordering::Relaxed) < retire_after.unwrap_or(0)
                    })),
                )
                .await
                .unwrap();
            let mut buffer = [0; DATAGRAM_BYTES];
            for _ in 0..2 * count {
                tokio::time::timeout(Duration::from_secs(1), peer.recv_from(&mut buffer))
                    .await
                    .unwrap()
                    .unwrap();
            }
            // A queued rename must not emit a fresh alive burst after Stop.
            worker.renamed();
            if retire_after.is_some() {
                network.cancel();
            }
            worker.stop().await.unwrap();
            for _ in 0..retire_after.unwrap_or(count) {
                let (size, _) =
                    tokio::time::timeout(Duration::from_secs(1), peer.recv_from(&mut buffer))
                        .await
                        .unwrap()
                        .unwrap();
                assert!(
                    std::str::from_utf8(&buffer[..size])
                        .unwrap()
                        .contains("NTS: ssdp:byebye")
                );
            }
            assert_eq!(
                peer.try_recv_from(&mut buffer).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
    }

    #[tokio::test]
    async fn network_loss_stops_discovery_without_a_goodbye() {
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut config = Config::new("id".into(), "location".into(), Ipv4Addr::LOCALHOST);
        config.bind = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
        config.interface = None;
        config.announce_to = peer.local_addr().unwrap();
        let network = CancellationToken::new();
        let prepared = Announcer::prepare(config.clone(), None).unwrap();
        let worker = prepared.activate(network.clone()).await.unwrap();
        let mut buffer = [0; DATAGRAM_BYTES];
        for _ in 0..2 * config.targets().len() {
            tokio::time::timeout(Duration::from_secs(1), peer.recv_from(&mut buffer))
                .await
                .unwrap()
                .unwrap();
        }
        worker.renamed();
        network.cancel();
        assert!(worker.lifetime().is_cancelled());
        tokio::time::timeout(Duration::from_secs(1), worker.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            peer.try_recv_from(&mut buffer).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let prepared = Announcer::prepare(config, None).unwrap();
        assert!(prepared.activate(network).await.is_err());
    }

    #[test]
    fn searches_parse_with_their_target_and_delay() {
        let search = b"M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 3\r\nST: ssdp:all\r\n\r\n";
        assert_eq!(
            parse_search(search),
            Some(Search {
                target: "ssdp:all".into(),
                mx: Duration::from_secs(3)
            })
        );
        let lowercase = b"m-search * HTTP/1.1\r\nman: ssdp:discover\r\nst: upnp:rootdevice\r\n\r\n";
        assert_eq!(parse_search(lowercase).unwrap().mx, Duration::ZERO);
        assert_eq!(parse_search(b"NOTIFY * HTTP/1.1\r\n\r\n"), None);
        assert_eq!(
            parse_search(b"M-SEARCH * HTTP/1.1\r\nMAN: \"other\"\r\nST: ssdp:all\r\n\r\n"),
            None
        );
        assert_eq!(parse_search(&[0xff, 0xfe]), None);
    }

    #[test]
    fn every_target_has_its_unique_service_name() {
        let config = Config::new(
            "4b1c0b2a-6f5e-4d3c-8b2a-1f0e9d8c7b6a".into(),
            "http://192.168.1.10:8642/dlna/description.xml".into(),
            Ipv4Addr::new(192, 168, 1, 10),
        );
        let targets = config.targets();
        assert_eq!(targets.len(), 5);
        assert!(targets.contains(&(
            "upnp:rootdevice".into(),
            "uuid:4b1c0b2a-6f5e-4d3c-8b2a-1f0e9d8c7b6a::upnp:rootdevice".into()
        )));
        let alive = config.notify(&targets[0].0, &targets[0].1, true);
        assert!(
            alive.contains("NTS: ssdp:alive\r\n")
                && alive.contains("LOCATION: http://192.168.1.10:8642/dlna/description.xml\r\n")
        );
        let byebye = config.notify(&targets[0].0, &targets[0].1, false);
        assert!(byebye.contains("NTS: ssdp:byebye\r\n") && !byebye.contains("LOCATION"));
    }
}
