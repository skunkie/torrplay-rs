// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Tracker opt-in through the executable and streaming API on loopback.

#![cfg(unix)]

mod common;
mod process;

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use anyhow::{Context, ensure};
use axum::Router;
use axum::http::{HeaderMap, header};
use axum::response::Redirect;
use axum::routing::get;
use common::{bounded, eventually, json, upload_form};
use process::Process;
use reqwest::StatusCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use torrplay::LogFormat;
use torrplay_engine::test_support::Seeder;
use torrplay_fixtures::{FixtureSpec, Metainfo, catalog, generator};

struct Tracker {
    announces: mpsc::UnboundedReceiver<HeaderMap>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
}

impl Tracker {
    fn serve(listener: TcpListener, peers: &[SocketAddrV4]) -> Self {
        Self::serve_at_interval(listener, peers, 60)
    }

    fn serve_at_interval(listener: TcpListener, peers: &[SocketAddrV4], seconds: u64) -> Self {
        Self::serve_with_intervals(listener, peers, seconds, None)
    }

    fn serve_with_intervals(
        listener: TcpListener,
        peers: &[SocketAddrV4],
        seconds: u64,
        minimum_seconds: Option<u64>,
    ) -> Self {
        let mut body = format!("d8:intervali{seconds}e").into_bytes();
        if let Some(minimum) = minimum_seconds {
            body.extend_from_slice(format!("12:min intervali{minimum}e").as_bytes());
        }
        body.extend_from_slice(format!("5:peers{}:", peers.len() * 6).as_bytes());
        for peer in peers {
            body.extend_from_slice(&peer.ip().octets());
            body.extend_from_slice(&peer.port().to_be_bytes());
        }
        body.push(b'e');
        let (record, announces) = mpsc::unbounded_channel();
        let router = Router::new().route(
            "/announce",
            get(move |headers: HeaderMap| {
                let _ = record.send(headers);
                let body = body.clone();
                async move { body }
            }),
        );
        Self::start(listener, router, announces)
    }

    fn start(
        listener: TcpListener,
        router: Router,
        announces: mpsc::UnboundedReceiver<HeaderMap>,
    ) -> Self {
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
        });
        Self {
            announces,
            stop,
            task,
        }
    }

    async fn next_announce(&mut self) -> anyhow::Result<()> {
        self.next_announce_headers().await.map(drop)
    }

    async fn next_announce_headers(&mut self) -> anyhow::Result<HeaderMap> {
        bounded("tracker announce", self.announces.recv())
            .await?
            .context("tracker stopped")
    }

    async fn expect_quiet(&mut self) {
        self.expect_quiet_for(Duration::from_millis(200)).await;
    }

    async fn expect_quiet_for(&mut self, duration: Duration) {
        assert!(
            timeout(duration, self.announces.recv()).await.is_err(),
            "tracker received an unexpected announce"
        );
    }

    async fn stop(self) -> anyhow::Result<()> {
        let _ = self.stop.send(());
        bounded("tracker shutdown", self.task).await???;
        Ok(())
    }
}

/// Serves one metadata block after the test releases it. librqbit seeders
/// withhold private metadata, so the fixture peer supplies it separately
/// from the real seeder that serves the file's pieces.
async fn serve_metadata(
    listener: TcpListener,
    metainfo: Metainfo,
    requested: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
) -> anyhow::Result<()> {
    let prefix = b"4:info";
    let start = metainfo
        .bytes
        .windows(prefix.len())
        .position(|part| part == prefix)
        .context("fixture has an info dictionary")?
        + prefix.len();
    let info = &metainfo.bytes[start..metainfo.bytes.len() - 1];
    ensure!(info.len() < 16_384, "fixture fits in one metadata block");
    let (mut socket, _) = listener.accept().await?;
    let mut handshake = [0; 68];
    socket.read_exact(&mut handshake).await?;
    assert_eq!(&handshake[28..48], &metainfo.info_hash);
    handshake[48..].fill(42);
    socket.write_all(&handshake).await?;
    metadata_message(
        &mut socket,
        0,
        format!("d1:md11:ut_metadatai3ee13:metadata_sizei{}ee", info.len()).as_bytes(),
    )
    .await?;
    loop {
        let len = usize::try_from(socket.read_u32().await?)?;
        ensure!(len <= 1024, "oversized fixture peer message");
        let mut message = vec![0; len];
        socket.read_exact(&mut message).await?;
        if message.starts_with(&[20, 3]) {
            break;
        }
    }
    let _ = requested.send(());
    release.await?;
    let mut block = format!("d8:msg_typei1e5:piecei0e10:total_sizei{}ee", info.len()).into_bytes();
    block.extend_from_slice(info);
    // Keep the connection open until the metadata reader consumes the response.
    metadata_message(&mut socket, 3, &block).await?;
    tokio::io::copy(&mut socket, &mut tokio::io::sink()).await?;
    Ok(())
}

