// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Running the DLNA media server while the `dlna_enabled` setting is on:
//! SSDP starts when it turns on and says goodbye when it turns off or the
//! application shuts down, a rename announces it again, and subscribers'
//! events are sent every 2 seconds.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::time::{Duration, Instant};

use tokio::sync::{oneshot, watch};
use torrplay_dlna::network::{AddressError, advertised_address};
use torrplay_dlna::ssdp::{Announcer, Config};
use torrplay_server::{Discovery, MediaServerSetting};

/// How often subscribers' events are checked, which also bounds the rate
/// of `SystemUpdateID` events.
const EVENT_INTERVAL: Duration = Duration::from_secs(2);

/// How long announcing may fail before it is worth a warning. At startup,
/// the network is often not up yet.
const ANNOUNCE_GRACE: Duration = Duration::from_secs(10);

/// Follows `setting` until `stop`, starting and stopping the announcer of
/// the device `uuid` for an API listening on `listen`, announcing it again
/// when it is renamed, and running `events` every 2 seconds while it is on.
/// A start that fails, such as on a loopback listener or before the network
/// is up, tries again with the next change or event check, and warns once if
/// it keeps failing.
pub(crate) async fn supervise<F, Fut>(
    mut setting: watch::Receiver<MediaServerSetting>,
    status: watch::Sender<Discovery>,
    uuid: String,
    listen: SocketAddr,
    mut stop: oneshot::Receiver<()>,
    events: F,
) where
    F: Fn() -> Fut,
    Fut: Future<Output = ()>,
{
    // The announcer, the name it announced, and the address it advertises.
    let mut running = None;
    let mut delivery = None;
    let mut failures = AnnounceFailures::default();
    let mut interval = tokio::time::interval(EVENT_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let wanted = setting.borrow_and_update().clone();
        // Read each time: a network that comes up after the application, or
        // a new lease, changes which address televisions can reach.
        let address = if wanted.enabled {
            Some(read_address(listen).await)
        } else {
            None
        };
        reconcile(
            &mut running,
            &mut failures,
            &status,
            &wanted,
            address,
            |ip| {
                let location = format!("http://{ip}:{}/dlna/description.xml", listen.port());
                Config::new(uuid.clone(), location, ip)
            },
        )
        .await;
        if !wanted.enabled {
            delivery = None;
        }
        if !wait_for_refresh(
            &mut running,
            &status,
            &mut setting,
            &mut stop,
            &mut interval,
            &mut delivery,
            &events,
        )
        .await
        {
            break;
        }
    }
    drop(delivery);
    if let Some((announcer, _, _)) = running {
        stopped(announcer.stop().await);
    }
}

type Running = (Announcer, String, Ipv4Addr);

/// Keep at most one GENA batch in flight. It belongs to the HTTP service
/// and may outlive an SSDP worker, but never disable or shutdown.
async fn wait_for_refresh<Fut: Future<Output = ()>>(
    running: &mut Option<Running>,
    status: &watch::Sender<Discovery>,
    setting: &mut watch::Receiver<MediaServerSetting>,
    stop: &mut oneshot::Receiver<()>,
    interval: &mut tokio::time::Interval,
    delivery: &mut Option<Pin<Box<Fut>>>,
    events: &impl Fn() -> Fut,
) -> bool {
    let enabled = setting.borrow().enabled;
    loop {
        let ended = running.as_ref().map(|(worker, _, _)| worker.lifetime());
        tokio::select! {
            biased;
            _ = &mut *stop => return false,
            _ = async { if let Some(token) = ended { token.cancelled().await } }, if running.is_some() => {
                status.send_replace(Discovery::Failed);
                if let Some((worker, _, _)) = running.take() {
                    stopped(worker.stop().await);
                }
                // Wait for the next scheduled check instead of spinning on failure.
            }
            changed = setting.changed() => return changed.is_ok(),
            _ = async { if let Some(batch) = delivery.as_mut() { batch.await } }, if delivery.is_some() => {
                *delivery = None;
            }
            _ = interval.tick(), if enabled => {
                if delivery.is_none() {
                    *delivery = Some(Box::pin(events()));
                }
                return true;
            }
        }
    }
}

