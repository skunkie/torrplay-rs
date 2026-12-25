// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use torrplay::{
    Config, LogControl, LogFiles, LogFormat, LogLevel, Run, ServeOptions, ShutdownTimings,
    StopRequests,
};
use torrplay_store::Store;

use crate::gate::{Gate, nonce};

// Android can replace the service and its Tokio runtime without replacing
// the process. The run ID, log writer and cumulative engine counters live together.
struct ProcessState {
    directory: PathBuf,
    run: Run,
    engine_totals: torrplay_engine::EngineTotals,
    control: LogControl,
    files: Option<LogFiles>,
}

fn process_state(directory: &Path, level: LogLevel) -> anyhow::Result<&'static ProcessState> {
    static PROCESS: OnceLock<ProcessState> = OnceLock::new();
    let process = PROCESS.get_or_init(|| {
        let run = Run::draw();
        let opened = LogFiles::open(&directory.join("logs"))
            .inspect_err(|error| {
                eprintln!("TorrPlay could not open the log files: {error}");
            })
            .ok();
        let files = opened.as_ref().map(|(files, _)| files.clone());
        let control = torrplay::init_logging(level, None, LogFormat::Json, &run, opened);
        ProcessState {
            directory: directory.to_owned(),
            run,
            engine_totals: Default::default(),
            control,
            files,
        }
    });
    anyhow::ensure!(
        process.directory == directory,
        "Android data directory changed within one process"
    );
    process.control.set_level(level);
    Ok(process)
}