async fn metadata_message(socket: &mut TcpStream, id: u8, payload: &[u8]) -> anyhow::Result<()> {
    let mut message = u32::try_from(payload.len() + 2)?.to_be_bytes().to_vec();
    message.extend_from_slice(&[20, id]);
    message.extend_from_slice(payload);
    socket.write_all(&message).await?;
    Ok(())
}

async fn create_magnet(
    process: &Process,
    spec: &FixtureSpec,
    metainfo: &Metainfo,
    trackers: &[&str],
) -> anyhow::Result<String> {
    let mut magnet = spec.magnet_uri(&metainfo.info_hash);
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for tracker in trackers {
        query.append_pair("tr", tracker);
    }
    magnet.push('&');
    magnet.push_str(&query.finish());
    let created = process
        .client()
        .post(process.url("/api/v1/torrents"))
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "magnet_uri": magnet
            })
            .to_string(),
        )
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    Ok(json(created).await?["links"]["self"]
        .as_str()
        .context("torrent link")?
        .to_owned())
}

async fn assert_stream(process: &Process, path: &str, spec: &FixtureSpec) -> anyhow::Result<()> {
    let files = json(
        process
            .client()
            .get(process.url(&format!("{path}/files")))
            .send()
            .await?
            .error_for_status()?,
    )
    .await?;
    let content = files["items"][0]["links"]["content"]
        .as_str()
        .context("content link")?;
    let response = process
        .client()
        .get(process.url(content))
        .header("range", "bytes=0-16383")
        .timeout(Duration::from_secs(10))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    let body = response.bytes().await?;
    assert_eq!(body.len(), 16_384);
    assert_eq!(generator::first_mismatch(spec.seed, 0, &body), None);
    Ok(())
}

