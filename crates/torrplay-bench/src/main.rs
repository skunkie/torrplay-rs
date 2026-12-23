// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The `torrplay-bench` command: `fixtures`, `tracker`, `seed`, and `run`.

mod piece_waits;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::process::{ExitCode, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use torrplay_bench::environment::Environment;
use torrplay_bench::fixtures::{self, FixtureDir};
use torrplay_bench::grace::{self, GraceRun};
use torrplay_bench::runner::{self, RunRecord};
use torrplay_bench::target::{GoTorrPlay, Target, TorrPlay};
use torrplay_bench::{seed, summary, trace, tracker};

const USAGE: &str = "\
Usage:
  torrplay-bench fixtures --dir <DIR> --tracker <URL> [--fixture <NAME>]
      Writes all benchmark fixtures or the selected fixture, announcing to <URL>.
  torrplay-bench tracker --listen <ADDRESS> --peer <ADDRESS>...
      Serves a tracker that answers every announce with the given seeders.
  torrplay-bench seed --dir <DIR> --listen <ADDRESS> [--fixture <NAME>]
      Seeds all benchmark fixtures or the selected fixture from <DIR>'s content.
  torrplay-bench run (--trace <FILE> | --scenario grace) --dir <DIR> --out <FILE>
                     (--torrplay <BINARY> | --go-torrplay <BINARY>) [--label <KEY=VALUE>]...
                     [--server-log-filter <TARGETS>] [--profiler-bundles <DIR>]
                     [--piece-waits <FILE>] [--control-window-ns <N>]
      Starts a fresh server of either implementation, replays the trace
      once, stops it, and writes the run's measurements as JSON.
      The grace scenario requires a native server that supports grace.
      The server's logs go to standard error; --server-log-filter passes
      TorrPlay's --log-filter, as in librqbit=debug, for diagnosis.
      With a profiler-enabled TorrPlay trace, --profiler-bundles saves
      captures at startup, during full-cache playback, and after playback.
      Set TORRPLAY_PROFILER_PORT and TORRPLAY_PROFILER_TOKEN_FILE.
      --piece-waits writes histogram deltas for a native trace, including
      the full-cache capture interval when --profiler-bundles is set.
      --control-window-ns measures a matching full-cache interval without
      a capture and requires --piece-waits.
  torrplay-bench compare --baseline <IMPLEMENTATION> --candidate <IMPLEMENTATION>
                         --out <FILE> [--traces <DIR>] <RUN>...
      Checks the candidate's runs against the baseline's, by network profile
      and trace, with the thresholds of docs/acceptance.md, writes every
      check as JSON, and prints them as Markdown, misses first. Traces come
      from <DIR>, bench/traces by default.
  torrplay-bench summarize --out <FILE> <RUN>...
      Groups runs by trace, implementation, and labels, writes each
      measurement's median, 90th percentile, minimum, and maximum as JSON,
      and prints them as Markdown.
";

/// How long a server may take to become ready.
const READY_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a server may take to stop after SIGTERM: its shutdown limit and
/// some slack.
const STOP_TIMEOUT: Duration = Duration::from_secs(40);

/// Options as given, by name; repeated options keep every value.
struct Options(BTreeMap<String, Vec<String>>);

impl Options {
    fn parse(args: impl IntoIterator<Item = String>) -> anyhow::Result<Self> {
        let mut options: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let name = arg
                .strip_prefix("--")
                .with_context(|| format!("unexpected argument {arg}"))?;
            let value = args
                .next()
                .with_context(|| format!("--{name} needs a value"))?;
            options.entry(name.to_owned()).or_default().push(value);
        }
        Ok(Self(options))
    }

    fn one(&self, name: &str) -> anyhow::Result<&str> {
        match self.0.get(name).map(Vec::as_slice) {
            Some([value]) => Ok(value),
            Some(_) => anyhow::bail!("--{name} is given more than once"),
            None => anyhow::bail!("--{name} is required"),
        }
    }

    fn optional(&self, name: &str) -> anyhow::Result<Option<&str>> {
        self.0
            .contains_key(name)
            .then(|| self.one(name))
            .transpose()
    }

