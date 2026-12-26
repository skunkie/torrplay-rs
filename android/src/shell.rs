// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

use crate::lan::GATE;
use jni::{
    JNIEnv,
    objects::{JObject, JString, JValue},
    sys::jboolean,
};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use tauri::Manager;
use tokio_util::sync::CancellationToken;

static SERVICE_ALIVE: AtomicBool = AtomicBool::new(false);

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_BackendService_maxArchiveBytes(
    _: JNIEnv,
    _: JObject,
) -> jni::sys::jlong {
    torrplay::ANDROID_MAX_BACKUP_BYTES as jni::sys::jlong
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_BackendService_foregroundSession(
    mut env: JNIEnv,
    _: JObject,
    id: JString,
    reserve: jboolean,
) -> jboolean {
    let Ok(id) = env.get_string(&id) else {
        return 0;
    };
    GATE.lock()
        .ok()
        .and_then(|g| g.as_ref()?.upgrade())
        .is_some_and(|gate| gate.foreground_session(id.into(), reserve != 0))
        .into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_BackendService_builtInSession(
    mut env: JNIEnv,
    _: JObject,
    id: JString,
    video: JString,
) -> jboolean {
    let Ok(id) = env.get_string(&id) else {
        return 0;
    };
    let id: String = id.into();
    let Ok(video) = env.get_string(&video) else {
        return 0;
    };
    GATE.lock()
        .ok()
        .and_then(|g| g.as_ref()?.upgrade())
        .is_some_and(|gate| gate.built_in_session(id, video.into()))
        .into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_BackendService_subtitleSession(
    mut env: JNIEnv,
    _: JObject,
    owner: JString,
    selection: JString,
    open: jboolean,
) -> jboolean {
    let Ok(owner) = env.get_string(&owner) else {
        return 0;
    };
    let owner: String = owner.into();
    let Ok(selection) = env.get_string(&selection) else {
        return 0;
    };
    GATE.lock()
        .ok()
        .and_then(|g| g.as_ref()?.upgrade())
        .is_some_and(|gate| gate.subtitle_session(&owner, selection.into(), open != 0))
        .into()
}

static SERVICE: Mutex<Option<CancellationToken>> = Mutex::new(None);

static APP: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_MainActivity_activityCreated(
    _: JNIEnv,
    _: JObject,
) {
    // Tao registers the new activity before this callback. Its first
    // resume does not emit a Tauri RunEvent::Resumed on Android.
    if let Some(handle) = APP.get() {
        let _ = handle.run_on_main_thread(move || {
            if handle.get_webview_window("main").is_none()
                && let Some(config) = handle.config().app.windows.first()
                && tauri::WebviewWindowBuilder::from_config(handle, config)
                    .and_then(|builder| builder.build())
                    .is_err()
            {
                eprintln!("Unable to recreate the TorrPlay window");
            }
        });
    }
}

pub fn run() {
    let app = tauri::Builder::default()
        .plugin(
            tauri::plugin::Builder::<tauri::Wry>::new("local-navigation")
                .on_navigation(|_, url| {
                    url.scheme() == "https"
                        && url.host_str() == Some("tauri.localhost")
                        && url.port().is_none()
                })
                .build(),
        )
        .build(tauri::generate_context!());
    if let Ok(app) = app {
        let _ = APP.set(app.handle().clone());
        app.run(|_, event| {
            if let tauri::RunEvent::ExitRequested { api, .. } = event
                && (SERVICE_ALIVE.load(Ordering::Acquire)
                    || SERVICE.lock().is_ok_and(|service| service.is_some()))
            {
                api.prevent_exit();
            }
        });
    }
}

// The service runs this blocking entry point on its own worker, never
// the UI thread. The JVM owns the references for the duration of the call.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_BackendService_serveNative(
    mut env: JNIEnv,
    service: JObject,
    directory: JString,
    interface: JString,
) -> jboolean {
    let stop = CancellationToken::new();
    {
        let Ok(mut current) = SERVICE.lock() else {
            return 0;
        };
        if current.is_some() {
            return 0;
        }
        *current = Some(stop.clone());
    }
    let result =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> anyhow::Result<()> {
            let path: String = env.get_string(&directory)?.into();
            let interface: String = env.get_string(&interface)?.into();
            anyhow::ensure!(!interface.is_empty());
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?;
            runtime.block_on(crate::backend::run(
                path.into(),
                Some(interface),
                stop,
                |port, secret, gate| {
                    let engine = gate
                        .engine
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("missing engine"))?;
                    crate::dns::install(&env, &service, engine, &gate.lan)?;
                    *GATE
                        .lock()
                        .map_err(|_| anyhow::anyhow!("gate unavailable"))? =
                        Some(std::sync::Arc::downgrade(&gate));
                    let value = env.new_string(secret)?;
                    env.call_method(
                        &service,
                        "listening",
                        "(ILjava/lang/String;)V",
                        &[JValue::Int(port.into()), JValue::Object(&value)],
                    )?;
                    Ok(())
                },
            ))
        }));
    if let Ok(mut current) = SERVICE.lock() {
        *current = None;
    }
    matches!(result, Ok(Ok(()))).into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_BackendService_prepareMedia(
    env: JNIEnv,
    _: JObject,
) -> jni::sys::jstring {
    GATE.lock()
        .ok()
        .and_then(|gate| gate.as_ref()?.upgrade())
        .and_then(|gate| {
            let ticket = gate.prepare_media()?;
            match env.new_string(&ticket) {
                Ok(value) => Some(value.into_raw()),
                Err(_) => {
                    gate.revoke_media(&ticket);
                    None
                }
            }
        })
        .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_BackendService_revokeMedia(
    mut env: JNIEnv,
    _: JObject,
    key: JString,
) {
    let Ok(value) = env.get_string(&key) else {
        return;
    };
    let value: String = value.into();
    if let Some(gate) = GATE.lock().ok().and_then(|g| g.as_ref()?.upgrade()) {
        gate.revoke_media(&value);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_BackendService_revokeCredential(
    mut env: JNIEnv,
    _: JObject,
    credential: JString,
) {
    let Ok(value) = env.get_string(&credential) else {
        return;
    };
    let value: String = value.into();
    if let Some(gate) = GATE.lock().ok().and_then(|g| g.as_ref()?.upgrade()) {
        gate.revoke_credential(&value);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_BackendService_fenceNetwork(
    _: JNIEnv,
    _: JObject,
) -> jni::sys::jlong {
    GATE.lock()
        .ok()
        .and_then(|gate| gate.as_ref()?.upgrade())
        .map(|gate| gate.fence_network() as i64)
        .unwrap_or_default()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_BackendService_stopNative(_: JNIEnv, _: JObject) {
    if let Some(gate) = GATE.lock().ok().and_then(|gate| gate.as_ref()?.upgrade()) {
        gate.lan.stop();
        gate.fence_network();
        gate.clear();
    }
    if let Ok(current) = SERVICE.lock()
        && let Some(stop) = current.as_ref()
    {
        stop.cancel();
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_BackendService_initVerifier<'j>(
    mut env: jni22::EnvUnowned<'j>,
    _: jni22::objects::JObject<'j>,
    context: jni22::objects::JObject<'j>,
) {
    env.with_env(|env| rustls_platform_verifier::android::init_with_env(env, context))
        .resolve::<jni22::errors::ThrowRuntimeExAndDefault>();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_BackendService_removePassword(
    mut env: JNIEnv,
    _: JObject,
    directory: JString,
) -> jboolean {
    let result =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> anyhow::Result<()> {
            let path: String = env.get_string(&directory)?.into();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(torrplay::change_password(
                std::path::Path::new(&path),
                torrplay::PasswordChange::Remove,
                None,
            ))?;
            Ok(())
        }));
    matches!(result, Ok(Ok(()))).into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_BackendService_serviceAlive(
    _: JNIEnv,
    _: JObject,
    alive: jboolean,
) {
    SERVICE_ALIVE.store(alive != 0, Ordering::Release);
}
