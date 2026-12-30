// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

//! Android keeps separate write capacity for local and remote administration.
//! Apply this to matched methods inside the shared authorization middleware.

use std::sync::Arc;

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::MethodRouter,
};
use tokio::sync::{Notify, Semaphore};
use tokio_util::task::TaskTracker;

use crate::{problem::Problem, request_task};

/// Attach admission at method registration so new operations inherit it
/// automatically and a method mismatch still reaches the normal 405 handler.
pub(super) struct NativeRoutes<S> {
    router: axum::Router<S>,
    embedded: bool,
}

impl<S: Clone + Send + Sync + 'static> NativeRoutes<S> {
    pub(super) fn new(embedded: bool) -> Self {
        Self {
            router: axum::Router::new(),
            embedded,
        }
    }

    pub(super) fn route(self, path: &str, methods: MethodRouter<S>) -> Self {
        self.register(path, methods, Lifetime::Service)
    }

    pub(super) fn connection_route(self, path: &str, methods: MethodRouter<S>) -> Self {
        self.register(path, methods, Lifetime::Connection)
    }

    fn register(mut self, path: &str, methods: MethodRouter<S>, lifetime: Lifetime) -> Self {
        let methods = if self.embedded {
            lifetime.protect(methods)
        } else {
            methods
        };
        self.router = self.router.route(path, methods);
        self
    }

    pub(super) fn finish(self) -> axum::Router<S> {
        self.router
    }
}

#[derive(Clone)]
pub struct MutationBudget {
    pub slots: Arc<Semaphore>,
    pub tasks: TaskTracker,
    pub changed: Arc<Notify>,
}

// Android host tests mount synthetic handlers under the production budget.
#[cfg(feature = "test-support")]
impl MutationBudget {
    pub fn protect<S: Clone + Send + Sync + 'static>(methods: MethodRouter<S>) -> MethodRouter<S> {
        Lifetime::Service.protect(methods)
    }
}

#[derive(Clone, Copy)]
enum Lifetime {
    Service,
    Connection,
}

impl Lifetime {
    fn protect<S: Clone + Send + Sync + 'static>(
        self,
        methods: MethodRouter<S>,
    ) -> MethodRouter<S> {
        methods.route_layer(axum::middleware::from_fn_with_state(self, admit))
    }
}