    fn all(&self, name: &str) -> &[String] {
        self.0.get(name).map_or(&[], Vec::as_slice)
    }

    fn only(&self, names: &[&str]) -> anyhow::Result<()> {
        match self.0.keys().find(|name| !names.contains(&name.as_str())) {
            Some(name) => anyhow::bail!("unknown option --{name}"),
            None => Ok(()),
        }
    }
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    let mut args = std::env::args().skip(1);
    let Some(command) = args.next() else {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("torrplay-bench: {error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(async {
        if command == "summarize" {
            return summarize(args.collect());
        }
        if command == "compare" {
            return compare(args.collect());
        }
        let options = Options::parse(args)?;
        match command.as_str() {
            "fixtures" => fixtures(&options),
            "tracker" => run_tracker(&options).await,
            "seed" => run_seed(&options).await,
            "run" => run(&options).await,
            "-h" | "--help" | "help" => {
                print!("{USAGE}");
                Ok(())
            }
            other => anyhow::bail!("unknown command {other}"),
        }
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("torrplay-bench: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Reads run files as `run` writes them.
fn read_runs(paths: &[String]) -> anyhow::Result<Vec<serde_json::Value>> {
    paths
        .iter()
        .map(|path| {
            let text = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
            serde_json::from_str(&text).with_context(|| format!("parsing {path}"))
        })
        .collect()
}

fn compare(args: Vec<String>) -> anyhow::Result<()> {
    let mut options: BTreeMap<String, String> = BTreeMap::new();
    let mut args = args.into_iter().peekable();
    while let Some(name) = args.next_if(|arg| arg.starts_with("--")) {
        let value = args
            .next()
            .with_context(|| format!("{name} needs a value"))?;
        options.insert(name.trim_start_matches("--").to_owned(), value);
    }
    let runs: Vec<String> = args.collect();
    let option = |name: &str| {
        options
            .get(name)
            .with_context(|| format!("compare needs --{name}"))
    };
    if let Some(unknown) = options
        .keys()
        .find(|name| !["baseline", "candidate", "out", "traces"].contains(&name.as_str()))
    {
        anyhow::bail!("unknown option --{unknown}");
    }
    anyhow::ensure!(!runs.is_empty(), "compare needs at least one run file");
    let (baseline, candidate, out) = (option("baseline")?, option("candidate")?, option("out")?);
    let dir = options.get("traces").map_or("bench/traces", String::as_str);
    let mut traces = BTreeMap::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {dir}"))? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
        {
            let name = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            let text = std::fs::read_to_string(&path)?;
            let parsed =
                trace::parse(&text).with_context(|| format!("parsing {}", path.display()))?;
            traces.insert(name, parsed);
        }
    }
    let checks = torrplay_bench::compare::compare(&read_runs(&runs)?, baseline, candidate, &traces);
    std::fs::write(out, serde_json::to_vec_pretty(&checks)?)?;
    print!(
        "{}",
        torrplay_bench::compare::markdown(&checks, baseline, candidate)
    );
    Ok(())
}

fn summarize(args: Vec<String>) -> anyhow::Result<()> {
    let (out, runs) = match args.as_slice() {
        [flag, out, runs @ ..] if flag == "--out" && !runs.is_empty() => (out, runs),
        _ => anyhow::bail!("summarize needs --out <FILE> and at least one run file"),
    };
    let runs = read_runs(runs)?;
    let groups = summary::summarize(&runs);
    std::fs::write(out, serde_json::to_vec_pretty(&groups)?)?;
    print!("{}", summary::markdown(&groups));
    Ok(())
}

fn fixtures(options: &Options) -> anyhow::Result<()> {
    options.only(&["dir", "tracker", "fixture"])?;
    FixtureDir::new(options.one("dir")?)
        .write(&selected_fixtures(options)?, options.one("tracker")?)
}

fn selected_fixtures(options: &Options) -> anyhow::Result<Vec<torrplay_fixtures::FixtureSpec>> {
    match options.optional("fixture")? {
        Some(name) => Ok(vec![fixtures::by_name(name)?]),
        None => Ok(fixtures::all()),
    }
}

async fn run_tracker(options: &Options) -> anyhow::Result<()> {
    options.only(&["listen", "peer"])?;
    let peers = options
        .all("peer")
        .iter()
        .map(|peer| tracker::parse_peer(peer))
        .collect::<anyhow::Result<Vec<_>>>()?;
    anyhow::ensure!(!peers.is_empty(), "--peer is required");
    let listener = TcpListener::bind(options.one("listen")?).await?;
    tracing::info!(listen = %listener.local_addr()?, ?peers, "tracking");
    tokio::select! {
        served = tracker::serve(listener, peers) => served,
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}

async fn run_seed(options: &Options) -> anyhow::Result<()> {
    options.only(&["dir", "listen", "fixture"])?;
    let listen: SocketAddr = options.one("listen")?.parse()?;
    let dir = FixtureDir::new(options.one("dir")?);
    let session = seed::start(&dir, &selected_fixtures(options)?, listen).await?;
    tokio::signal::ctrl_c().await?;
    session.stop().await;
    Ok(())
}

/// The run's file: what ran, where, and what it measured.
#[derive(Serialize)]
struct RunFile {
    trace: String,
    implementation: Implementation,
    labels: BTreeMap<String, String>,
    started_unix_ms: u128,
    environment: Environment,
    server: ServerRecord,
    run: Measurement,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Measurement {
    Trace(RunRecord),
    Grace(GraceRun),
}

#[derive(Serialize)]
struct ServerRecord {
    process_id: u32,
    binary: String,
    args: Vec<String>,
    ready_ms: f64,
    stop_ms: f64,
    exit_success: bool,
}

/// A free port on loopback, found by binding it; another process could
/// take it before the server binds it.
async fn free_port() -> anyhow::Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port())
}

async fn wait_ready(client: &reqwest::Client, url: &str, child: &mut Child) -> anyhow::Result<()> {
    tokio::time::timeout(READY_TIMEOUT, async {
        loop {
            if let Some(status) = child.try_wait()? {
                anyhow::bail!("the server exited with {status}");
            }
            if let Ok(response) = client.get(url).send().await
                && response.status().is_success()
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("the server did not become ready")?
}

/// Sends SIGTERM and waits for the server to exit.
async fn stop(child: &mut Child, pid: u32) -> anyhow::Result<bool> {
    let signaled = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()?;
    anyhow::ensure!(signaled.success(), "signaling the server failed");
    let status = tokio::time::timeout(STOP_TIMEOUT, child.wait())
        .await
        .context("the server did not stop")??;
    Ok(status.success())
}

/// Which implementation a run starts.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
enum Implementation {
    #[serde(rename = "torrplay")]
    TorrPlay,
    #[serde(rename = "go-torrplay")]
    GoTorrPlay,
}

struct ProfilerBundles<'a> {
    directory: &'a Path,
    url: String,
    token: String,
}

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(4);
const FULL_CACHE_TIMEOUT: Duration = Duration::from_secs(10);
const CACHE_POLL: Duration = Duration::from_millis(25);

impl<'a> ProfilerBundles<'a> {
    fn new(directory: &'a Path) -> anyhow::Result<Self> {
        let port = std::env::var("TORRPLAY_PROFILER_PORT")?.parse::<u16>()?;
        anyhow::ensure!(port != 0, "profiler validation needs an explicit port");
        let token_file = std::env::var_os("TORRPLAY_PROFILER_TOKEN_FILE")
            .context("the profiler token file is required")?;
        let token = std::fs::read_to_string(token_file)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(directory)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir(directory)?;
        Ok(Self {
            directory,
            url: format!("http://127.0.0.1:{port}/debug/pprof/bundle"),
            token: token.trim_ascii_end().to_owned(),
        })
    }

    async fn replay(
        &self,
        client: &reqwest::Client,
        base: String,
        pid: u32,
        trace: &trace::Trace,
        fixtures: &FixtureDir,
        measure_piece_waits: bool,
    ) -> anyhow::Result<(RunRecord, Option<piece_waits::Window>)> {
        use reqwest::StatusCode;

        let target = Arc::new(TorrPlay::new(client.clone(), base.clone()));
        target.configure(trace.cache_capacity_bytes).await?;
        let rejected = client
            .get(&self.url)
            .timeout(Duration::from_secs(2))
            .send()
            .await?;
        anyhow::ensure!(
            rejected.status() == StatusCode::UNAUTHORIZED,
            "the profiler accepted an unauthenticated request"
        );
        let wrong_token = client
            .get(&self.url)
            .bearer_auth("invalid")
            .timeout(Duration::from_secs(2))
            .send()
            .await?;
        anyhow::ensure!(
            wrong_token.status() == StatusCode::UNAUTHORIZED,
            "the profiler accepted an invalid credential",
        );
        let public = client
            .get(format!("{base}/debug/pprof/bundle"))
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(2))
            .send()
            .await?;
        anyhow::ensure!(
            public.status() == StatusCode::NOT_FOUND,
            "the application serves the profiler route"
        );

        self.save("startup", &self.capture(client, "startup").await?)?;
        let metrics_url = format!("{base}/metrics");
        let playback = runner::run(Arc::clone(&target), client.clone(), pid, trace, fixtures);
        let during = async {
            loop {
                if target.active_readers().await? > 0 {
                    let before = if measure_piece_waits {
                        piece_waits::read_at_capacity(
                            client,
                            &metrics_url,
                            trace.cache_capacity_bytes,
                        )
                        .await?
                    } else {
                        None
                    };
                    let ready = if measure_piece_waits {
                        before.is_some()
                    } else {
                        target.cache().await?.usage_bytes == trace.cache_capacity_bytes
                    };
                    if ready
                        && let Some((bundle, window)) = piece_waits::measure(
                            before,
                            self.capture_once(client),
                            piece_waits::read_sample(client, &metrics_url),
                        )
                        .await?
                        && target.active_readers().await? > 0
                        && is_full_resident_cache(&bundle, trace.cache_capacity_bytes)?
                    {
                        self.save("full-cache", &bundle)?;
                        return anyhow::Ok(window);
                    }
                }
                tokio::time::sleep(CACHE_POLL).await;
            }
        };
        let (record, capture_waits) = during_playback(playback, during).await?;
        self.save(
            "post-playback",
            &self.capture(client, "post-playback").await?,
        )?;
        Ok((record, capture_waits))
    }

    async fn capture(&self, client: &reqwest::Client, phase: &str) -> anyhow::Result<Vec<u8>> {
        tokio::time::timeout(CAPTURE_TIMEOUT, async {
            loop {
                if let Some(bytes) = self.capture_once(client).await? {
                    return anyhow::Ok(bytes);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .with_context(|| format!("waiting for the {phase} profile bundle"))?
        .with_context(|| format!("capturing the {phase} profile bundle"))
    }

    async fn capture_once(&self, client: &reqwest::Client) -> anyhow::Result<Option<Vec<u8>>> {
        let mut response = client
            .get(&self.url)
            .bearer_auth(&self.token)
            .timeout(CAPTURE_TIMEOUT)
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE {
            return Ok(None);
        }
        response = response.error_for_status()?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            anyhow::ensure!(
                bytes.len() + chunk.len() <= 3337 * 1024,
                "profile bundle exceeds the limit"
            );
            bytes.extend_from_slice(&chunk);
        }
        Ok(Some(bytes))
    }

    fn save(&self, phase: &str, bytes: &[u8]) -> anyhow::Result<()> {
        std::fs::write(self.directory.join(format!("{phase}.zip")), bytes)?;
        Ok(())
    }
}

async fn during_playback<T>(
    playback: impl Future<Output = anyhow::Result<RunRecord>>,
    window: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<(RunRecord, T)> {
    tokio::pin!(playback);
    let window = tokio::select! {
        result = tokio::time::timeout(FULL_CACHE_TIMEOUT, window) => {
            result.context("waiting for the full-cache window during playback")??
        }
        result = &mut playback => {
            result?;
            anyhow::bail!("playback ended before the full-cache window finished");
        }
    };
    Ok((playback.await?, window))
}

async fn control_window(
    target: &TorrPlay,
    client: &reqwest::Client,
    metrics_url: &str,
    capacity_bytes: u64,
    duration: Duration,
) -> anyhow::Result<piece_waits::Window> {
    loop {
        if target.active_readers().await? > 0
            && let Some(before) =
                piece_waits::read_at_capacity(client, metrics_url, capacity_bytes).await?
        {
            let (_, window) = piece_waits::measure(
                Some(before),
                async {
                    tokio::time::sleep(duration).await;
                    Ok(Some(()))
                },
                piece_waits::read_sample(client, metrics_url),
            )
            .await?
            .context("the control interval did not finish")?;
            if target.active_readers().await? > 0 {
                return window.context("the control interval has no measurements");
            }
        }
        tokio::time::sleep(CACHE_POLL).await;
    }
}

fn is_full_resident_cache(bundle: &[u8], capacity: u64) -> anyhow::Result<bool> {
    #[derive(serde::Deserialize)]
    struct Metadata {
        cache: CacheCharges,
    }

    #[derive(serde::Deserialize)]
    struct CacheCharges {
        reservation_bytes: u64,
        heap_bytes: u64,
        mapped_bytes: u64,
        retained_bytes: u64,
        teardown_bytes: u64,
    }

    use std::io::{Cursor, Read};

    const METADATA_MAX_BYTES: usize = 8 * 1024;
    let mut archive = zip::ZipArchive::new(Cursor::new(bundle))?;
    let file = archive.by_name("metadata.json")?;
    let mut encoded = Vec::new();
    file.take((METADATA_MAX_BYTES + 1) as u64)
        .read_to_end(&mut encoded)?;
    anyhow::ensure!(
        encoded.len() <= METADATA_MAX_BYTES,
        "profile metadata exceeds its size limit"
    );
    let metadata: Metadata = serde_json::from_slice(&encoded)?;
    let cache = metadata.cache;
    Ok(cache.reservation_bytes == 0
        && cache.retained_bytes == 0
        && cache.teardown_bytes == 0
        && cache.heap_bytes.checked_add(cache.mapped_bytes) == Some(capacity))
}

async fn run(options: &Options) -> anyhow::Result<()> {
    options.only(&[
        "trace",
        "scenario",
        "dir",
        "torrplay",
        "go-torrplay",
        "out",
        "label",
        "server-log-filter",
        "profiler-bundles",
        "piece-waits",
        "control-window-ns",
    ])?;
    let (name, trace) = match (options.optional("trace")?, options.optional("scenario")?) {
        (Some(path), None) => {
            let path = Path::new(path);
            let trace = trace::parse(&std::fs::read_to_string(path)?)
                .with_context(|| format!("reading {}", path.display()))?;
            let name = path
                .file_stem()
                .map(|name| name.to_string_lossy().into_owned());
            (name.unwrap_or_default(), Some(trace))
        }
        (None, Some("grace")) => ("grace".to_owned(), None),
        (None, Some(name)) => anyhow::bail!("unknown scenario {name}"),
        _ => anyhow::bail!("give exactly one of --trace and --scenario"),
    };
    let labels = options
        .all("label")
        .iter()
        .map(|label| {
            label
                .split_once('=')
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .with_context(|| format!("label {label} is not KEY=VALUE"))
        })
        .collect::<anyhow::Result<BTreeMap<_, _>>>()?;
    let fixtures = FixtureDir::new(options.one("dir")?);
    let (implementation, binary) = match (options.one("torrplay"), options.one("go-torrplay")) {
        (Ok(binary), Err(_)) => (Implementation::TorrPlay, binary.to_owned()),
        (Err(_), Ok(binary)) => (Implementation::GoTorrPlay, binary.to_owned()),
        _ => anyhow::bail!("give exactly one of --torrplay and --go-torrplay"),
    };
    if trace.is_none() && implementation != Implementation::TorrPlay {
        anyhow::bail!("the grace scenario requires --torrplay");
    }
    let log_filter = options.one("server-log-filter").ok();
    if log_filter.is_some() && implementation == Implementation::GoTorrPlay {
        anyhow::bail!("--server-log-filter applies to TorrPlay only");
    }

    let profiler = options
        .optional("profiler-bundles")?
        .map(|path| ProfilerBundles::new(Path::new(path)))
        .transpose()?;
    anyhow::ensure!(
        profiler.is_none() || (implementation == Implementation::TorrPlay && trace.is_some()),
        "--profiler-bundles requires a TorrPlay trace",
    );

    let piece_waits_path = options.optional("piece-waits")?;
    anyhow::ensure!(
        piece_waits_path.is_none()
            || (implementation == Implementation::TorrPlay && trace.is_some()),
        "--piece-waits requires a TorrPlay trace",
    );
    let control_duration = options
        .optional("control-window-ns")?
        .map(|value| value.parse::<u64>().map(Duration::from_nanos))
        .transpose()
        .context("invalid --control-window-ns")?;
    if let Some(duration) = control_duration {
        anyhow::ensure!(
            piece_waits_path.is_some() && profiler.is_none(),
            "--control-window-ns requires --piece-waits and excludes --profiler-bundles",
        );
        anyhow::ensure!(
            !duration.is_zero() && duration < FULL_CACHE_TIMEOUT,
            "--control-window-ns must be positive and less than 10 seconds",
        );
    }

    let api = SocketAddr::from(([127, 0, 0, 1], free_port().await?));
    // Both keep their state in a data directory: Go TorrPlay its settings,
    // TorrPlay its torrents. Each run gets a fresh one, as each run gets a
    // fresh process.
    let data = tempfile::tempdir()?;
    let args = match implementation {
        Implementation::TorrPlay => vec![
            "--listen".to_owned(),
            api.to_string(),
            "--peer-port".to_owned(),
            free_port().await?.to_string(),
            "--no-dht".to_owned(),
            "--data-dir".to_owned(),
            data.path()
                .to_str()
                .context("temporary paths must be UTF-8")?
                .to_owned(),
            "--download-dir".to_owned(),
            data.path()
                .join("downloads")
                .to_str()
                .context("temporary paths must be UTF-8")?
                .to_owned(),
            "--log-level".to_owned(),
            "warn".to_owned(),
        ]
        .into_iter()
        .chain(
            log_filter
                .into_iter()
                .flat_map(|filter| ["--log-filter".to_owned(), filter.to_owned()]),
        )
        .collect(),
        Implementation::GoTorrPlay => vec![
            "--data-dir".to_owned(),
            data.path()
                .to_str()
                .context("temporary paths must be UTF-8")?
                .to_owned(),
            "--ipaddr".to_owned(),
            api.ip().to_string(),
            "--port".to_owned(),
            api.port().to_string(),
        ],
    };
    let ready_path = match implementation {
        Implementation::TorrPlay => "/readyz",
        Implementation::GoTorrPlay => "/api/system/health",
    };
    let started_unix_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let launched = Instant::now();
    let mut child = Command::new(&binary)
        .args(&args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting {binary}"))?;
    let pid = child.id().context("the server has no process ID")?;
    let client = reqwest::Client::builder().no_proxy().build()?;
    let base = format!("http://{api}");
    wait_ready(&client, &format!("{base}{ready_path}"), &mut child).await?;
    let ready_ms = launched.elapsed().as_secs_f64() * 1000.0;

    let metrics_url = format!("{base}/metrics");
    let piece_waits_before = if piece_waits_path.is_some() {
        Some(piece_waits::read(&client, &metrics_url).await?)
    } else {
        None
    };
    let mut capture_waits = None;
    let mut control_waits = None;
    let record = match (implementation, trace.as_ref()) {
        (Implementation::TorrPlay, Some(trace)) if profiler.is_some() => {
            let profiler = profiler
                .as_ref()
                .context("missing profiler configuration")?;
            profiler
                .replay(
                    &client,
                    base,
                    pid,
                    trace,
                    &fixtures,
                    piece_waits_path.is_some(),
                )
                .await
                .map(|(run, during)| {
                    capture_waits = during;
                    Measurement::Trace(run)
                })
        }
        (Implementation::TorrPlay, Some(trace)) => {
            let target = Arc::new(TorrPlay::new(client.clone(), base));
            async {
                target.configure(trace.cache_capacity_bytes).await?;
                let playback =
                    runner::run(Arc::clone(&target), client.clone(), pid, trace, &fixtures);
                let record = if let Some(duration) = control_duration {
                    let (record, window) = during_playback(
                        playback,
                        control_window(
                            &target,
                            &client,
                            &metrics_url,
                            trace.cache_capacity_bytes,
                            duration,
                        ),
                    )
                    .await?;
                    control_waits = Some(window);
                    record
                } else {
                    playback.await?
                };
                Ok(Measurement::Trace(record))
            }
            .await
        }
        (Implementation::GoTorrPlay, Some(trace)) => {
            let target = Arc::new(GoTorrPlay::new(client.clone(), base));
            match target.configure(trace.cache_capacity_bytes).await {
                Ok(()) => runner::run(target, client.clone(), pid, trace, &fixtures)
                    .await
                    .map(Measurement::Trace),
                Err(error) => Err(error),
            }
        }
        (_, None) => grace::run(base, &client, pid, &fixtures)
            .await
            .map(Measurement::Grace),
    };
    let playback_waits = match piece_waits_before {
        Some(before) if record.is_ok() => piece_waits::read(&client, &metrics_url)
            .await
            .and_then(|after| piece_waits::delta(&before, after))
            .map(Some),
        _ => Ok(None),
    };
    let stopping = Instant::now();
    let exit_success = stop(&mut child, pid).await?;
    let seeders = match fixtures.read_announce() {
        Ok(announce) => tracker::seeder_count(&reqwest::Client::new(), &announce).await,
        Err(error) => Err(error),
    };
    let seeders = seeders
        .inspect_err(|error| tracing::warn!("counting seeders failed: {error:#}"))
        .ok();
    let go_binary = (implementation == Implementation::GoTorrPlay).then(|| Path::new(&binary));
    let environment = Environment::detect(go_binary, seeders);
    let record = record?;

    if let (Some(path), Some(playback)) = (piece_waits_path, playback_waits?) {
        let report = serde_json::json!({
            "playback": playback,
            "full_cache_capture": capture_waits,
            "full_cache_control": control_waits,
        });
        std::fs::write(path, serde_json::to_vec_pretty(&report)?)?;
    }

    let file = RunFile {
        trace: name,
        implementation,
        labels,
        started_unix_ms,
        environment,
        server: ServerRecord {
            process_id: pid,
            binary,
            args,
            ready_ms,
            stop_ms: stopping.elapsed().as_secs_f64() * 1000.0,
            exit_success,
        },
        run: record,
    };
    std::fs::write(options.one("out")?, serde_json::to_vec_pretty(&file)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use super::is_full_resident_cache;

    #[test]
    fn full_cache_capture_requires_buffers_in_use() -> anyhow::Result<()> {
        let capacity = 8 * 1024 * 1024;
        for (reservation, heap, mapped, retained, teardown, expected) in [
            (capacity, 0, 0, 0, 0, false),
            (0, capacity, 0, capacity, 0, false),
            (0, 0, capacity, 0, capacity, false),
            (0, 0, capacity / 2, 0, 0, false),
            (0, 0, capacity, 0, 0, true),
            (0, capacity / 2, capacity / 2, 0, 0, true),
        ] {
            let metadata = serde_json::json!({
                "cache": {
                    "reservation_bytes": reservation,
                    "heap_bytes": heap,
                    "mapped_bytes": mapped,
                    "retained_bytes": retained,
                    "teardown_bytes": teardown,
                },
            });
            let mut bundle = zip::ZipWriter::new(Cursor::new(Vec::new()));
            bundle.start_file("metadata.json", zip::write::SimpleFileOptions::default())?;
            bundle.write_all(&serde_json::to_vec(&metadata)?)?;
            let bundle = bundle.finish()?.into_inner();
            assert_eq!(
                is_full_resident_cache(&bundle, capacity)?,
                expected,
                "{metadata}"
            );
        }
        Ok(())
    }
}
