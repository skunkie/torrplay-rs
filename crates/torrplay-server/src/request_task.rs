// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

//! Request work can outlive its HTTP connection. Capture the caller's context
//! before spawning, including the same revocable owner across nested tasks.
//! Library maintenance and recovery workers have their own lifetimes.

use tokio::task::JoinHandle;
use torrplay_core::engine::TransferOwner;
use tracing::Instrument;

use crate::telemetry;

/// Wrap a future for a task tracker or join set owned by the caller.
pub(crate) fn inherit<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let owner = TransferOwner::current();
    let id = telemetry::current_request_id();
    let run = async move {
        match owner {
            Some(owner) => owner.scope(work).await,
            None => work.await,
        }
    };
    async move {
        match id {
            Some(id) => telemetry::CURRENT_REQUEST.scope(id, run).await,
            None => run.await,
        }
    }
    .in_current_span()
}

/// Spawn a request operation whose caller retains the join handle.
pub(crate) fn spawn<F>(work: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(inherit(work))
}