pub async fn run(
    data: PathBuf,
    interface: Option<String>,
    stop: CancellationToken,
    started: impl FnOnce(u16, String, Arc<Gate>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    let secret = nonce()?;
    let mut gate = Gate::new(&secret)?;
    let config = Config {
        data_dir: Some(data.clone()),
        peer_port: 0,
        dht: !cfg!(test),
        ..Config::default()
    };
    let directory = data.clone();
    let (store, contents, process, folder) = tokio::task::spawn_blocking(move || {
        // Process death skips destructors. Reuse the empty memory storage
        // directory across backend generations.
        let folder = directory.join("engine-session");
        std::fs::create_dir_all(&folder)?;
        let (store, contents) = Store::open(&directory)?;
        let process = process_state(&directory, contents.settings.explicit.effective().log_level)?;
        anyhow::Ok((store, contents, process, folder))
    })
    .await??;
    let mut engine = config.engine_config(&folder, &config.download_dir(&data));
    engine.start_suspended = true;
    // The upload limit bounds encoded bytes only. A multi-file torrent
    // repeats the root name for each path during preview and registration.
    engine.inspection_budget_bytes = Some(128 * 1024 * 1024);
    engine.bind_device = interface;
    #[cfg(test)]
    let engine = torrplay_engine::EngineConfig {
        network: torrplay_engine::NetworkConfig::isolated(vec![]),
        ..engine
    };
    let (engine, _run_guard) = process.engine_totals.new_engine(engine);
    gate.engine = Some(engine.clone());
    let gate = Arc::new(gate);
    let options = ServeOptions {
        private_api: Some(gate.clone()),
        run: process.run.clone(),
        log: Some(process.control.clone()),
        log_files: process.files.clone(),
        overrides: config.overrides(),
        ..Default::default()
    };
    let timings = ShutdownTimings {
        drain: Some(Duration::ZERO),
        ..Default::default()
    };
    started(port, secret, gate.clone())?;
    let result = Box::pin(torrplay::serve(
        listener,
        engine,
        store,
        contents,
        options,
        timings,
        StopRequests::new(stop.cancelled()),
    ))
    .await;
    gate.clear();
    tokio::task::spawn_blocking(|| process.control.flush()).await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn request(
        port: u16,
        secret: &str,
        route: &str,
        headers: &str,
    ) -> anyhow::Result<String> {
        request_body(port, secret, route, headers, "").await
    }

    async fn request_body(
        port: u16,
        secret: &str,
        route: &str,
        headers: &str,
        body: &str,
    ) -> anyhow::Result<String> {
        let mut connection = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        connection.write_all(format!("{route} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-TorrPlay-Bridge: {secret}\r\n{headers}Connection: close\r\n\r\n{body}").as_bytes()).await?;
        let mut text = String::new();
        connection.read_to_string(&mut text).await?;
        Ok(text)
    }

    async fn repeated_paths(
        port: u16,
        secret: &str,
        oversized: bool,
    ) -> anyhow::Result<Option<String>> {
        use std::fmt::Write;
        let mut meta = String::from("d4:infod5:filesl");
        let (files, length) = if oversized {
            (8192, 4096)
        } else {
            (200, 48 * 1024)
        };
        for n in 0..files {
            let size = usize::from(n != 0);
            write!(meta, "d6:lengthi{size}e4:pathl4:{n:04}ee")?;
        }
        write!(
            meta,
            "e4:name{length}:{}12:piece lengthi16384e6:pieces20:01234567890123456789ee",
            "x".repeat(length)
        )?;
        let mut content = None;
        for route in ["torrent-previews", "torrents"] {
            let retention = if route == "torrents" {
                "--test\r\nContent-Disposition: form-data; name=\"retention\"\r\n\r\ntemporary\r\n"
            } else {
                ""
            };
            let body = format!(
                "{retention}--test\r\nContent-Disposition: form-data; name=\"metainfo\"; filename=\"sample.torrent\"\r\nContent-Type: application/x-bittorrent\r\n\r\n{meta}\r\n--test--\r\n"
            );
            let headers = format!(
                "Content-Type: multipart/form-data; boundary=test\r\nContent-Length: {}\r\n",
                body.len()
            );
            let reply = request_body(
                port,
                secret,
                &format!("POST /api/v1/{route}"),
                &headers,
                &body,
            )
            .await?;
            if oversized {
                anyhow::ensure!(
                    reply.contains("unsupported-torrent") && reply.contains("inspection budget"),
                    "{route}: {}",
                    reply.chars().take(600).collect::<String>()
                );
                continue;
            }
            let json = response_json(&reply)?;
            if route == "torrent-previews" {
                anyhow::ensure!(json["file_count"] == files && json["files_truncated"] == true);
                continue;
            }
            let path = json["links"]["self"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing torrent link"))?;
            let mut next = Some(format!("{path}/files?page_size=200"));
            let mut seen = 0;
            while let Some(path) = next {
                let page = request(port, secret, &format!("GET {path}"), "").await?;
                let json = response_json(&page)?;
                let items = json["items"]
                    .as_array()
                    .ok_or_else(|| anyhow::anyhow!("missing file page"))?;
                anyhow::ensure!(!items.is_empty());
                for item in items {
                    if seen == 0 {
                        content = item["links"]["content"].as_str().map(str::to_owned);
                    }
                    anyhow::ensure!(item["path"][1] == format!("{seen:04}"));
                    seen += 1;
                }
                next = json["links"]["next"].as_str().map(str::to_owned);
            }
            anyhow::ensure!(seen == files);
        }
        Ok(content)
    }

    // An empty file exercises both the authenticated HEAD probe and the real
    // GET without needing any peer data. The player has only the grant URL.
    async fn passwordless_external_read(
        port: u16,
        secret: &str,
        gate: &Gate,
        content: &str,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(gate.foreground_session("first".into(), true));
        let ticket = gate
            .prepare_media()
            .ok_or_else(|| anyhow::anyhow!("no ticket"))?;
        let headers = format!(
            "X-TorrPlay-Grant: external\r\nX-TorrPlay-Session: first\r\nX-TorrPlay-Ticket: {ticket}\r\n"
        );
        let issued = request(port, secret, &format!("HEAD {content}"), &headers).await?;
        anyhow::ensure!(issued.starts_with("HTTP/1.1 204"), "{issued}");
        let mut player = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        let read = format!(
            "GET /android-media/{ticket} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        player.write_all(read.as_bytes()).await?;
        let mut response = String::new();
        player.read_to_string(&mut response).await?;
        anyhow::ensure!(gate.foreground_session("first".into(), false));
        anyhow::ensure!(response.starts_with("HTTP/1.1 200"), "{response}");
        Ok(())
    }

    fn response_json(response: &str) -> anyhow::Result<serde_json::Value> {
        anyhow::ensure!(
            response.starts_with("HTTP/1.1 2"),
            "{}",
            response.chars().take(500).collect::<String>()
        );
        let (_, body) = response
            .split_once("\r\n\r\n")
            .ok_or_else(|| anyhow::anyhow!("missing body"))?;
        anyhow::ensure!(body.len() <= 8 * 1024 * 1024);
        Ok(serde_json::from_str(body)?)
    }

    // The outer request timeout bounds polling of the asynchronous log writer.
    async fn check_logs(port: u16, secret: &str, previous: &str) -> anyhow::Result<()> {
        let system = request(port, secret, "GET /api/v1/system", "").await?;
        let run = system
            .split_once(r#""run_id":""#)
            .and_then(|(_, tail)| tail.split_once('"'))
            .map(|(id, _)| id)
            .ok_or_else(|| anyhow::anyhow!("missing system run ID"))?;
        let route = "GET /api/v1/log-records?contains=engine%20is%20ready";
        let denied = request(port, previous, route, "").await?;
        anyhow::ensure!(denied.starts_with("HTTP/1.1 403"));
        let expected = if previous.is_empty() { 1 } else { 2 };
        loop {
            let page = request(port, secret, route, "").await?;
            anyhow::ensure!(page.starts_with("HTTP/1.1 200"));
            if page.matches("the engine is ready").count() == expected {
                anyhow::ensure!(page.matches(run).count() == expected);
                anyhow::ensure!(
                    !page.contains(secret) && (previous.is_empty() || !page.contains(previous))
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if !previous.is_empty() {
            let settings = request(port, secret, "GET /api/v1/settings", "").await?;
            let tag = settings
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("etag").then(|| value.trim())
                })
                .ok_or_else(|| anyhow::anyhow!("missing settings ETag"))?;
            let body = r#"{"log_level":"debug"}"#;
            let headers = format!(
                "If-Match: {tag}\r\nContent-Type: application/merge-patch+json\r\nContent-Length: {}\r\n",
                body.len()
            );
            let changed =
                request_body(port, secret, "PATCH /api/v1/settings", &headers, body).await?;
            anyhow::ensure!(changed.starts_with("HTTP/1.1 200"));
            loop {
                let page = request(port, secret, "GET /api/v1/log-records", "").await?;
                anyhow::ensure!(page.starts_with("HTTP/1.1 200"));
                if page.contains(r#""message":"response""#) {
                    anyhow::ensure!(page.contains(r#""level":"debug""#));
                    anyhow::ensure!(!page.contains(secret) && !page.contains(previous));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn restart_reopens_store_and_invalidates_previous_secret() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let mut previous = String::new();
        for _ in 0..2 {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let stop = CancellationToken::new();
            let task = tokio::spawn(run(
                directory.path().to_owned(),
                None,
                stop.clone(),
                move |port, secret, gate| {
                    assert_eq!(gate.fence_network(), 2);
                    tx.send((port, secret, gate))
                        .map_err(|_| anyhow::anyhow!("receiver closed"))
                },
            ));
            let (port, secret, gate) = rx.await?;
            assert!(directory.path().join("engine-session").is_dir());
            let reads = tokio::time::timeout(Duration::from_secs(10), async {
                let denied = request(port, &previous, "GET /api/v1/profiles", "").await?;
                // Binding precedes engine recovery. Retry only the safe read
                // while the server explicitly reports startup in progress.
                let allowed = loop {
                    let response = request(port, &secret, "GET /api/v1/profiles", "").await?;
                    if !response.starts_with("HTTP/1.1 503") {
                        break response;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                };
                check_logs(port, &secret, &previous).await?;
                let content = if previous.is_empty() {
                    repeated_paths(port, &secret, true).await?;
                    Some(
                        repeated_paths(port, &secret, false)
                            .await?
                            .ok_or_else(|| anyhow::anyhow!("missing content link"))?,
                    )
                } else {
                    None
                };
                let snapshot = "X-TorrPlay-Downloads: first\r\n";
                let policy = "X-TorrPlay-Downloads: first\r\nX-TorrPlay-Revision: 2\r\n";
                let rejected = request(port, &previous, "GET /android-transfers", snapshot).await?;
                let restricted = request(port, &secret, "PUT /android-transfers", policy).await?;
                let stale = request(
                    port,
                    &secret,
                    "DELETE /android-transfers",
                    "X-TorrPlay-Revision: 1\r\n",
                )
                .await?;
                let rates = request(
                    port,
                    &secret,
                    "GET /android-transfers",
                    "X-TorrPlay-Rates: 1\r\n",
                )
                .await?;
                let current = request(port, &secret, "GET /android-transfers", snapshot).await?;
                let revision = gate.fence_network();
                let restored = request(
                    port,
                    &secret,
                    "DELETE /android-transfers",
                    &format!("X-TorrPlay-Revision: {revision}\r\n"),
                )
                .await?;
                if let Some(content) = content {
                    passwordless_external_read(port, &secret, &gate, &content).await?;
                }
                anyhow::Ok((
                    denied, allowed, rejected, restricted, stale, rates, current, restored,
                ))
            })
            .await;
            stop.cancel();
            tokio::time::timeout(Duration::from_secs(20), task).await???;
            let (denied, allowed, rejected, restricted, stale, rates, current, restored) = reads??;
            assert!(restored.starts_with("HTTP/1.1 204"), "{restored}");
            assert!(rejected.starts_with("HTTP/1.1 403"));
            assert!(restricted.starts_with("HTTP/1.1 200"), "{restricted}");
            assert!(stale.starts_with("HTTP/1.1 409"), "{stale}");
            assert!(rates.starts_with("HTTP/1.1 403"), "{rates}");
            assert!(current.contains(r#""down":"#) && current.contains(r#""up":"#));
            assert!(current.starts_with("HTTP/1.1 200"), "{current}");
            assert!(current.contains(r#""streaming_torrents":0"#), "{current}");
            assert!(current.contains(r#""policy_changed":false"#), "{current}");
            assert!(current.contains(r#""revision":2"#), "{current}");
            assert!(denied.starts_with("HTTP/1.1 403"));
            assert!(allowed.starts_with("HTTP/1.1 200"), "{allowed}");
            previous = secret;
        }
        Ok(())
    }
}