async fn exercise(private: bool, magnet: bool) -> anyhow::Result<()> {
    let spec = catalog::single_small();
    let primary_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let primary_url = format!("http://{}/announce", primary_listener.local_addr()?);
    let extra_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let extra_url = format!("http://{}/announce", extra_listener.local_addr()?);
    let metainfo = if private {
        spec.private_metainfo_announcing(&primary_url)
    } else {
        spec.metainfo_announcing(&primary_url)
    };
    let seeder = Seeder::start(&spec, &metainfo.bytes).await?;
    let SocketAddr::V4(seeder_address) = seeder.addr else {
        anyhow::bail!("expected an IPv4 seeder");
    };
    let mut peers = if private {
        vec![seeder_address]
    } else {
        Vec::new()
    };
    let metadata = if magnet {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let SocketAddr::V4(peer) = listener.local_addr()? else {
            anyhow::bail!("expected an IPv4 metadata peer");
        };
        peers.push(peer);
        let (requested, seen) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let task = tokio::spawn(serve_metadata(
            listener,
            metainfo.clone(),
            requested,
            released,
        ));
        Some((seen, release, task))
    } else {
        None
    };

    let mut primary = Tracker::serve(primary_listener, &peers);
    let mut extra = Tracker::serve(extra_listener, &[seeder_address]);
    let dir = tempfile::tempdir()?;
    let mut process = Process::start_with_args(
        dir.path(),
        Ipv4Addr::LOCALHOST,
        0,
        LogFormat::Json,
        "info",
        &[
            "--additional-tracker",
            &extra_url,
            "--additional-tracker",
            &primary_url,
        ],
    )
    .await?;
    let result = async {
        let path = if let Some((seen, release, task)) = metadata {
            // Metadata still resolves through the supported second source.
            // Private playback must keep using that tracker after verification.
            let trackers: &[&str] = if private {
                &["ws://127.0.0.1:1/announce", &primary_url]
            } else {
                &[&primary_url]
            };
            let path = create_magnet(&process, &spec, &metainfo, trackers).await?;
            primary.next_announce().await?;
            bounded("magnet metadata request", seen).await??;
            let state = json(process.client().get(process.url(&path)).send().await?).await?;
            assert_eq!(state["observed_state"], "retrieving_metadata");
            extra.expect_quiet().await;
            release
                .send(())
                .map_err(|()| anyhow::anyhow!("metadata peer stopped"))?;
            bounded("metadata peer shutdown", task).await???;
            eventually("verified metadata", async || {
                let torrent = json(process.client().get(process.url(&path)).send().await?).await?;
                Ok(torrent["name"].as_str().map(|_| ()))
            })
            .await?;
            path
        } else {
            let (content_type, body) = upload_form(&metainfo.bytes);
            let response = process
                .client()
                .post(process.url("/api/v1/torrents"))
                .header("content-type", content_type)
                .body(body)
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::CREATED);
            json(response).await?["links"]["self"]
                .as_str()
                .context("torrent link")?
                .to_owned()
        };

        if private {
            primary.next_announce().await?;
        } else {
            extra.next_announce().await?;
        }
        assert_stream(&process, &path, &spec).await?;
        if private {
            extra.expect_quiet().await;
        } else {
            // A configured copy of the source URL must share its existing worker.
            // The lookup announce for a magnet was already consumed before resume.
            primary.next_announce().await?;
            primary.expect_quiet().await;
        }
        anyhow::Ok(())
    }
    .await;
    process.terminate().await?;
    if private {
        assert!(extra.announces.try_recv().is_err());
    }
    seeder.stop().await;
    tokio::try_join!(primary.stop(), extra.stop())?;
    result
}

#[tokio::test]
async fn public_magnets_use_the_opt_in_tracker_after_metadata_verifies() -> anyhow::Result<()> {
    exercise(false, true).await
}

#[tokio::test]
async fn private_magnets_stream_without_announcing_to_the_opt_in_tracker() -> anyhow::Result<()> {
    exercise(true, true).await
}

#[tokio::test]
async fn public_uploads_can_stream_using_the_opt_in_tracker() -> anyhow::Result<()> {
    exercise(false, false).await
}

#[tokio::test]
async fn private_uploads_stream_without_announcing_to_the_opt_in_tracker() -> anyhow::Result<()> {
    exercise(true, false).await
}

async fn patch_trackers(
    process: &Process,
    trackers: serde_json::Value,
) -> anyhow::Result<reqwest::Response> {
    let path = process.url("/api/v1/settings");
    let current = process
        .client()
        .get(&path)
        .send()
        .await?
        .error_for_status()?;
    let etag = current.headers().get("etag").context("settings ETag")?;
    Ok(process
        .client()
        .patch(path)
        .header("content-type", "application/merge-patch+json")
        .header("if-match", etag)
        .body(serde_json::json!({ "additional_trackers": trackers }).to_string())
        .send()
        .await?)
}

