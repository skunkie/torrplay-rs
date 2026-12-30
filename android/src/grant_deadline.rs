// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

//! Android suspends the monotonic clock during deep sleep. Use the boot
//! clock for both admission and the timer that releases stalled readers.

use std::time::Duration;

#[cfg(any(target_os = "android", target_os = "linux"))]
mod platform {
    use super::*;
    use rustix::time::{
        ClockId, Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec,
        clock_gettime, timerfd_create, timerfd_settime,
    };
    use std::sync::Arc;
    use tokio::io::unix::AsyncFd;

    #[derive(Clone)]
    pub struct GrantDeadline {
        end: Timespec,
        timer: Arc<AsyncFd<rustix::fd::OwnedFd>>,
    }

    impl GrantDeadline {
        pub fn after(lifetime: Duration) -> anyhow::Result<Self> {
            let end = clock_gettime(ClockId::Boottime) + Timespec::try_from(lifetime)?;
            let timer = timerfd_create(
                TimerfdClockId::Boottime,
                TimerfdFlags::NONBLOCK | TimerfdFlags::CLOEXEC,
            )?;
            timerfd_settime(
                &timer,
                TimerfdTimerFlags::ABSTIME,
                &Itimerspec {
                    it_interval: Timespec::default(),
                    it_value: end,
                },
            )?;
            // SAFETY: AsyncFd takes exclusive ownership of this OwnedFd.
            // Nothing can replace or close the descriptor before it is dropped.
            let timer = unsafe { AsyncFd::register(timer)? };
            Ok(Self {
                end,
                timer: Arc::new(timer),
            })
        }

        pub fn expired(&self) -> bool {
            clock_gettime(ClockId::Boottime) >= self.end
        }

        pub async fn wait(&self) {
            // Never consume the one-shot event. Every outstanding request
            // under the same grant must see it, including stalled bodies.
            // Fail closed if the runtime stops servicing the descriptor.
            if !self.expired() {
                drop(self.timer.readable().await);
            }
        }
    }

    // A short timer fires on either clock on an awake CI host. Ask the
    // kernel which clock will actually advance through suspend.
    #[cfg(all(test, target_os = "linux"))]
    #[tokio::test]
    async fn grant_deadline_and_kernel_timer_use_the_suspend_aware_boot_clock() -> anyhow::Result<()>
    {
        use std::os::fd::AsRawFd;

        let lifetime = Duration::from_secs(86_400);
        let span = Timespec::try_from(lifetime)?;
        let earliest = clock_gettime(ClockId::Boottime) + span;
        let deadline = GrantDeadline::after(lifetime)?;
        let latest = clock_gettime(ClockId::Boottime) + span;
        assert!((earliest..=latest).contains(&deadline.end));
        let fd = deadline.timer.as_raw_fd();
        let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))?;
        let id = info
            .lines()
            .find_map(|line| line.strip_prefix("clockid:"))
            .ok_or_else(|| anyhow::anyhow!("timerfd clock ID missing"))?;
        assert_eq!(id.trim().parse::<i32>()?, ClockId::Boottime as i32);
        Ok(())
    }
}

// Other desktop hosts only build the Android adapter for tests.
#[cfg(not(any(target_os = "android", target_os = "linux")))]
mod platform {
    use super::*;

    #[derive(Clone)]
    pub struct GrantDeadline(tokio::time::Instant);

    impl GrantDeadline {
        pub fn after(lifetime: Duration) -> anyhow::Result<Self> {
            Ok(Self(tokio::time::Instant::now() + lifetime))
        }
        pub fn expired(&self) -> bool {
            tokio::time::Instant::now() >= self.0
        }
        pub async fn wait(&self) {
            tokio::time::sleep_until(self.0).await
        }
    }
}

pub(crate) use platform::GrantDeadline;
