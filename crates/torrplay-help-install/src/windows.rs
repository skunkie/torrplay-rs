// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Cross-session, process-owned setup notifications.

#![allow(unsafe_code)]

use std::fs::File;
use std::io;
use std::mem::size_of_val;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::null_mut;
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_CALL_NOT_IMPLEMENTED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_FUNCTION,
    ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, LocalFree, SetLastError, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::{
    Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, SECURITY_ATTRIBUTES,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandle,
    GetFileInformationByHandleEx,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, OpenEventW, ResetEvent, SYNCHRONIZATION_SYNCHRONIZE,
    SetEvent, WaitForSingleObject,
};

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn create_event(name: &str, signaled: bool) -> io::Result<(OwnedHandle, bool)> {
    // All sessions may observe the event. Only setup and the owner can modify it.
    let permissions = wide("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;0x00100000;;;WD)");
    let name = wide(name);
    let mut descriptor = null_mut();
    // SAFETY: The UTF-16 strings are terminated. The descriptor returned by
    // Windows stays alive through CreateEventW and is released with LocalFree.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            permissions.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        SetLastError(0);
        let handle = CreateEventW(&attributes, 1, i32::from(signaled), name.as_ptr());
        let error = io::Error::last_os_error();
        LocalFree(descriptor);
        if handle.is_null() {
            Err(error)
        } else {
            Ok((
                OwnedHandle::from_raw_handle(handle),
                error.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32),
            ))
        }
    }
}

fn open_event(name: &str, access: u32) -> io::Result<Option<OwnedHandle>> {
    let name = wide(name);
    // SAFETY: Windows borrows the terminated name and returns an owned handle.
    unsafe {
        let handle = OpenEventW(access, 0, name.as_ptr());
        if !handle.is_null() {
            return Ok(Some(OwnedHandle::from_raw_handle(handle)));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            Ok(None)
        } else {
            Err(error)
        }
    }
}

pub(super) fn event_exists(name: &str) -> io::Result<bool> {
    Ok(open_event(name, SYNCHRONIZATION_SYNCHRONIZE)?.is_some())
}