async fn next_udp_announce(socket: &UdpSocket) -> anyhow::Result<()> {
    let mut packet = [0; 1024];
    loop {
        let (length, client) = socket.recv_from(&mut packet).await?;
        let header = packet
            .get(..length)
            .and_then(|data| data.get(8..16))
            .context("UDP tracker request header")?;
        let action = u32::from_be_bytes(header[..4].try_into()?);
        let mut response = header.to_vec();
        match action {
            0 => response.extend_from_slice(&1_u64.to_be_bytes()),
            1 => {
                response.extend_from_slice(&60_u32.to_be_bytes());
                response.extend_from_slice(&[0; 8]);
            }
            _ => anyhow::bail!("unexpected UDP tracker action {action}"),
        }
        socket.send_to(&response, client).await?;
        if action == 1 {
            return Ok(());
        }
    }
}

#[tokio::test]
async fn udp_aliases_share_discovery_and_preserve_running_workers() -> anyhow::Result<()> {
    let source = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let additional = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let newly_added = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let source_endpoint = format!("udp://{}", source.local_addr()?);
    let additional_endpoint = format!("udp://{}", additional.local_addr()?);
    let source_alias = format!("{source_endpoint}/other?x=1");
    let metainfo = catalog::single_small().metainfo_announcing(&format!(
        "udp://fixture-user:fixture-pass@{}/announce",
        source.local_addr()?
    ));
    let dir = tempfile::tempdir()?;
    let mut process =
        Process::start(dir.path(), Ipv4Addr::LOCALHOST, 0, LogFormat::Json, "info").await?;
    let result = async {
        patch_trackers(
            &process,
            serde_json::json!([source_alias, format!("{additional_endpoint}/announce")]),
        )
        .await?
        .error_for_status()?;
        let (content_type, body) = upload_form(&metainfo.bytes);
        let response = process
            .client()
            .post(process.url("/api/v1/torrents"))
            .header("content-type", content_type)
            .body(body)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::CREATED);
        bounded("source UDP announce", next_udp_announce(&source)).await??;
        bounded("additional UDP announce", next_udp_announce(&additional)).await??;
        assert!(
            timeout(Duration::from_millis(250), next_udp_announce(&source))
                .await
                .is_err(),
            "the source and configured UDP alias must share one worker"
        );

        patch_trackers(
            &process,
            serde_json::json!([
                source_alias,
                format!("{additional_endpoint}/other?x=2"),
                format!("udp://{}/announce", newly_added.local_addr()?),
            ]),
        )
        .await?
        .error_for_status()?;
        // A new announce confirms the torrent has processed the same update.
        bounded("new UDP tracker announce", async {
            tokio::select! {
                result = next_udp_announce(&newly_added) => result,
                result = next_udp_announce(&additional) => {
                    result?;
                    anyhow::bail!("an ignored path or query change restarted the UDP worker");
                }
            }
        })
        .await??;
        assert!(
            timeout(Duration::from_millis(250), next_udp_announce(&additional))
                .await
                .is_err(),
            "an ignored path or query change must not restart the UDP worker"
        );
        anyhow::Ok(())
    }
    .await;
    process.terminate().await?;
    result
}

#[tokio::test]
async fn private_upload_keeps_noncanonical_source_tracker_secrets_out_of_trace()
-> anyhow::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let metainfo = catalog::single_small().private_metainfo_announcing(&format!(
        "http:{}/announce?passkey=synthetic-source-secret",
        listener.local_addr()?
    ));
    let dir = tempfile::tempdir()?;
    let mut process = Process::start_with_args(
        dir.path(),
        Ipv4Addr::LOCALHOST,
        0,
        LogFormat::Json,
        "info",
        &["--log-filter", "info,librqbit=trace"],
    )
    .await?;
    let result = async {
        let (content_type, body) = upload_form(&metainfo.bytes);
        let response = process
            .client()
            .post(process.url("/api/v1/torrents"))
            .header("content-type", content_type)
            .body(body)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::CREATED);
        process.wait_for_log("Torrent metadata:").await?;
        assert!(!process.stderr().await.contains("synthetic-source-secret"));
        anyhow::Ok(())
    }
    .await;
    process.terminate().await?;
    result
}

