// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Start a Help process from the running AppImage revision.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::Context;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rustix::fs::{AtFlags, CWD, linkat};
use rustix::process::{Pid, Signal, kill_process_group};

static APPIMAGE: OnceLock<LaunchSource> = OnceLock::new();
// The pinned AppImage runtime passes this descriptor to AppRun in FUSE mode.
const MOUNT_FD: &str = "/proc/self/fd/1023";
const MOUNT_EXECUTABLE: &str = "/proc/self/fd/1023/usr/bin/torrplay-desktop";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

enum LaunchSource {
    Mounted(AppImage),
    Extracted(AppImage),
}

struct AppImage {
    path: PathBuf,
    file: File,
    identity: (u64, u64, u64, i64, i64),
}

fn identity(metadata: &std::fs::Metadata) -> (u64, u64, u64, i64, i64) {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.size(),
        metadata.mtime(),
        metadata.mtime_nsec(),
    )
}

impl AppImage {
    fn capture(path: &Path, file: File) -> anyhow::Result<Self> {
        let path = path.canonicalize()?;
        let metadata = file.metadata()?;
        // Type 2 AppImages reserve bytes 8–10 of the ELF header for this tag.
        let mut header = [0; 11];
        file.read_exact_at(&mut header, 0)?;
        anyhow::ensure!(
            header.starts_with(b"\x7fELF") && &header[8..] == b"AI\x02",
            "the supervising executable is not a type 2 AppImage"
        );
        anyhow::ensure!(
            metadata.is_file() && identity(&path.metadata()?) == identity(&metadata),
            "the outer AppImage does not match the executable of the supervising runtime"
        );
        Ok(Self {
            path,
            file,
            identity: identity(&metadata),
        })
    }

    fn verify_path(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            identity(&self.path.metadata()?) == self.identity,
            "the running AppImage was moved or replaced",
        );
        Ok(())
    }

    fn pinned_link(&self, directory: &Path) -> anyhow::Result<PathBuf> {
        self.verify_path()?;
        // AppImage's runtime reopens its executable by path. Give it a name
        // owned by this launch, linked from the open descriptor rather than
        // the user-visible path that could be replaced between check and exec.
        let source = format!("/proc/self/fd/{}", self.file.as_raw_fd());
        let pinned = directory.join("TorrPlay.AppImage");
        linkat(CWD, source.as_str(), CWD, &pinned, AtFlags::SYMLINK_FOLLOW)
            .context("pinning the running AppImage executable")?;
        anyhow::ensure!(
            identity(&pinned.metadata()?) == self.identity,
            "the running AppImage changed"
        );
        Ok(pinned)
    }
}

fn capture_mounted(path: &Path) -> anyhow::Result<LaunchSource> {
    let directory = std::env::var_os("APPDIR").context("finding the AppImage mount")?;
    let directory = Path::new(&directory);
    let mount = std::fs::metadata(MOUNT_FD).context("finding the inherited AppImage mount")?;
    anyhow::ensure!(
        mount.is_dir() && identity(&mount) == identity(&directory.metadata()?),
        "the inherited AppImage mount does not match APPDIR"
    );
    anyhow::ensure!(
        identity(&std::fs::metadata(MOUNT_EXECUTABLE)?)
            == identity(&std::fs::metadata("/proc/self/exe")?),
        "the AppImage mount does not contain the running executable"
    );

    // The outer path is only used as an instance key and to detect changes.
    // The viewer executes the already mounted desktop binary, never this file.
    let image = AppImage::capture(path, File::open(path)?)?;
    Ok(LaunchSource::Mounted(image))
}

fn capture_extracted(path: &Path) -> anyhow::Result<LaunchSource> {
    let parent = rustix::process::getppid().context("finding the supervising AppImage runtime")?;
    let file = File::open(format!("/proc/{parent}/exe"))?;
    AppImage::capture(path, file).map(LaunchSource::Extracted)
}

pub(crate) fn capture_appimage() {
    if let Some(path) = std::env::var_os("APPIMAGE") {
        let path = Path::new(&path);
        let source = capture_mounted(path).or_else(|_| capture_extracted(path));
        match source {
            Ok(source) => {
                let _ = APPIMAGE.set(source);
            }
            Err(error) => tracing::debug!(%error, "could not verify the AppImage for offline Help"),
        }
    }
}

