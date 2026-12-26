// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Run one case per process so VmHWM covers only this workload.

use super::*;
use torrplay_engine::{EngineConfig, LibrqbitEngine, NetworkConfig};

struct Device(usize);

impl crate::MobileServices for Device {
    fn backup_headroom_mib(&self) -> Option<usize> {
        Some(self.0)
    }
    fn multicast(&self, _: bool) -> bool {
        false
    }
}

fn kib(field: &str) -> io::Result<u64> {
    std::fs::read_to_string("/proc/self/status")?
        .lines()
        .find_map(|line| line.strip_prefix(field))
        .and_then(|value| value.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| io::Error::other(format!("missing {field}")))
}

fn fixture(
    index: u64,
    workload: &str,
    poster: &[u8],
) -> Result<RestoredTorrent, Box<dyn std::error::Error>> {
    let name = format!("Example-{index}.mp4");
    let large = workload == "attachments";
    let mut bytes = b"d4:infod".to_vec();
    if workload == "files" {
        bytes.extend_from_slice(b"5:filesl");
        for file in 0..1000 {
            bytes.extend_from_slice(format!("d6:lengthi1e4:pathl8:{file:04}.mp4ee").as_bytes());
        }
        bytes.push(b'e');
    } else {
        bytes.extend_from_slice(b"6:lengthi16384e");
    }
    bytes.extend_from_slice(
        format!(
            "4:name{}:{name}12:piece lengthi16384e6:pieces20:01234567890123456789e",
            name.len()
        )
        .as_bytes(),
    );
    if large {
        bytes.extend_from_slice(b"7:padding262144:");
        bytes.resize(bytes.len() + 262144, 0);
    }
    bytes.push(b'e');
    let source = Source::Metainfo(bytes.clone());
    let mut remaining = usize::MAX;
    let inspection = LibrqbitEngine::inspect_offline(&source, &mut remaining)??;
    Ok(RestoredTorrent {
        id: TorrentId::from_random_bytes(u128::from(index).to_le_bytes()),
        info_hash: inspection.info_hash,
        created_at: SystemTime::UNIX_EPOCH,
        desired_state: DesiredState::Started,
        storage_mode: StorageMode::Memory,
        library: Library::default(),
        magnet_uri: None,
        metainfo: Some(bytes),
        poster: large.then(|| ImageInfo::of(ImageType::Gif, poster, SystemTime::UNIX_EPOCH)),
    })
}

// Prepare a different library outside the measured process. Its allocations
// must not pre-warm the allocator for restore-only measurements.
#[tokio::test]
#[ignore = "fixture builder invoked by peak_memory"]
async fn prepare_replacement() {
    let scale = std::env::var("BACKUP_SCALE")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert!(matches!(scale, 1 | 2 | 4 | 8));
    let path = PathBuf::from(std::env::var_os("BACKUP_INPUT").unwrap());
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (store, _) = Store::open(root).unwrap();
    let mut library = Restored {
        torrents: vec![],
        explicit: Explicit::default(),
        profiles: vec![],
        progress: vec![],
        titles: vec![],
        temporary_progress: vec![],
        dismissals: vec![],
    };
    for (n, kind) in [ProfileKind::Person, ProfileKind::Device]
        .into_iter()
        .enumerate()
    {
        library.profiles.push(Profile {
            id: ProfileId::from_random_bytes([n as u8; 16]),
            name: format!("Viewer {n}"),
            kind,
            created_at: SystemTime::UNIX_EPOCH,
            avatar: None,
        });
    }
    let profile = library.profiles[0].id.clone();
    let progress = Progress {
        position_ms: 30_000,
        duration_ms: 120_000,
        viewed_at: None,
        updated_at: SystemTime::UNIX_EPOCH,
    };
    let mut poster = b"GIF89a".to_vec();
    poster.resize(1024 * 1024, 0);
    for index in 10000..10000 + 5 * scale {
        let mut source = fixture(index, "files", &[]).unwrap();
        source.poster = Some(ImageInfo::of(
            ImageType::Gif,
            &poster,
            SystemTime::UNIX_EPOCH,
        ));
        for n in 0..70 {
            let torrent = source.id.clone();
            let file = FileId::derive(&[format!("Example-{index}.mp4"), format!("{n:04}.mp4")]);
            library.progress.push(StoredProgress {
                profile: profile.clone(),
                torrent: torrent.clone(),
                file: file.clone(),
                progress,
            });
            if n < 12 {
                library.titles.push(StoredTitleProgress {
                    profile: profile.clone(),
                    key: TitleKey::parse(&format!("tmdb-movie-{}", index * 100 + n)).unwrap(),
                    progress: TitleProgress {
                        progress,
                        played: Some((torrent.clone(), file.clone())),
                    },
                });
            }
            if n < 10 {
                library.dismissals.push(StoredDismissal {
                    profile: profile.clone(),
                    entry: UpNextEntryId::of_file(&torrent, &file),
                    torrent,
                    at: SystemTime::UNIX_EPOCH,
                });
            }
        }
        library.torrents.push(source);
    }
    let mut replacement = library.replacement(root, (5 * scale + 1, 2)).unwrap();
    replacement.images = Box::new(move |_| Ok(poster.clone()));
    store.replace(replacement).await.unwrap();
    let snapshot = root.join("source.sqlite");
    store.snapshot(&snapshot).await.unwrap();
    store.close().await.unwrap();
    write_archive(
        &snapshot,
        File::create_new(path).unwrap(),
        &Written {
            application_version: env!("CARGO_PKG_VERSION"),
            created_at: SystemTime::UNIX_EPOCH,
        },
        ArchivePolicy::Android(AndroidLimits { scale }),
    )
    .unwrap();
}