/// Apply one settings and address snapshot. Leave a running worker alone
/// during temporary lookup failures.
async fn reconcile(
    running: &mut Option<Running>,
    failures: &mut AnnounceFailures,
    status: &watch::Sender<Discovery>,
    wanted: &MediaServerSetting,
    address: Option<Result<Ipv4Addr, AddressError>>,
    config: impl FnOnce(Ipv4Addr) -> Config,
) {
    let moved = running.as_ref().is_some_and(|(_, _, advertised)| {
        address
            .as_ref()
            .is_some_and(|address| has_moved(*advertised, address))
    });
    if (!wanted.enabled || moved)
        && let Some((announcer, _, _)) = running.take()
    {
        stopped(announcer.stop().await);
    } else if let Some((worker, name, _)) = running.as_mut()
        && *name != wanted.name
    {
        worker.renamed();
        name.clone_from(&wanted.name);
    }
    if !wanted.enabled {
        *failures = AnnounceFailures::default();
    }
    if let Some(address) = address
        && running.is_none()
    {
        let eligible = address.is_ok();
        if eligible {
            status.send_replace(Discovery::Starting);
        }
        *running = start(address, failures, config)
            .await
            .map(|(announcer, address)| (announcer, wanted.name.clone(), address));
        status.send_replace(if running.is_some() {
            Discovery::Running
        } else if eligible {
            Discovery::Failed
        } else {
            Discovery::NoAddress
        });
    } else if !wanted.enabled {
        status.send_replace(Discovery::Disabled);
    }
}

/// The address to advertise, read off the async workers.
async fn read_address(listen: SocketAddr) -> Result<Ipv4Addr, AddressError> {
    tokio::task::spawn_blocking(move || advertised_address(listen))
        .await
        .unwrap_or_else(|error| Err(AddressError::NoRoute(std::io::Error::other(error))))
}

/// Whether an announcer on `advertised` should start again for what was `read`.
/// A failed read keeps it: a network that drops for a moment usually returns
/// with the same address, and televisions keep what they found.
fn has_moved(advertised: Ipv4Addr, read: &Result<Ipv4Addr, AddressError>) -> bool {
    matches!(read, Ok(address) if *address != advertised)
}

/// A run of failed attempts to announce, which warns once, after
/// [`ANNOUNCE_GRACE`], since attempts repeat every few seconds.
#[derive(Default)]
struct AnnounceFailures {
    since: Option<Instant>,
    warned: bool,
}

impl AnnounceFailures {
    /// Records a failure at `now`, and returns whether it should warn.
    fn failed(&mut self, now: Instant) -> bool {
        let since = *self.since.get_or_insert(now);
        let warn = !self.warned && now.duration_since(since) >= ANNOUNCE_GRACE;
        self.warned |= warn;
        warn
    }
}

async fn start(
    address: Result<Ipv4Addr, AddressError>,
    failures: &mut AnnounceFailures,
    config: impl FnOnce(Ipv4Addr) -> Config,
) -> Option<(Announcer, Ipv4Addr)> {
    let address = match address {
        Ok(address) => address,
        Err(error) => {
            if failures.failed(Instant::now()) {
                tracing::warn!(%error, "the DLNA media server is not announced");
            } else {
                tracing::debug!(%error, "the DLNA media server is not announced yet");
            }
            return None;
        }
    };
    let config = config(address);
    let location = config.location.clone();
    match Announcer::start(config).await {
        Ok(announcer) => {
            tracing::info!(%location, "the DLNA media server is announced");
            *failures = AnnounceFailures::default();
            Some((announcer, address))
        }
        Err(error) => {
            if failures.failed(Instant::now()) {
                tracing::warn!(%error, "the DLNA media server could not be announced");
            } else {
                tracing::debug!(%error, "the DLNA media server could not be announced yet");
            }
            None
        }
    }
}

