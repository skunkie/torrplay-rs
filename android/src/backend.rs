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
    gate.lan = Arc::new(crate::lan::Listener::new(interface.clone()));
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
    gate.lan.stop();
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
            // Register distinct synthetic torrents on the two listeners.
            if secret.is_empty() { "y" } else { "x" }.repeat(length)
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
                anyhow::ensure!(reply.split_once("\r\n\r\n").unwrap().1.len() <= 2 * 1024 * 1024);
                continue;
            }
            let path = json["links"]["self"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing torrent link"))?;
            let mut next = Some(format!("{path}/files?page_size=200"));
            let mut seen = 0;
            let mut pages = 0;
            while let Some(path) = next {
                pages += 1;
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
            anyhow::ensure!(seen == files && pages > 1);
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
                anyhow::ensure!(!page.contains(secret) && !page.contains(previous));
                // An earlier failed export also logs a response at warn level.
                // Wait for the asynchronous writer to publish a debug response.
                let (_, body) = page
                    .split_once("\r\n\r\n")
                    .ok_or_else(|| anyhow::anyhow!("missing log page"))?;
                let records: serde_json::Value = serde_json::from_str(body)?;
                if records["items"].as_array().is_some_and(|items| {
                    items.iter().any(|record| {
                        record["message"] == "response"
                            && record["level"] == "debug"
                            && record["run_id"] == run
                    })
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        Ok(())
    }

    async fn check_lan(gate: &Gate, private_port: u16, secret: &str) -> anyhow::Result<()> {
        // The host shell has no JNI memory provider. Before a LAN listener
        // exists it must already use the device policy and refuse export.
        let private = request(private_port, secret, "GET /api/v1/backup", "").await?;
        assert!(private.starts_with("HTTP/1.1 500"));
        assert!(
            private
                .to_ascii_lowercase()
                .contains("x-torrplay-capacity: memory")
        );
        let probe = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = probe.local_addr()?.port();
        assert!(gate.start_lan("127.0.0.1", port.into(), "", "").is_err());
        drop(probe);
        if !cfg!(target_os = "linux") {
            return Ok(());
        }
        assert!(
            gate.prepare_lan("127.0.0.1", "other", port.into(), "tv.example", Some(""))
                .is_err()
        );
        let stale = gate.prepare_lan("127.0.0.1", "lo", port.into(), "tv.example", Some(""))?;
        assert!(!gate.lan.active());
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err()
        );
        gate.revoke_lan(stale);
        assert!(gate.listen_lan(stale).is_err());
        let current = gate.prepare_lan("127.0.0.1", "lo", port.into(), "tv.example", Some(""))?;
        assert!(gate.activate_lan(stale, Some("")).is_err());
        assert!(gate.listen_lan(stale).is_err());
        gate.listen_lan(current)?;
        assert!(!gate.lan.active());
        let mut queued = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        queued
            .write_all(b"GET /livez HTTP/1.1\r\nHost: tv.example\r\nConnection: close\r\n\r\n")
            .await?;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), queued.read_u8())
                .await
                .is_err()
        );
        gate.activate_lan(current, Some(""))?;
        assert!(gate.publish_lan(current, 0).is_err());
        assert!(gate.authorize_lan(stale, true).is_err());
        gate.authorize_lan(current, true)?;
        assert!(gate.authorize_lan(current, true).is_err());
        assert!(!gate.lan.active());
        assert!(gate.publish_lan(stale, 0).is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), queued.read_u8())
                .await
                .is_err()
        );
        gate.publish_lan(current, 0)?;
        assert!(gate.publish_lan(current, 0).is_err());
        let mut health = String::new();
        queued.read_to_string(&mut health).await?;
        assert!(health.starts_with("HTTP/1.1 200"));
        assert!(gate.activate_lan(current, Some("")).is_err());
        assert!(gate.lan.active());
        let fetch = |path| request(port, "", path, "");
        let page = fetch("GET /").await?;
        assert!(page.starts_with("HTTP/1.1 200"));
        let script = page
            .split("src=\"")
            .skip(1)
            .filter_map(|value| value.split_once('"'))
            .map(|(path, _)| path)
            .find(|path| path.starts_with("/assets/") && path.ends_with(".js"))
            .ok_or_else(|| anyhow::anyhow!("missing web client entry script"))?;
        let asset = request(port, "", &format!("GET {script}"), "").await?;
        assert!(asset.starts_with("HTTP/1.1 200"));
        assert!(!asset.split_once("\r\n\r\n").unwrap().1.is_empty());
        let entry = fetch("GET /api/v1").await?;
        let entry: serde_json::Value =
            serde_json::from_str(entry.split_once("\r\n\r\n").unwrap().1)?;
        assert!(entry["links"]["settings"].is_string());
        assert_eq!(entry["links"]["backup"], "/api/v1/backup");
        let public = fetch("GET /api/v1/backup").await?;
        assert!(public.starts_with("HTTP/1.1 500"));
        assert!(!public.to_ascii_lowercase().contains("x-torrplay-capacity:"));
        assert!(
            fetch("HEAD /api/v1/backup")
                .await?
                .starts_with("HTTP/1.1 200")
        );
        for path in [
            "GET /android-transfers",
            "GET /android-media/x",
            "GET /stremio/manifest.json",
            "GET /dlna/description.xml",
        ] {
            let response = fetch(path).await?;
            assert!(response.starts_with("HTTP/1.1 404"), "{path}: {response}");
        }
        let system = fetch("GET /api/v1/system").await?;
        assert!(
            system.contains(&format!("http://127.0.0.1:{port}")),
            "{system}"
        );
        assert!(system.contains("no_eligible_ipv4"), "{system}");
        let settings = fetch("GET /api/v1/settings").await?;
        assert!(settings.contains(r#""dlna_enabled":true"#));
        let tag = settings
            .lines()
            .find_map(|s| s.strip_prefix("etag: "))
            .unwrap();
        let body = r#"{"dlna_enabled":true,"log_level":"debug"}"#;
        let headers = format!(
            "If-Match: {tag}\r\nContent-Type: application/merge-patch+json\r\nContent-Length: {}\r\n",
            body.len()
        );
        let response = request_body(port, "", "PATCH /api/v1/settings", &headers, body).await?;
        assert!(
            response.starts_with("HTTP/1.1 409") && response.contains("lifecycle-conflict"),
            "{response}"
        );
        assert!(fetch("GET /api/v1/settings").await?.contains(tag));
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        stream
            .write_all(b"GET /api/v1/settings HTTP/1.1\r\nHost: tv.example\r\n\r\n")
            .await?;
        let mut buf = [0; 4096];
        let n = stream.read(&mut buf).await?;
        assert!(buf[..n].starts_with(b"HTTP/1.1 200"));
        assert!(
            gate.start_lan("127.0.0.1", port.into(), "http://bad", "")
                .is_err()
        );
        gate.revoke_lan(stale);
        assert!(gate.lan.active());
        gate.revoke_lan(current);
        assert!(!gate.lan.active());
        stream.read_to_end(&mut vec![]).await?;
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err()
        );
        gate.start_lan("127.0.0.1", port.into(), "replacement.example", "")?;
        let mut removed = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        removed
            .write_all(
                b"GET /api/v1/settings HTTP/1.1\r\nHost: tv.example\r\nConnection: close\r\n\r\n",
            )
            .await?;
        let mut response = String::new();
        removed.read_to_string(&mut response).await?;
        assert!(response.starts_with("HTTP/1.1 421"), "{response}");
        assert!(
            fetch("GET /api/v1/password")
                .await?
                .starts_with("HTTP/1.1 404")
        );
        let json = |body: &str| {
            format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            )
        };
        let password = r#"{"password":"invented test passphrase"}"#;
        let response =
            request_body(port, "", "PUT /api/v1/password", &json(password), password).await?;
        assert!(response.starts_with("HTTP/1.1 201"), "{response}");
        assert!(
            fetch("GET /api/v1/password")
                .await?
                .starts_with("HTTP/1.1 401")
        );
        assert!(
            fetch("GET /api/v1/backup")
                .await?
                .starts_with("HTTP/1.1 401")
        );
        assert!(gate.start_lan("127.0.0.1", port.into(), "", "").is_err());
        enum Revoke {
            BeforeApproval,
            AfterApproval,
        }
        for (scope, revoke) in [
            ("playback", None),
            ("api", Some(Revoke::BeforeApproval)),
            ("api", Some(Revoke::AfterApproval)),
            ("api", None),
        ] {
            let sign_in = format!(
                r#"{{"password":"invented test passphrase","scope":"{scope}","name":"client"}}"#
            );
            let (login_port, bridge) = if gate.lan.active() {
                (port, "")
            } else {
                (private_port, secret)
            };
            let reply = request_body(
                login_port,
                bridge,
                "POST /api/v1/access-tokens",
                &json(&sign_in),
                &sign_in,
            )
            .await?;
            assert!(reply.starts_with("HTTP/1.1 201"));
            let result: serde_json::Value =
                serde_json::from_str(reply.split_once("\r\n\r\n").unwrap().1)?;
            let auth = format!("Bearer {}", result["secret"].as_str().unwrap());
            if let Some(when) = revoke {
                let id = gate.prepare_lan("127.0.0.1", "lo", port.into(), "", Some(&auth))?;
                gate.listen_lan(id)?;
                gate.activate_lan(id, Some(&auth))?;
                if matches!(when, Revoke::AfterApproval) {
                    gate.authorize_lan(id, true)?;
                }
                let token = result["id"].as_str().unwrap();
                let removed = request(
                    private_port,
                    secret,
                    &format!("DELETE /api/v1/access-tokens/{token}"),
                    &format!("Authorization: {auth}\r\n"),
                )
                .await?;
                assert!(removed.starts_with("HTTP/1.1 204"), "{removed}");
                match when {
                    Revoke::BeforeApproval => {
                        assert!(gate.authorize_lan(id, true).is_err());
                        assert!(gate.publish_lan(id, 0).is_err());
                        assert!(!gate.lan.active());
                    }
                    Revoke::AfterApproval => {
                        gate.publish_lan(id, 0)?;
                        let denied = request(
                            port,
                            "",
                            "GET /api/v1/settings",
                            &format!("Authorization: {auth}\r\n"),
                        )
                        .await?;
                        assert!(denied.starts_with("HTTP/1.1 401"), "{denied}");
                    }
                }
                gate.start_lan("127.0.0.1", port.into(), "", &auth)
                    .unwrap_err();
                continue;
            }
            assert_eq!(
                gate.start_lan("127.0.0.1", port.into(), "", &auth).is_ok(),
                scope == "api"
            );
            if scope == "api" {
                let headers = format!("Authorization: {auth}\r\n");
                let removed = request(port, "", "DELETE /api/v1/password", &headers).await?;
                assert!(removed.starts_with("HTTP/1.1 204"), "{removed}");
            }
        }
        assert!(gate.lan.active());
        assert!(
            fetch("GET /api/v1/settings")
                .await?
                .starts_with("HTTP/1.1 200")
        );
        repeated_paths(port, "", false).await?;
        assert!(gate.lan.stop());
        assert!(!gate.lan.stop());
        assert!(!gate.lan.active());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    async fn check_hidden_restore(gate: &Gate, port: u16, secret: &str) -> anyhow::Result<()> {
        let revision = gate.fence_network();
        let response = request(
            port,
            secret,
            "DELETE /android-transfers",
            &format!("X-TorrPlay-Revision: {revision}\r\nX-TorrPlay-Stage-Library: 1\r\n"),
        )
        .await?;
        assert!(response.starts_with("HTTP/1.1 204"), "{response}");
        assert!(!gate.library_admitted());
        assert!(!gate.listener_policy(true));
        assert!(!gate.library_admitted());
        let probe = TcpListener::bind(("127.0.0.1", 0)).await?;
        let selected = probe.local_addr()?.port();
        drop(probe);
        let stage = || -> anyhow::Result<i64> {
            let id = gate.prepare_lan("127.0.0.1", "lo", selected.into(), "", Some(""))?;
            gate.listen_lan(id)?;
            gate.activate_lan(id, Some(""))?;
            gate.authorize_lan(id, true)?;
            Ok(id)
        };
        // A stale revision cannot publish even briefly, or keep the port.
        assert!(gate.publish_lan(stage()?, revision + 1).is_err());
        assert!(!gate.lan.active());
        assert!(!gate.library_admitted());
        gate.publish_lan(stage()?, revision)?;
        assert!(gate.lan.active());
        assert!(gate.library_admitted());
        gate.lan.stop();
        gate.listener_failed();
        assert!(!gate.library_admitted());
        assert!(
            !gate
                .engine
                .as_ref()
                .unwrap()
                .network_revision_current(revision)
        );
        Ok(())
    }

    #[tokio::test]
    async fn restart_reopens_store_and_invalidates_previous_secret() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        {
            let (store, mut contents) = Store::open(directory.path())?;
            contents.settings.explicit.dlna_enabled = Some(true);
            store.set_settings(contents.settings).await?;
            store.close().await?;
        }
        let mut previous = String::new();
        for _ in 0..2 {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let stop = CancellationToken::new();
            let task = tokio::spawn(run(
                directory.path().to_owned(),
                Some("lo".into()),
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
                if previous.is_empty() {
                    check_lan(&gate, port, &secret).await?;
                }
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
                    #[cfg(target_os = "linux")]
                    check_hidden_restore(&gate, port, &secret).await?;
                }
                anyhow::Ok((
                    denied, allowed, rejected, restricted, stale, rates, current, restored,
                ))
            })
            .await;
            // Leave a private restore body incomplete. The shutdown path
            // must release its connection before joining admitted writes.
            let mut upload = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
            upload.write_all(format!("PUT /api/v1/backup HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-TorrPlay-Bridge: {secret}\r\nContent-Type: application/zip\r\nContent-Length: 1000\r\nExpect: 100-continue\r\n\r\n").as_bytes()).await?;
            let mut interim = [0; 25];
            tokio::time::timeout(Duration::from_secs(3), upload.read_exact(&mut interim)).await??;
            assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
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
