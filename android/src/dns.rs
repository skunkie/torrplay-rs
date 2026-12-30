// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

//! Each outstanding Android DNS query belongs to one resolver future.
use std::{
    collections::HashMap,
    io,
    net::IpAddr,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicI64, Ordering},
    },
};

use jni::{
    JNIEnv, JavaVM,
    objects::{GlobalRef, JObject, JString, JValue},
};
use tokio::sync::oneshot;

static NEXT: AtomicI64 = AtomicI64::new(1);
static LOOKUPS: LazyLock<Mutex<HashMap<i64, oneshot::Sender<String>>>> =
    LazyLock::new(Default::default);

struct Pending(i64);

impl Pending {
    fn register() -> (Self, oneshot::Receiver<String>) {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        LOOKUPS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        (Self(id), rx)
    }

    fn remove(id: i64) -> Option<oneshot::Sender<String>> {
        LOOKUPS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        Self::remove(self.0);
    }
}

struct Resolver {
    vm: JavaVM,
    service: GlobalRef,
}

impl torrplay::MobileServices for Resolver {
    fn backup_headroom_mib(&self) -> Option<usize> {
        let mut env = self.vm.attach_current_thread().ok()?;
        let headroom = env
            .call_method(
                self.service.as_obj(),
                "backupHeadroomMiBForServer",
                "()I",
                &[],
            )
            .and_then(|value| value.i());
        if headroom.is_err() {
            let _ = env.exception_clear();
        }
        headroom.ok()?.try_into().ok()
    }

    fn permitted(&self) -> bool {
        let Ok(mut env) = self.vm.attach_current_thread() else {
            return false;
        };
        let result = env
            .call_method(self.service.as_obj(), "lanPermitted", "()Z", &[])
            .and_then(|value| value.z());
        if result.is_err() {
            let _ = env.exception_clear();
        }
        result.unwrap_or(false)
    }

    fn multicast(&self, acquire: bool) -> bool {
        let Ok(mut env) = self.vm.attach_current_thread() else {
            return false;
        };
        let result = env
            .call_method(
                self.service.as_obj(),
                "multicast",
                "(Z)Z",
                &[JValue::Bool(acquire.into())],
            )
            .and_then(|value| value.z());
        if result.is_err() {
            let _ = env.exception_clear();
        }
        result.unwrap_or(false)
    }

    fn reset_checkpoints(&self) {
        if let Ok(mut env) = self.vm.attach_current_thread()
            && env
                .call_method(self.service.as_obj(), "resetCheckpoints", "()V", &[])
                .is_err()
        {
            let _ = env.exception_clear();
        }
    }

    fn library_replaced(&self, remote: bool) {
        if let Ok(mut env) = self.vm.attach_current_thread()
            && env
                .call_method(
                    self.service.as_obj(),
                    "libraryReplaced",
                    "(Z)V",
                    &[JValue::Bool(remote.into())],
                )
                .is_err()
        {
            let _ = env.exception_clear();
        }
    }
}

struct Query {
    resolver: Arc<Resolver>,
    pending: Pending,
    signal: Option<GlobalRef>,
}

impl Query {
    fn start(&mut self, host: &str) -> jni::errors::Result<()> {
        let mut env = self.resolver.vm.attach_current_thread()?;
        let result = env.with_local_frame(8, |env| {
            let name = env.new_string(host)?;
            let signal = env.new_object("android/os/CancellationSignal", "()V", &[])?;
            self.signal = Some(env.new_global_ref(&signal)?);
            env.call_method(
                self.resolver.service.as_obj(),
                "lookup",
                "(JLjava/lang/String;Landroid/os/CancellationSignal;)V",
                &[
                    JValue::Long(self.pending.0),
                    JValue::Object(&name),
                    JValue::Object(&signal),
                ],
            )?;
            Ok(())
        });
        if result.is_err() {
            let _ = env.exception_clear();
        }
        result
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        // Remove the callback before canceling. Android can race a late
        // answer with cancellation, even across service restarts.
        if Pending::remove(self.pending.0).is_some()
            && let Some(signal) = &self.signal
            && let Ok(mut env) = self.resolver.vm.attach_current_thread()
            && env
                .call_method(signal.as_obj(), "cancel", "()V", &[])
                .is_err()
        {
            let _ = env.exception_clear();
        }
    }
}

pub fn install(
    env: &JNIEnv<'_>,
    service: &JObject<'_>,
    engine: &torrplay_engine::LibrqbitEngine,
    listener: &crate::lan::Listener,
) -> anyhow::Result<()> {
    let resolver = Arc::new(Resolver {
        vm: env.get_java_vm()?,
        service: env.new_global_ref(service)?,
    });
    let _ = listener.services.set(resolver.clone());
    let installed = engine.set_network_resolver(move |host| {
        let resolver = resolver.clone();
        async move {
            let (pending, answer) = Pending::register();
            let mut query = Query {
                resolver,
                pending,
                signal: None,
            };
            query.start(&host).map_err(io::Error::other)?;
            let addresses = answer.await.map_err(io::Error::other)?;
            Ok(addresses
                .split(',')
                .filter_map(|s| s.parse::<IpAddr>().ok())
                .collect())
        }
    });
    anyhow::ensure!(installed, "network resolver unavailable");
    Ok(())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_BackendService_resolved(
    mut env: JNIEnv,
    _: JObject,
    id: jni::sys::jlong,
    addresses: JString,
) {
    if let Some(tx) = Pending::remove(id) {
        let answer = env
            .get_string(&addresses)
            .map(String::from)
            .unwrap_or_default();
        let _ = tx.send(answer);
    }
}

#[test]
fn late_dns_answer_cannot_complete_another_query() {
    let (old, mut canceled) = Pending::register();
    let id = old.0;
    drop(old);
    let (current, mut answer) = Pending::register();
    assert!(Pending::remove(id).is_none());
    assert_eq!(
        canceled.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    );
    Pending::remove(current.0)
        .unwrap()
        .send("::1".into())
        .unwrap();
    assert_eq!(answer.try_recv().unwrap(), "::1");
    assert!(Pending::remove(current.0).is_none());
}