#[tokio::test]
#[ignore = "run each tier and workload in a separate Linux process"]
async fn peak_memory() {
    let scale = std::env::var("BACKUP_SCALE")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert!(matches!(scale, 1 | 2 | 4 | 8));
    let workload = std::env::var("BACKUP_WORKLOAD").unwrap();
    let different = matches!(workload.as_str(), "mixed" | "restore-only");
    let tier_drop = workload == "tier-drop";
    assert!(!tier_drop || scale > 1);
    let initial = if different || tier_drop {
        "attachments"
    } else {
        &workload
    };
    let count = match initial {
        "attachments" => 7,
        "records" => 256,
        "files" => 5,
        _ => panic!("unknown workload"),
    } * if tier_drop { scale / 2 } else { scale };
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let incoming = root.join("incoming.zip");
    if different {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "backup::benchmark::prepare_replacement",
            ])
            .env("BACKUP_INPUT", &incoming)
            .status()
            .unwrap();
        assert!(status.success() && incoming.is_file());
    }
    let (store, contents) = Store::open(root).unwrap();
    let mut poster = b"GIF89a".to_vec();
    poster.resize(800 * 1024, 0);
    let library = Restored {
        torrents: (0..count)
            .map(|index| fixture(index, initial, &poster).unwrap())
            .collect(),
        explicit: Explicit::default(),
        profiles: contents.profiles,
        progress: vec![],
        titles: vec![],
        temporary_progress: vec![],
        dismissals: vec![],
    };
    let mut replacement = library.replacement(root, (count + 1, 2)).unwrap();
    replacement.images = Box::new(move |_| Ok(poster.clone()));
    store.replace(replacement).await.unwrap();
    store.close().await.unwrap();

    let (store, contents) = Store::open(root).unwrap();
    let live = store.backup_usage().await.unwrap().live_bytes;
    let mut config = EngineConfig::new(root.join("engine"), NetworkConfig::isolated(vec![]));
    config.start_suspended = true;
    // Match Android registration and recovery in addition to offline inspection.
    config.inspection_budget_bytes = Some(128 << 20);
    let engine = LibrqbitEngine::new(config);
    engine.start().await.unwrap();
    let limits = AndroidLimits { scale };
    let app = Arc::new(
        App::new(engine.clone(), store).with_platform(crate::Platform::Android(Arc::new(Device(
            limits.headroom_mib(),
        )))),
    );
    let free = limits.storage() + if tier_drop { 0 } else { limits.zip() };
    app.set_data_free_bytes(Some(Arc::new(move || free)));
    app.restore(contents.torrents).await.unwrap();
    let baseline = kib("VmRSS:").unwrap();
    let before = kib("VmHWM:").unwrap();
    let path = root.join("export.zip");
    if workload != "restore-only" {
        let mut stream = get(State(app.clone()), Method::GET, HeaderMap::new())
            .await
            .unwrap()
            .into_body()
            .into_data_stream();
        let mut file = tokio::fs::File::create(&path).await.unwrap();
        while let Some(chunk) = stream.next().await {
            file.write_all(&chunk.unwrap()).await.unwrap();
        }
        file.flush().await.unwrap();

        drop(file);
        drop(stream);
    }
    let path = if different { incoming } else { path };
    let zip = path.metadata().unwrap().len();
    if tier_drop {
        let remaining = free - zip;
        assert_eq!(limits.after_save(free, zip).unwrap().scale, scale / 2);
        app.set_data_free_bytes(Some(Arc::new(move || remaining)));
    }
    let export = kib("VmHWM:").unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(ZIP));
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(
        tokio::fs::File::open(path).await.unwrap(),
    ));
    assert_eq!(
        set(State(app.clone()), headers, body)
            .await
            .unwrap()
            .status(),
        204
    );
    app.settle_lifecycle().await;
    drop(app.backup_lane().await);
    app.require_engine().unwrap();
    let usage = app.store().backup_usage().await.unwrap();
    let restored = if different { 5 * scale } else { count };
    assert_eq!(usage.torrents, restored as i64);
    if different {
        assert_eq!(usage.rows, (460 * scale + 2) as i64);
    }
    let peak = kib("VmHWM:").unwrap();
    println!("RESTORED,{restored},{},{}", usage.live_bytes, usage.rows);
    println!("MEMORY,{scale},{workload},{count},{live},{zip},{baseline},{before},{export},{peak}");
    app.close_store().await.unwrap();
    engine.shutdown().await.unwrap();
}
