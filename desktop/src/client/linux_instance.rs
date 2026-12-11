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

struct Launches(AppHandle);

#[zbus::interface(name = "org.torrplay.ClientInstance")]
impl Launches {
    fn launch(&self, arguments: Vec<String>, directory: String) -> bool {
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

pub(super) fn plugin() -> TauriPlugin<tauri::Wry> {
    tauri::plugin::Builder::new("client-instance")
        .setup(|app, _| {
            if Builder::session().is_err() {
                tracing::warn!("D-Bus session bus unavailable, launching normally");
                return Ok(());
            }
            let bus = || Builder::session().map(|builder| builder.method_timeout(TIMEOUT));
            let name = format!("{}.SingleInstance", app.config().identifier);
            let path = format!("/{}", name.replace('.', "/").replace('-', "_"));
            let arguments: Vec<_> = std::env::args_os()
                .skip(1)
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect();
            let directory = std::env::current_dir().unwrap_or_default();
            let deadline = Instant::now() + TIMEOUT;
            loop {
                let connection = match bus()?
                    .serve_at(path.as_str(), Launches(app.clone()))?
                    .build()
                {
                    Ok(connection) => connection,
                    Err(error) => {
                        tracing::warn!(%error, "D-Bus session bus unavailable, launching normally");
                        return Ok(());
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
                        return Ok(());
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