#[tokio::test]
async fn saving_tracker_settings_updates_a_running_public_torrent() -> anyhow::Result<()> {
    let spec = catalog::single_small();
    let primary_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let primary_url = format!("http://{}/announce", primary_listener.local_addr()?);
    let extra_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let extra_url = format!("http://{}/announce", extra_listener.local_addr()?);
    let metainfo = spec.metainfo_announcing(&primary_url);
    let seeder = Seeder::start(&spec, &metainfo.bytes).await?;
    let SocketAddr::V4(seeder_address) = seeder.addr else {
        anyhow::bail!("expected an IPv4 seeder");
    };
    let mut primary = Tracker::serve_at_interval(primary_listener, &[], 5);
    let mut extra = Tracker::serve_at_interval(extra_listener, &[seeder_address], 5);
    let dir = tempfile::tempdir()?;
    let mut process =
        Process::start(dir.path(), Ipv4Addr::LOCALHOST, 0, LogFormat::Json, "info").await?;
    let result = async {
        let (content_type, body) = upload_form(&metainfo.bytes);
        let created = process
            .client()
            .post(process.url("/api/v1/torrents"))
            .header("content-type", content_type)
            .body(body)
            .send()
            .await?;
        assert_eq!(created.status(), StatusCode::CREATED);
        let torrent = json(created).await?;
        let path = torrent["links"]["self"].as_str().context("torrent link")?;
        primary.next_announce().await?;
        extra.expect_quiet().await;

        let trackers = serde_json::json!([extra_url]);
        let response = patch_trackers(&process, trackers.clone()).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json(response).await?["additional_trackers"], trackers);
        extra.next_announce().await?;
        assert_stream(&process, path, &spec).await?;

        let invalid = patch_trackers(&process, serde_json::json!([extra_url, extra_url])).await?;
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        extra.next_announce().await?;

        let response = patch_trackers(&process, serde_json::Value::Null).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            json(response).await?["additional_trackers"],
            serde_json::json!([])
        );
        extra.expect_quiet_for(Duration::from_millis(5250)).await;
        while primary.announces.try_recv().is_ok() {}
        primary.next_announce().await?;

        // Save a setting with no live tracker so the restart verifies the persisted list.
        let response =
            patch_trackers(&process, serde_json::json!(["http://127.0.0.1:1/announce"])).await?;
        assert_eq!(response.status(), StatusCode::OK);
        anyhow::Ok(())
    }
    .await;
    process.terminate().await?;
    seeder.stop().await;
    tokio::try_join!(primary.stop(), extra.stop())?;
    result?;

    let mut restarted =
        Process::start(dir.path(), Ipv4Addr::LOCALHOST, 0, LogFormat::Json, "info").await?;
    let response = restarted
        .client()
        .get(restarted.url("/api/v1/settings"))
        .send()
        .await;
    restarted.terminate().await?;
    assert_eq!(
        json(response?.error_for_status()?).await?["additional_trackers"],
        serde_json::json!(["http://127.0.0.1:1/announce"])
    );
    Ok(())
}

