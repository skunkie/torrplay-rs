// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

//! Platform policy is fixed before the application is shared with workers.
//! Both listeners use the same policy, even before discovery has a binding.

use std::sync::Arc;

use crate::App;
use torrplay_core::engine::Engine;

#[derive(Default)]
pub enum Platform {
    #[default]
    Standard,
    Android(Arc<dyn MobileServices>),
}

impl Platform {
    pub(crate) fn is_android(&self) -> bool {
        matches!(self, Self::Android(_))
    }
}

/// Live device capabilities. A missing memory measurement rejects the archive
/// operation instead of falling back to the standard server's limits.
pub trait MobileServices: Send + Sync {
    fn backup_headroom_mib(&self) -> Option<usize>;
    fn permitted(&self) -> bool {
        true
    }
    fn multicast(&self, acquire: bool) -> bool;
    /// Revoke old grants synchronously at commit. No disk or JNI work.
    fn revoke_media_grants(&self) {}
    /// Called on a blocking worker while restore excludes new writers.
    fn reset_checkpoints(&self) {}
    /// Notify the shell only once restored records and settings are visible.
    fn library_replaced(&self, _remote: bool) {}
}

impl<E: Engine> App<E> {
    pub fn with_platform(mut self, platform: Platform) -> Self {
        self.platform = platform;
        self
    }

    pub(crate) fn mobile_services(&self) -> Option<&Arc<dyn MobileServices>> {
        match &self.platform {
            Platform::Standard => None,
            Platform::Android(services) => Some(services),
        }
    }
}
