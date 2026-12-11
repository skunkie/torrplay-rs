// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Forward a Linux launch only after the current instance accepts it.

use std::path::Path;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager, Resource, plugin::TauriPlugin};
use zbus::blocking::{Connection, connection::Builder};
use zbus::fdo::{RequestNameFlags, RequestNameReply};

use super::{Command, dispatch_launches, launch_queue, parse};

const INTERFACE: &str = "org.torrplay.ClientInstance";
const TIMEOUT: Duration = Duration::from_secs(5);

struct Instance {
    bus: Connection,
    name: String,
}

impl Resource for Instance {}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = self.bus.release_name(self.name.as_str());
    }
}

struct ClientLock {
    _file: std::fs::File,
}

struct Launches(AppHandle);

#[zbus::interface(name = "org.torrplay.ClientInstance")]
impl Launches {
    fn launch(&self, arguments: Vec<String>, directory: String) -> bool {
        // The bus name can transfer before the old process drops its lock.
        // Let the forwarding process retry until this client owns the data.
        if self.0.try_state::<ClientLock>().is_none() {
            return false;
        }
        let command = match parse(arguments, Path::new(&directory)) {
            Ok(Command::Help | Command::Version) => return true,
            Ok(command) => command,
            Err(_) => return false,
        };
        if !launch_queue(&self.0).accept(command) {
            return false;
        }
        let app = self.0.clone();
        let _ = self.0.run_on_main_thread(move || dispatch_launches(&app));
        true
    }
}

fn lock_data(directory: &Path, deadline: Instant) -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(directory)?;
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join("client.lock"))?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

pub(super) fn plugin() -> TauriPlugin<tauri::Wry> {
    tauri::plugin::Builder::new("client-instance")
        .setup(|app, _| {
            // Different or unavailable session buses can elect two primary
            // instances for the same WebKit data and recovery journals.
            let deadline = Instant::now() + TIMEOUT;
            let own_data = || -> Result<(), Box<dyn std::error::Error>> {
                let lock = lock_data(&app.path().app_local_data_dir()?, deadline)
                    .map_err(|error| format!("Cannot lock TorrPlay Client data: {error}"))?;
                app.manage(ClientLock { _file: lock });
                Ok(())
            };
            if Builder::session().is_err() {
                tracing::warn!("D-Bus session bus unavailable, using the client data lock");
                return own_data();
            }
            let bus = || Builder::session().map(|builder| builder.method_timeout(TIMEOUT));
            let name = format!("{}.SingleInstance", app.config().identifier);
            let path = format!("/{}", name.replace('.', "/").replace('-', "_"));
            let arguments: Vec<_> = std::env::args_os()
                .skip(1)
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect();
            let directory = std::env::current_dir().unwrap_or_default();
            loop {
                let connection = match bus()?
                    .serve_at(path.as_str(), Launches(app.clone()))?
                    .build()
                {
                    Ok(connection) => connection,
                    Err(error) => {
                        tracing::warn!(%error, "D-Bus session bus unavailable, using the client data lock");
                        return own_data();
                    }
                };
                match connection
                    .request_name_with_flags(name.as_str(), RequestNameFlags::DoNotQueue.into())
                {
                    Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => {
                        app.resources_table().add(Instance {
                            bus: connection,
                            name,
                        });
                        return own_data();
                    }
                    Ok(RequestNameReply::Exists | RequestNameReply::InQueue)
                    | Err(zbus::Error::NameTaken) => {
                        let reply = connection.call_method(
                            Some(name.as_str()),
                            path.as_str(),
                            Some(INTERFACE),
                            "Launch",
                            &(&arguments, directory.to_string_lossy().as_ref()),
                        );
                        match reply {
                            Ok(message) if message.body().deserialize::<bool>()? => {
                                app.cleanup_before_exit();
                                std::process::exit(0);
                            }
                            Ok(_) => {}
                            // The name may have disappeared between claiming and forwarding.
                            Err(zbus::Error::MethodError(name, _, _))
                                if matches!(
                                    name.as_str(),
                                    "org.freedesktop.DBus.Error.ServiceUnknown"
                                        | "org.freedesktop.DBus.Error.NameHasNoOwner"
                                        | "org.freedesktop.DBus.Error.NoReply"
                                ) => {}
                            Err(error) => return Err(error.into()),
                        }
                    }
                    Err(error) => return Err(error.into()),
                }
                if Instant::now() >= deadline {
                    return Err("the running TorrPlay Client did not accept the launch".into());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        })
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_session_buses_cannot_share_writable_client_data() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let owner = lock_data(directory.path(), Instant::now())?;
        assert_eq!(
            lock_data(directory.path(), Instant::now())
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
        let exiting = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(owner);
        });
        let replacement = lock_data(directory.path(), Instant::now() + TIMEOUT);
        exiting.join().unwrap();
        replacement?;
        Ok(())
    }
}