#[tokio::test]
async fn cli_override_is_reported_and_tracker_secrets_stay_out_of_logs() -> anyhow::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let tracker_url = format!(
        "http://{}/fixture-path-secret/announce?passkey=fixture-query-secret",
        listener.local_addr()?,
    );
    let (stop, stopped) = oneshot::channel();
    let tracker = tokio::spawn(async move {
        let reason = "fixture-query-secret";
        let response = format!("d14:failure reason{}:{}e", reason.len(), reason);
        let router = Router::new().route(
            "/fixture-path-secret/announce",
            get(move || async move { response }),
        );
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
    });

    let dir = tempfile::tempdir()?;
    let mut process = Process::start_with_args(
        dir.path(),
        Ipv4Addr::LOCALHOST,
        0,
        LogFormat::Json,
        "info",
        &[
            "--log-filter",
            "info,librqbit_tracker_comms=trace",
            "--additional-tracker",
            &tracker_url,
        ],
    )
    .await?;
    let result = async {
        let settings = json(
            process
                .client()
                .get(process.url("/api/v1/settings"))
                .send()
                .await?
                .error_for_status()?,
        )
        .await?;
        assert_eq!(settings["overrides"]["additional_trackers"], true);
        assert_eq!(settings["additional_trackers"], serde_json::json!([]));
        assert!(!settings.to_string().contains("fixture-query-secret"));
        let saved = serde_json::json!(["http://127.0.0.1:1/announce"]);
        let response = json(
            patch_trackers(&process, saved.clone())
                .await?
                .error_for_status()?,
        )
        .await?;
        assert_eq!(response["additional_trackers"], saved);
        assert_eq!(response["overrides"]["additional_trackers"], true);

        let metainfo = catalog::single_small().metainfo();
        let (content_type, body) = upload_form(&metainfo.bytes);
        let response = process
            .client()
            .post(process.url("/api/v1/torrents"))
            .header("content-type", content_type)
            .body(body)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::CREATED);
        process
            .wait_for_log("error calling tracker: tracker returned a failure response")
            .await?;
        let logs = process.stderr().await;
        assert!(!logs.contains("fixture-path-secret"));
        assert!(!logs.contains("fixture-query-secret"));
        anyhow::Ok(())
    }
    .await;
    process.terminate().await?;
    let _ = stop.send(());
    bounded("tracker shutdown", tracker).await???;
    result
}

#[tokio::test]
async fn http_tracker_redirects_omit_referer_and_zero_intervals_are_bounded() -> anyhow::Result<()>
{
    assert_http_tracker_redirect_and_interval(0, None, 5).await
}

#[tokio::test]
async fn http_tracker_preserves_a_regular_interval_above_its_minimum() -> anyhow::Result<()> {
    assert_http_tracker_redirect_and_interval(60, Some(5), 60).await
}

#[tokio::test]
async fn http_tracker_honors_a_minimum_above_its_regular_interval() -> anyhow::Result<()> {
    assert_http_tracker_redirect_and_interval(10, Some(20), 20).await
}

async fn assert_http_tracker_redirect_and_interval(
    seconds: u64,
    minimum_seconds: Option<u64>,
    expected_seconds: u64,
) -> anyhow::Result<()> {
    let target_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let target_url = format!("http://{}/announce", target_listener.local_addr()?);
    let mut target = Tracker::serve_with_intervals(target_listener, &[], seconds, minimum_seconds);

    let tracker_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let tracker_url = format!(
        "http://{}/fixture-path/announce?passkey=synthetic-token",
        tracker_listener.local_addr()?,
    );
    let (record, announces) = mpsc::unbounded_channel();
    let redirect = Redirect::temporary(&target_url);
    let router = Router::new().route(
        "/fixture-path/announce",
        get(move |headers: HeaderMap| {
            let _ = record.send(headers);
            let redirect = redirect.clone();
            async move { redirect }
        }),
    );
    let mut tracker = Tracker::start(tracker_listener, router, announces);

    let dir = tempfile::tempdir()?;
    let mut process = Process::start_with_args(
        dir.path(),
        Ipv4Addr::LOCALHOST,
        0,
        LogFormat::Json,
        "info",
        &[
            "--log-filter",
            "info,librqbit_tracker_comms=debug",
            "--additional-tracker",
            &tracker_url,
        ],
    )
    .await?;
    let result = async {
        let metainfo = catalog::single_small().metainfo();
        let (content_type, body) = upload_form(&metainfo.bytes);
        let response = process
            .client()
            .post(process.url("/api/v1/torrents"))
            .header("content-type", content_type)
            .body(body)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::CREATED);
        tracker.next_announce().await?;
        let headers = target.next_announce_headers().await?;
        assert!(!headers.contains_key(header::REFERER));
        tracker.expect_quiet().await;
        process
            .wait_for_log(&format!(
                "sleeping for {expected_seconds}s after calling tracker"
            ))
            .await?;
        anyhow::Ok(())
    }
    .await;
    process.terminate().await?;
    tokio::try_join!(tracker.stop(), target.stop())?;
    result
}