async fn admit(State(lifetime): State<Lifetime>, request: Request, next: Next) -> Response {
    if request.method().is_safe() {
        return next.run(request).await;
    }
    let Some(budget) = request.extensions().get::<MutationBudget>().cloned() else {
        return next.run(request).await;
    };
    let Ok(slot) = budget.slots.try_acquire_owned() else {
        return Problem::engine_unavailable("Too many concurrent writes.", None).into_response();
    };
    if budget.tasks.is_closed() {
        return Problem::engine_unavailable("The service is stopping.", None).into_response();
    }
    let work = async move {
        let _slot = slot;
        let response = next.run(request).await;
        budget.changed.notify_one();
        response
    };
    if matches!(lifetime, Lifetime::Connection) {
        return work.await;
    }
    budget
        .tasks
        .spawn(request_task::inherit(work))
        .await
        .unwrap_or_else(|error| {
            tracing::error!(%error, "an admitted write failed");
            Problem::internal().into_response()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, extract::ConnectInfo, http::StatusCode};
    use torrplay_core::{credentials::PasswordHash, fake::FakeEngine};
    use tower::ServiceExt;

    #[tokio::test]
    async fn connection_owned_write_is_cancelled_even_on_a_renamed_route() {
        let budget = MutationBudget {
            slots: Arc::new(Semaphore::new(1)),
            tasks: TaskTracker::new(),
            changed: Arc::default(),
        };
        let router = NativeRoutes::<()>::new(true)
            .connection_route(
                "/reservation",
                axum::routing::post(std::future::pending::<StatusCode>),
            )
            .finish();
        let request = Request::post("/reservation")
            .extension(budget.clone())
            .body(Body::empty())
            .unwrap();
        let mut response = Box::pin(router.oneshot(request));
        assert!(futures_util::poll!(&mut response).is_pending());
        assert_eq!(budget.slots.available_permits(), 0);
        drop(response);
        assert_eq!(budget.slots.available_permits(), 1);
        assert!(budget.tasks.is_empty());
        budget.tasks.close();
        budget.tasks.wait().await;
    }

    #[tokio::test]
    async fn nested_write_keeps_request_identity_and_observes_retirement_after_disconnect() {
        use crate::telemetry;
        use torrplay_core::engine::TransferOwner;

        let dir = tempfile::tempdir().unwrap();
        let (store, _) = torrplay_store::Store::open(dir.path()).unwrap();
        let app = Arc::new(crate::App::new(Arc::new(FakeEngine::new()), store));
        let budget = MutationBudget {
            slots: Arc::new(Semaphore::new(1)),
            tasks: TaskTracker::new(),
            changed: Arc::default(),
        };
        let owner = TransferOwner::default();
        let (report, mut results) = tokio::sync::mpsc::channel(1);
        let service = app.clone();
        // A suffix cannot change the lifetime chosen at registration.
        let router = NativeRoutes::<()>::new(true)
            .route(
                "/other/preloads",
                axum::routing::post(move || async move {
                    let result = service
                        .complete_write(|_, _lane| async {
                            let current = TransferOwner::current();
                            let retired = current.as_ref().is_some_and(TransferOwner::retired);
                            Ok((telemetry::current_request_id(), current, retired))
                        })
                        .await;
                    report.send(result).await.unwrap();
                    StatusCode::OK
                }),
            )
            .finish()
            .layer(axum::middleware::from_fn(telemetry::assign_request_id));
        let request = Request::post("/other/preloads")
            .header(telemetry::REQUEST_ID, "test-write")
            .extension(budget.clone())
            .body(Body::empty())
            .unwrap();

        // Poll once on the current-thread runtime. Retire before the
        // admitted task runs, after its caller has lost the connection.
        let mut response = Box::pin(owner.scope(router.oneshot(request)));
        assert!(futures_util::poll!(&mut response).is_pending());
        drop(response);
        owner.retire();
        budget.tasks.close();
        budget.tasks.wait().await;
        let (id, current, retired) = results.try_recv().unwrap().unwrap();
        assert_eq!(id.as_deref(), Some("test-write"));
        assert_eq!(current, Some(owner));
        assert!(retired);
        assert_eq!(budget.slots.available_permits(), 1);
        assert!(TransferOwner::current().is_none());
        assert!(telemetry::current_request_id().is_none());
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn saturation_preserves_host_authentication_routing_and_problem_details() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = torrplay_store::Store::open(dir.path()).unwrap();
        let app = Arc::new(crate::App::new(Arc::new(FakeEngine::new()), store));
        let address = "192.168.1.2:8642".parse::<std::net::SocketAddr>().unwrap();
        let budget = MutationBudget {
            slots: Arc::new(Semaphore::new(0)),
            tasks: TaskTracker::new(),
            changed: Arc::default(),
        };
        let routers = [
            crate::private_router(app.clone()),
            crate::lan_router(
                app.clone(),
                crate::LanBinding {
                    address,
                    hosts: Default::default(),
                    owner: Default::default(),
                },
            ),
        ];
        let request = |method: &str, path: &str, host: &str, local: bool| {
            Request::builder()
                .method(method)
                .uri(path)
                .header("host", host)
                .extension(ConnectInfo(if local {
                    address
                } else {
                    "203.0.113.5:6000".parse().unwrap()
                }))
                .extension(budget.clone())
                .body(Body::empty())
                .unwrap()
        };
        for router in &routers {
            for (method, path, host, local, status) in [
                ("PATCH", "/api/v1/settings", "wrong.example", true, 421),
                ("PATCH", "/api/v1/unmounted", "localhost", true, 404),
                ("PATCH", "/api/v1/settings", "localhost", false, 403),
                ("POST", "/api/v1/settings", "localhost", true, 405),
                ("GET", "/livez", "localhost", true, 200),
                ("PATCH", "/api/v1/settings", "localhost", true, 503),
            ] {
                let response = router
                    .clone()
                    .oneshot(request(method, path, host, local))
                    .await
                    .unwrap();
                assert_eq!(response.status(), status, "{method} {path} {host}");
                if status == 503 {
                    assert_eq!(
                        response.headers()["content-type"],
                        "application/problem+json"
                    );
                    let body = axum::body::to_bytes(response.into_body(), 4096)
                        .await
                        .unwrap();
                    let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(problem["status"], 503);
                    assert!(
                        problem["type"]
                            .as_str()
                            .unwrap()
                            .ends_with("engine-unavailable")
                    );
                }
            }
        }
        app.credentials().set_password(
            PasswordHash::new("invented test password").unwrap(),
            app.now(),
        );
        for router in routers {
            let response = router
                .oneshot(request("PUT", "/api/v1/backup", "localhost", true))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        budget.tasks.close();
        budget.tasks.wait().await;
        app.close_store().await.unwrap();
    }
}