fn event_signaled(event: &OwnedHandle) -> io::Result<bool> {
    // SAFETY: event is an owned manual-reset event; the zero timeout never waits.
    match unsafe { WaitForSingleObject(event.as_raw_handle(), 0) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

fn reset_event(event: &OwnedHandle) -> io::Result<()> {
    // SAFETY: the event is open with permission to modify its state.
    if unsafe { ResetEvent(event.as_raw_handle()) } != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn msi_event() -> io::Result<(String, OwnedHandle)> {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    let token = format!("{}-{}", std::process::id(), time.as_nanos());
    let (event, _) = create_event(&format!(r"Global\TorrPlay.Help.Msi.{token}"), false)?;
    Ok((token, event))
}

const PREFLIGHT_PREFIX: &str = r"Global\TorrPlay.Help.Preflight.";

fn file_identity(executable: &Path) -> io::Result<Option<String>> {
    let file = match File::open(executable) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    identity_with_fallback(wide_file_identity(&file), || legacy_file_identity(&file)).map(Some)
}

fn wide_file_identity(file: &File) -> io::Result<(u64, u128)> {
    let mut identity = FILE_ID_INFO::default();
    // SAFETY: file and identity stay alive through this call, with a buffer
    // matching FileIdInfo in both type and size.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            std::ptr::from_mut(&mut identity).cast(),
            size_of_val(&identity) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((
        identity.VolumeSerialNumber,
        u128::from_le_bytes(identity.FileId.Identifier),
    ))
}

fn legacy_file_identity(file: &File) -> io::Result<(u32, u64)> {
    let mut identity = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the file handle and writable output buffer remain live.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut identity) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = u64::from(identity.nFileIndexHigh) << 32 | u64::from(identity.nFileIndexLow);
    Ok((identity.dwVolumeSerialNumber, index))
}

fn identity_with_fallback(
    wide: io::Result<(u64, u128)>,
    legacy: impl FnOnce() -> io::Result<(u32, u64)>,
) -> io::Result<String> {
    match wide {
        Ok((volume, index)) => Ok(format!("wide.{volume:016x}.{index:032x}")),
        Err(error)
            if matches!(
                error.raw_os_error().map(|code| code as u32),
                Some(
                    ERROR_INVALID_FUNCTION
                        | ERROR_INVALID_PARAMETER
                        | ERROR_NOT_SUPPORTED
                        | ERROR_CALL_NOT_IMPLEMENTED
                )
            ) =>
        {
            // FAT and exFAT can reject the 128-bit file ID query. Their
            // ordinary volume serial and file index identify the open file.
            let (volume, index) = legacy()?;
            Ok(format!("legacy.{volume:08x}.{index:016x}"))
        }
        Err(error) => Err(error),
    }
}

fn named_preflight_signaled(name: &str) -> io::Result<bool> {
    if let Some(event) = open_event(name, SYNCHRONIZATION_SYNCHRONIZE)? {
        event_signaled(&event)
    } else {
        Ok(false)
    }
}

pub(super) fn preflight_active(executable: &Path) -> io::Result<bool> {
    if let Some(identity) = file_identity(executable)? {
        named_preflight_signaled(&format!("{PREFLIGHT_PREFIX}{identity}"))
    } else {
        Ok(false)
    }
}

/// A preflight event created by this execute sequence. An already signaled
/// event can belong to the outer MSI during a nested uninstall.
pub(super) struct PreflightEvent {
    pub(super) identity: String,
    event: Option<OwnedHandle>,
}

impl PreflightEvent {
    pub(super) fn keep_until_sequence_exit(mut self) {
        // MSI can unload this DLL between calls. The process owns the handle
        // until exit; the sequence's exit action clears the signal first.
        if let Some(event) = self.event.take() {
            std::mem::forget(event);
        }
    }
}

impl Drop for PreflightEvent {
    fn drop(&mut self) {
        if let Some(event) = &self.event {
            let _ = reset_event(event);
        }
    }
}

pub(super) fn preflight_event(executable: &Path) -> io::Result<Option<PreflightEvent>> {
    let Some(identity) = file_identity(executable)? else {
        return Ok(None);
    };
    let name = format!("{PREFLIGHT_PREFIX}{identity}");
    // Borrow an active gate using only observation rights. CreateEventW
    // requests full access when opening an event owned by another context.
    if named_preflight_signaled(&name)? {
        return Ok(None);
    }
    let (event, already_exists) = match create_event(&name, true) {
        Ok(created) => created,
        Err(error)
            if error.kind() == io::ErrorKind::PermissionDenied
                && named_preflight_signaled(&name)? =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if already_exists {
        if event_signaled(&event)? {
            return Ok(None);
        }
        // SAFETY: this handle grants modify access to the manual-reset event.
        if unsafe { SetEvent(event.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(Some(PreflightEvent {
        identity,
        event: Some(event),
    }))
}

pub(super) fn release_preflight_event(identity: &str) -> io::Result<()> {
    let Some((kind, data)) = identity.split_once('.') else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let Some((volume, index)) = data.split_once('.') else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if !matches!(
        (kind, volume.len(), index.len()),
        ("wide", 16, 32) | ("legacy", 8, 16)
    ) || !volume
        .bytes()
        .chain(index.bytes())
        .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if let Some(event) = open_event(&format!("{PREFLIGHT_PREFIX}{identity}"), EVENT_MODIFY_STATE)? {
        reset_event(&event)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_uses_legacy_identity_when_the_volume_rejects_wide_ids() -> io::Result<()> {
        let file = tempfile::tempfile()?;
        let (volume, index) = legacy_file_identity(&file)?;
        let unsupported = Err(io::Error::from_raw_os_error(ERROR_INVALID_PARAMETER as i32));
        let identity = identity_with_fallback(unsupported, || legacy_file_identity(&file))?;
        assert_eq!(identity, format!("legacy.{volume:08x}.{index:016x}"));
        Ok(())
    }

    #[test]
    fn preflight_does_not_mask_other_windows_errors() {
        use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;

        let denied = Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32));
        let result = identity_with_fallback(denied, || panic!("unexpected fallback"));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }
}