fn stopped(result: std::io::Result<()>) {
    match result {
        Ok(()) => tracing::info!("the DLNA media server said goodbye"),
        Err(error) => tracing::warn!(%error, "the DLNA media server stopped with an error"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failing_to_announce_warns_once_after_the_grace() {
        let start = Instant::now();
        let mut failures = AnnounceFailures::default();
        assert!(!failures.failed(start), "the network may not be up yet");
        assert!(!failures.failed(start + ANNOUNCE_GRACE - Duration::from_secs(1)));
        assert!(failures.failed(start + ANNOUNCE_GRACE));
        assert!(
            !failures.failed(start + ANNOUNCE_GRACE * 2),
            "attempts repeat every few seconds"
        );
    }

    #[test]
    fn only_a_new_address_starts_the_announcer_again() {
        let at = Ipv4Addr::new(172, 17, 0, 1);
        assert!(has_moved(at, &Ok(Ipv4Addr::new(192, 168, 1, 233))));
        assert!(!has_moved(at, &Ok(at)));
        assert!(!has_moved(
            at,
            &Err(AddressError::NoRoute(std::io::Error::other("no route")))
        ));
    }

    #[tokio::test]
    async fn lookup_recovery_keeps_the_worker_until_the_address_changes() {
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let config = |ip| {
            let mut config = Config::new("test".into(), "location".into(), ip);
            config.interface = None;
            config.bind = "127.0.0.1:0".parse().unwrap();
            config.announce_to = peer.local_addr().unwrap();
            config
        };
        let mut running = None;
        let mut failures = AnnounceFailures::default();
        let status = watch::Sender::new(Discovery::Disabled);
        let mut wanted = MediaServerSetting {
            enabled: true,
            name: "TorrPlay".into(),
        };
        let first = Ipv4Addr::new(192, 168, 1, 10);
        let next = Ipv4Addr::new(192, 168, 1, 11);
        reconcile(
            &mut running,
            &mut failures,
            &status,
            &wanted,
            Some(Err(AddressError::NoIpv4)),
            config,
        )
        .await;
        assert_eq!(*status.borrow(), Discovery::NoAddress);
        reconcile(
            &mut running,
            &mut failures,
            &status,
            &wanted,
            Some(Ok(first)),
            config,
        )
        .await;
        let worker = running.as_ref().unwrap().0.lifetime();
        assert_eq!(*status.borrow(), Discovery::Running);
        for read in [Err(AddressError::NoIpv4), Ok(first)] {
            wanted.name.push('!');
            reconcile(
                &mut running,
                &mut failures,
                &status,
                &wanted,
                Some(read),
                config,
            )
            .await;
            assert_eq!(*status.borrow(), Discovery::Running);
            assert!(!worker.is_cancelled());
            assert_eq!(running.as_ref().unwrap().1, wanted.name);
        }
        reconcile(
            &mut running,
            &mut failures,
            &status,
            &wanted,
            Some(Ok(next)),
            config,
        )
        .await;
        assert!(worker.is_cancelled());
        assert_eq!(running.as_ref().unwrap().2, next);
        assert_eq!(*status.borrow(), Discovery::Running);
        wanted.enabled = false;
        reconcile(&mut running, &mut failures, &status, &wanted, None, config).await;
        assert!(running.is_none());
        assert_eq!(*status.borrow(), Discovery::Disabled);
    }

    #[tokio::test]
    async fn worker_exit_and_stop_interrupt_a_stalled_notification_wait() {
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ip = Ipv4Addr::LOCALHOST;
        let mut config = Config::new("test".into(), "location".into(), ip);
        config.interface = None;
        config.bind = "127.0.0.1:0".parse().unwrap();
        config.announce_to = peer.local_addr().unwrap();
        let network = tokio_util::sync::CancellationToken::new();
        let worker = Announcer::prepare(config, None)
            .unwrap()
            .activate(network.clone())
            .await
            .unwrap();
        let mut running = Some((worker, "TV".to_owned(), ip));
        let (_setting, mut watched) = watch::channel(MediaServerSetting {
            enabled: true,
            name: "TV".into(),
        });
        let (status, mut observed) = watch::channel(Discovery::Running);
        let (stop, mut stopped) = oneshot::channel();
        let (entered, started) = oneshot::channel();
        let (hold, stalled) = oneshot::channel::<()>();
        let mut delivery = Some(Box::pin(async move {
            entered.send(()).unwrap();
            let _ = stalled.await;
        }));
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.tick().await;
        let watch = wait_for_refresh(
            &mut running,
            &status,
            &mut watched,
            &mut stopped,
            &mut interval,
            &mut delivery,
            &|| panic!("overlapping delivery"),
        );
        let check = async {
            started.await.unwrap();
            network.cancel();
            observed
                .wait_for(|value| *value == Discovery::Failed)
                .await
                .unwrap();
            assert!(!hold.is_closed());
            stop.send(()).unwrap();
        };
        let (refresh, ()) =
            tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(watch, check) })
                .await
                .unwrap();
        assert!(!refresh);
        assert!(running.is_none());
        drop(delivery);
        assert!(hold.is_closed());
    }

    #[tokio::test]
    async fn toggling_on_loopback_announces_nothing_and_stops_promptly() {
        let (setting, watched) = watch::channel(MediaServerSetting {
            enabled: false,
            name: "TorrPlay".into(),
        });
        let (stop, stopped) = oneshot::channel();
        let (status, mut observed) = watch::channel(Discovery::Disabled);
        let task = tokio::spawn(supervise(
            watched,
            status,
            "4b1c0b2a-6f5e-4d3c-8b2a-1f0e9d8c7b6a".into(),
            "127.0.0.1:8642".parse().unwrap(),
            stopped,
            || async {},
        ));
        for (enabled, name) in [
            (true, "TorrPlay"),
            (true, "Living room"),
            (false, "Den"),
            (true, "Den"),
        ] {
            setting
                .send(MediaServerSetting {
                    enabled,
                    name: name.into(),
                })
                .unwrap();
            let expected = if enabled {
                Discovery::NoAddress
            } else {
                Discovery::Disabled
            };
            tokio::time::timeout(
                Duration::from_secs(2),
                observed.wait_for(|value| *value == expected),
            )
            .await
            .expect("the supervisor reports the loopback status")
            .expect("the supervisor remains alive");
        }
        stop.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the supervisor stops")
            .expect("the supervisor does not panic");
    }
}