pub(crate) fn reenter(
    checksum: &str,
    host_environment: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> anyhow::Result<()> {
    let source = APPIMAGE
        .get()
        .context("the running AppImage was not verified")?;
    let image = match source {
        LaunchSource::Mounted(image) | LaunchSource::Extracted(image) => image,
    };
    image.verify_path()?;
    let directory = tempfile::tempdir().context("creating a private Help launch directory")?;
    let ready = directory.path().join("ready");
    let mut extraction = None;
    let mut pinned_directory = None;
    let mut command = match source {
        LaunchSource::Mounted(_) => {
            // AppRun leaves both its mount descriptor and the read end of the
            // runtime's keepalive pipe open across exec. Inherit them so FUSE
            // stays up until Help exits. Keep AppRun's working directory and
            // environment so WebKit finds its bundled subprocesses.
            Command::new(MOUNT_EXECUTABLE)
        }
        LaunchSource::Extracted(image) => {
            let sibling = tempfile::tempdir_in(
                image
                    .path
                    .parent()
                    .context("finding the AppImage directory")?,
            )
            .context("creating a private launch directory beside the AppImage")?;
            let executable = image.pinned_link(sibling.path())?;
            pinned_directory = Some(sibling);
            // Separate extraction roots prevent either runtime from removing
            // the other process's libraries. The wrapper removes this private
            // tree even if the runtime leaves its extracted files behind.
            let root =
                tempfile::tempdir().context("creating a private AppImage extraction root")?;
            let mut command = Command::new("/bin/sh");
            command
                .args([
                    "-c",
                    r#"root=$1; shift; "$@"; status=$?; rm -rf -- "$root"; exit "$status""#,
                    "torrplay-help",
                ])
                .arg(root.path())
                .arg(executable)
                .current_dir("/")
                .env_clear()
                .envs(host_environment)
                .env_remove("NO_CLEANUP")
                .env_remove("TARGET_APPIMAGE")
                .env("APPIMAGE_EXTRACT_AND_RUN", "1")
                .env("TMPDIR", root.path());
            extraction = Some(root);
            command
        }
    };
    let child = command
        .arg("--offline-help")
        .arg("--appimage-help")
        // The single-instance plugin forwards arguments as UTF-8 strings.
        .arg(URL_SAFE_NO_PAD.encode(image.path.as_os_str().as_bytes()))
        .arg(checksum)
        .arg(URL_SAFE_NO_PAD.encode(ready.as_os_str().as_bytes()))
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("launching AppImage Help")?;
    reap_after_startup(child, &ready, STARTUP_TIMEOUT)?;
    drop(pinned_directory);
    if let Some(root) = extraction {
        // The wrapper owns cleanup after a successful launch.
        let _ = root.keep();
    }
    Ok(())
}

fn reap_after_startup(mut child: Child, ready: &Path, timeout: Duration) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    let result = loop {
        if ready.is_file() {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(());
        }
        match child.try_wait() {
            // A forwarded request can exit before the primary viewer loads Help.
            Ok(Some(status)) if !status.success() => {
                break Err(anyhow::anyhow!(
                    "the Help viewer exited before readiness ({status})"
                ));
            }
            Err(error) => break Err(error.into()),
            Ok(status) if Instant::now() >= deadline => {
                if status.is_none() {
                    let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
                }
                break Err(anyhow::anyhow!("the Help viewer did not report readiness"));
            }
            Ok(_) => std::thread::sleep(Duration::from_millis(25)),
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appimage_reentry_refuses_an_image_replaced_after_startup() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("TorrPlay.AppImage");
        let contents = b"\x7fELF\x02\x01\x01\0AI\x02original";
        std::fs::write(&path, contents)?;
        let runtime = File::open(&path)?;
        let image = AppImage::capture(&path, runtime.try_clone()?)?;
        let private = tempfile::tempdir_in(directory.path())?;
        let pinned = image.pinned_link(private.path())?;
        std::fs::rename(&path, directory.path().join("original"))?;
        std::fs::write(&path, b"\x7fELF\x02\x01\x01\0AI\x02replacement")?;
        assert!(AppImage::capture(&path, runtime).is_err());
        assert!(image.pinned_link(private.path()).is_err());
        assert_eq!(std::fs::read(pinned)?, contents);
        Ok(())
    }

    #[test]
    fn forwarded_launch_waits_for_the_primary_viewer() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let ready = directory.path().join("ready");
        let mut child = Command::new("true").spawn()?;
        assert!(child.wait()?.success());
        std::thread::scope(|scope| {
            let primary = scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                std::fs::write(&ready, "")
            });
            let result = reap_after_startup(child, &ready, Duration::from_secs(2));
            primary.join().expect("primary viewer thread")?;
            result
        })
    }

    #[test]
    fn a_viewer_that_never_signals_readiness_is_reaped() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let ready = directory.path().join("ready");
        let child = Command::new("sleep").arg("30").spawn()?;
        let process = PathBuf::from(format!("/proc/{}", child.id()));
        assert!(reap_after_startup(child, &ready, Duration::from_millis(20)).is_err());
        assert!(!process.exists());
        Ok(())
    }
}
