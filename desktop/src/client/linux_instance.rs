// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Only the process holding the client data lock may accept D-Bus launches.

use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context;
use tauri::{AppHandle, Manager};
use zbus::blocking::{Connection, connection::Builder};

use super::{Command, parse, window};

const INTERFACE: &str = "org.torrplay.ClientInstance";
const TIMEOUT: Duration = Duration::from_secs(5);

struct Launches(AppHandle);

#[zbus::interface(name = "org.torrplay.ClientInstance")]
impl Launches {
    fn launch(&self, arguments: Vec<String>, directory: String) -> bool {
        let Some(window) = self.0.get_webview_window(window::MAIN_WINDOW) else {
            return false;
        };
        let Ok(Command::Open(requests)) = parse(arguments, Path::new(&directory)) else {
            return false;
        };
        window::bring_forward(&window);
        for request in requests {
            window::open_request(&self.0, request);
        }
        true
    }
}

pub(super) struct Instance {
    // Close the forwarding endpoint before releasing the shared files.
    _bus: Option<Connection>,
    _lock: File,
}

/// Return None only after a running window has accepted this launch.
pub(super) fn acquire(app: &AppHandle) -> anyhow::Result<Option<Instance>> {
    let directory = app.path().app_local_data_dir()?;
    std::fs::create_dir_all(&directory)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join("client.lock"))?;
    let bus = Builder::session()
        .and_then(|builder| builder.method_timeout(TIMEOUT).build())
        .map_err(
            |error| tracing::warn!(%error, "session bus unavailable, using the client data lock"),
        )
        .ok();
    let name = format!("{}.SingleInstance", app.config().identifier);
    // A busy lock might belong to another session. Never send its requests
    // to a window using a different data directory on our own bus.
    let metadata = file.metadata()?;
    let path = format!(
        "/org/torrplay/ClientInstance/{}/{}",
        metadata.dev(),
        metadata.ino()
    );
    let arguments: Vec<_> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let cwd = std::env::current_dir().unwrap_or_default();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => {
                if let Some(bus) = &bus {
                    bus.object_server()
                        .at(path.as_str(), Launches(app.clone()))?;
                    bus.request_name_with_flags(
                        name.as_str(),
                        zbus::fdo::RequestNameFlags::DoNotQueue.into(),
                    )?;
                }
                return Ok(Some(Instance {
                    _bus: bus,
                    _lock: file,
                }));
            }
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {}
            Err(error) => {
                return Err(std::io::Error::from(error)).context("locking TorrPlay Client data");
            }
        }

        // The owner might still be starting, or run on a different bus.
        if let Some(bus) = &bus {
            match bus.call_method(
                Some(name.as_str()),
                path.as_str(),
                Some(INTERFACE),
                "Launch",
                &(&arguments, cwd.to_string_lossy().as_ref()),
            ) {
                Ok(reply) if reply.body().deserialize::<bool>()? => return Ok(None),
                Ok(_) => {}
                Err(zbus::Error::MethodError(name, _, _))
                    if matches!(
                        name.as_str(),
                        "org.freedesktop.DBus.Error.ServiceUnknown"
                            | "org.freedesktop.DBus.Error.NameHasNoOwner"
                    ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
