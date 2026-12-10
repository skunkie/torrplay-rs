// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod native {
    use std::io;

    pub(in crate::heap_trim) const MEMORY_METRIC: &str = "anonymous_rss";

    pub(in crate::heap_trim) fn memory_bytes() -> io::Result<u64> {
        let status = std::fs::read_to_string("/proc/self/status")?;
        anonymous_rss(&status).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid RssAnon in /proc/self/status",
            )
        })
    }

    fn anonymous_rss(status: &str) -> Option<u64> {
        let mut field = status
            .lines()
            .find_map(|line| line.strip_prefix("RssAnon:"))?
            .split_whitespace();
        let kib = field.next()?.parse::<u64>().ok()?;
        (field.next()? == "kB").then_some(())?;
        kib.checked_mul(1024)
    }

    #[allow(unsafe_code)]
    pub(in crate::heap_trim) fn trim_heap() -> io::Result<()> {
        // SAFETY: glibc's malloc_trim is thread-safe and accepts a byte count.
        unsafe { libc::malloc_trim(0) };
        Ok(())
    }

    #[cfg(test)]
    #[test]
    fn anonymous_rss_excludes_file_backed_pages() {
        let status = "VmRSS:\t256 kB\nRssAnon:\t128 kB\nRssFile:\t128 kB\n";
        assert_eq!(anonymous_rss(status), Some(128 * 1024));
        assert_eq!(anonymous_rss("VmRSS: 256 kB"), None);
        assert_eq!(anonymous_rss("RssAnon: 128 MB"), None);
    }
}

#[cfg(target_os = "macos")]
mod native {
    use std::ffi::c_void;
    use std::io;
    use std::mem::MaybeUninit;
    use std::ptr;

    pub(in crate::heap_trim) const MEMORY_METRIC: &str = "physical_footprint";

    #[allow(unsafe_code)]
    pub(in crate::heap_trim) fn memory_bytes() -> io::Result<u64> {
        let mut usage = MaybeUninit::<libc::rusage_info_v0>::uninit();
        // SAFETY: getpid identifies this process and V0 writes a rusage_info_v0
        // into the aligned buffer. The buffer is read only after success.
        unsafe {
            if libc::proc_pid_rusage(
                libc::getpid(),
                libc::RUSAGE_INFO_V0,
                usage.as_mut_ptr().cast(),
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(usage.assume_init().ri_phys_footprint)
        }
    }

    #[allow(unsafe_code)]
    pub(in crate::heap_trim) fn trim_heap() -> io::Result<()> {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut c_void, goal: usize) -> usize;
        }
        // SAFETY: a null zone selects the process's registered malloc zones.
        // A zero goal requests best-effort release of all available pages.
        unsafe { malloc_zone_pressure_relief(ptr::null_mut(), 0) };
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod native {
    use std::io;
    use std::mem::size_of;

    use windows_sys::Win32::System::Memory::{
        GetProcessHeap, HeapOptimizeResources, HeapSetInformation,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::SystemServices::{
        HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, HEAP_OPTIMIZE_RESOURCES_INFORMATION,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    pub(in crate::heap_trim) const MEMORY_METRIC: &str = "private_commit";

    #[allow(unsafe_code)]
    pub(in crate::heap_trim) fn memory_bytes() -> io::Result<u64> {
        let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let mut counters = PROCESS_MEMORY_COUNTERS_EX {
            cb: size,
            ..Default::default()
        };
        // SAFETY: the handle is the current-process pseudo-handle and the
        // supplied size identifies the writable extended counters structure.
        if unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut counters).cast(), size) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(counters.PrivateUsage as u64)
    }

    #[allow(unsafe_code)]
    pub(in crate::heap_trim) fn trim_heap() -> io::Result<()> {
        let options = HEAP_OPTIMIZE_RESOURCES_INFORMATION {
            Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION,
            Flags: 0,
        };
        // SAFETY: GetProcessHeap returns the process-owned default heap. The
        // options pointer and size match the HeapOptimizeResources class.
        unsafe {
            let heap = GetProcessHeap();
            if heap.is_null()
                || HeapSetInformation(
                    heap,
                    HeapOptimizeResources,
                    (&raw const options).cast(),
                    size_of::<HEAP_OPTIMIZE_RESOURCES_INFORMATION>(),
                ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

pub(super) use native::{MEMORY_METRIC, memory_bytes, trim_heap};
