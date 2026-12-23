// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::io;
#[cfg(feature = "listener")]
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

#[cfg(any(windows, target_os = "macos"))]
use object::read::ReadRef;

use crate::collector::{Tracker, check_capture};

const MAPPING_LIMIT: usize = 128;
const PATH_MAX_BYTES: usize = 4096;

fn mapping_path(path: &str) -> io::Result<String> {
    if path.len() > PATH_MAX_BYTES {
        return Err(path_limit());
    }
    Ok(path.to_owned())
}

fn path_limit() -> io::Error {
    io::Error::other(MappingLimit {
        resource: "bytes per module path",
        maximum: PATH_MAX_BYTES,
    })
}
#[cfg(target_os = "macos")]
const OBJECT_READ_MAX_BYTES: u64 = 128 * 1024;

#[derive(Debug)]
pub(crate) struct MappingLimit {
    resource: &'static str,
    maximum: usize,
}

impl std::fmt::Display for MappingLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Profiler capture exceeds the limit of {} {}",
            self.maximum, self.resource
        )
    }
}

impl std::error::Error for MappingLimit {}

pub(crate) fn mapping_limit() -> io::Error {
    io::Error::other(MappingLimit {
        resource: "executable mappings",
        maximum: MAPPING_LIMIT,
    })
}

#[derive(Default)]
pub(crate) struct Mapping {
    pub start: u64,
    pub end: u64,
    pub offset: u64,
    pub path: String,
    pub build_id: String,
}

pub(crate) fn mappings(
    addresses: &[u64],
    cancelled: &AtomicBool,
    deadline: Instant,
) -> io::Result<Vec<Mapping>> {
    let mut mappings = native_mappings(addresses, cancelled, deadline)?;
    mappings.sort_by_key(|mapping| !mapping.contains_profiler());
    Ok(mappings)
}

impl Mapping {
    pub(crate) fn contains_profiler(&self) -> bool {
        let address = crate::profile::capture_pprof as *const () as u64;
        (self.start..self.end).contains(&address)
    }
}

#[cfg(windows)]
struct PeImage {
    process: windows_sys::Win32::Foundation::HANDLE,
    start: u64,
    size: u64,
}

#[cfg(windows)]
impl PeImage {
    fn read(&self, offset: u64, output: &mut [u8]) -> Option<()> {
        use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;

        let length = output.len();
        if offset.checked_add(length as u64)? > self.size {
            return None;
        }
        let mut copied = 0;
        // SAFETY: Windows checks accessibility of the source address. The
        // destination is writable for the supplied length. An unloaded
        // image may fail this read without accessing invalid memory.
        let result = unsafe {
            ReadProcessMemory(
                self.process,
                (self.start + offset) as *const _,
                output.as_mut_ptr().cast(),
                length,
                &mut copied,
            )
        };
        (result != 0 && copied == length).then_some(())
    }

    fn identity(&self) -> Option<String> {
        use object::pe::{ImageDosHeader, ImageNtHeaders32, ImageNtHeaders64};
        use object::read::pe::ImageNtHeaders;

        let mut prefix = [0; std::mem::size_of::<ImageDosHeader>()];
        self.read(0, &mut prefix)?;
        let dos = ImageDosHeader::parse(prefix.as_slice()).ok()?;
        let offset = u64::from(dos.nt_headers_offset());
        let mut buffer = [0; 4096];
        let length = usize::try_from(self.size.checked_sub(offset)?)
            .ok()?
            .min(buffer.len());
        self.read(offset, &mut buffer[..length])?;
        let pe = &buffer[..length];
        if ImageNtHeaders64::parse(pe, &mut 0).is_ok() {
            self.read_identity::<ImageNtHeaders64>(pe)
        } else {
            self.read_identity::<ImageNtHeaders32>(pe)
        }
    }

    fn read_identity<Header: object::read::pe::ImageNtHeaders>(&self, pe: &[u8]) -> Option<String> {
        use object::read::pe::ImageOptionalHeader;

        let (headers, directories) = Header::parse(pe, &mut 0).ok()?;
        if let Some(directory) = directories.get(object::pe::IMAGE_DIRECTORY_ENTRY_DEBUG)
            && let Some(id) = self.codeview_id(directory)
        {
            return Some(id);
        }
        Some(format!(
            "{:08x}{:x}",
            headers
                .file_header()
                .time_date_stamp
                .get(object::LittleEndian),
            headers.optional_header().size_of_image(),
        ))
    }

    fn codeview_id(&self, directory: &object::pe::ImageDataDirectory) -> Option<String> {
        use object::pe::{IMAGE_DEBUG_TYPE_CODEVIEW, ImageDebugDirectory};

        let offset = u64::from(directory.virtual_address.get(object::LittleEndian));
        let size = directory.size.get(object::LittleEndian) as usize;
        let count = size / std::mem::size_of::<ImageDebugDirectory>();
        let mut buffer = [0; 4096];
        let data = buffer.get_mut(..size)?;
        self.read(offset, data)?;
        let entries = data.read_slice_at::<ImageDebugDirectory>(0, count).ok()?;
        for entry in entries {
            if entry.typ.get(object::LittleEndian) != IMAGE_DEBUG_TYPE_CODEVIEW
                || entry.size_of_data.get(object::LittleEndian) < 24
            {
                continue;
            }
            // The debug directory uses a virtual address for loaded bytes
            // and a distinct file offset for the on-disk representation.
            let rva = entry.address_of_raw_data.get(object::LittleEndian);
            let mut data = [0; 24];
            if rva == 0 || self.read(rva.into(), &mut data).is_none() || &data[..4] != b"RSDS" {
                continue;
            }
            let guid = &mut data[4..20];
            guid[..4].reverse();
            guid[4..6].reverse();
            guid[6..8].reverse();
            let age = u32::from_le_bytes(data[20..].try_into().ok()?);
            return Some(format!("{}{:x}", hex(&data[4..20]), age));
        }
        None
    }
}

#[cfg(target_os = "macos")]
struct MachoIdentity {
    build_id: String,
    executable_size: Option<u64>,
    install_name: Option<String>,
}

#[cfg(target_os = "macos")]
fn macho_identity<'a>(data: impl ReadRef<'a>) -> Option<MachoIdentity> {
    use object::read::macho::{LoadCommandVariant, MachHeader};

    let header = object::macho::MachHeader64::<object::Endianness>::parse(data, 0).ok()?;
    let endian = header.endian().ok()?;
    let mut commands = header.load_commands(endian, data, 0).ok()?;
    let mut build_id = String::new();
    let mut install_name = None;
    let mut text = None;
    let mut end = 0;
    while let Ok(Some(command)) = commands.next() {
        if let Ok(LoadCommandVariant::IdDylib(dylib)) = command.variant()
            && let Ok(name) = command.string(endian, dylib.dylib.name)
        {
            install_name = Some(String::from_utf8_lossy(name).into_owned());
        }
        if let Ok(Some(uuid)) = command.uuid() {
            build_id = hex(&uuid.uuid);
        }
        if let Ok(Some((segment, _))) = command.segment_64() {
            if segment.segname == *b"__TEXT\0\0\0\0\0\0\0\0\0\0" {
                text = Some(segment.vmaddr.get(endian));
            }
            if segment.initprot.get(endian) & object::macho::VM_PROT_EXECUTE
                != object::macho::VmProt(0)
            {
                end = end.max(
                    segment
                        .vmaddr
                        .get(endian)
                        .saturating_add(segment.vmsize.get(endian)),
                );
            }
        }
    }
    Some(MachoIdentity {
        build_id,
        executable_size: text.and_then(|start| end.checked_sub(start)),
        install_name,
    })
}

#[cfg(target_os = "macos")]
fn loaded_macho_identity(address: u64) -> Option<MachoIdentity> {
    unsafe extern "C" {
        fn mach_vm_read_overwrite(
            task: libc::mach_port_t,
            address: u64,
            size: u64,
            output: u64,
            copied: *mut u64,
        ) -> libc::kern_return_t;
    }

    fn read(address: u64, bytes: &mut [u8]) -> Option<()> {
        let mut copied = 0;
        // SAFETY: the kernel validates the source region and writes no more
        // than the length of the destination. A concurrent unload is an error.
        #[allow(deprecated)]
        let status = unsafe {
            mach_vm_read_overwrite(
                libc::mach_task_self(),
                address,
                bytes.len() as u64,
                bytes.as_mut_ptr() as u64,
                &mut copied,
            )
        };
        (status == 0 && copied == bytes.len() as u64).then_some(())
    }

    use object::read::macho::MachHeader;
    type Header = object::macho::MachHeader64<object::Endianness>;
    let mut prefix = [0; std::mem::size_of::<Header>()];
    read(address, &mut prefix)?;
    let header = Header::parse(prefix.as_slice(), 0).ok()?;
    let commands = header.sizeofcmds(header.endian().ok()?) as usize;
    let length = prefix.len() + commands;
    if length > OBJECT_READ_MAX_BYTES as usize {
        return None;
    }
    let mut bytes = vec![0; length];
    read(address, &mut bytes)?;
    macho_identity(bytes.as_slice())
}

fn hex(id: &[u8]) -> String {
    use std::fmt::Write;
    let mut encoded = String::new();
    for byte in id {
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

#[cfg(feature = "listener")]
pub(crate) fn open_regular(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    Ok(file)
}

pub(crate) fn sampled_addresses(snapshot: &Tracker) -> Vec<u64> {
    let mut addresses = Vec::with_capacity(
        crate::collector::LIVE_SAMPLE_LIMIT * crate::collector::STACK_FRAME_LIMIT + 1,
    );
    addresses.extend(
        snapshot
            .live_samples()
            .flat_map(|sample| sample.frames.into_iter().take_while(|frame| *frame != 0))
            .map(|address| address.saturating_sub(1).max(1) as u64),
    );
    addresses.push(crate::profile::capture_pprof as *const () as u64);
    addresses.sort_unstable();
    addresses.dedup();
    addresses
}

#[cfg(any(target_os = "linux", target_os = "android", windows))]
fn has_sampled_address(addresses: &[u64], start: u64, end: u64) -> bool {
    let first = addresses.partition_point(|address| *address < start);
    addresses.get(first).is_some_and(|address| *address < end)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn native_mappings(
    addresses: &[u64],
    cancelled: &AtomicBool,
    deadline: Instant,
) -> io::Result<Vec<Mapping>> {
    use std::ffi::{CStr, c_int, c_void};

    struct Images<'a> {
        mappings: Vec<Mapping>,
        executable: String,
        addresses: &'a [u64],
        page: usize,
        cancelled: &'a AtomicBool,
        deadline: Instant,
        error: Option<io::Error>,
    }

    unsafe extern "C" fn image(
        info: *mut libc::dl_phdr_info,
        _: usize,
        context: *mut c_void,
    ) -> c_int {
        // SAFETY: dl_iterate_phdr provides a live image record, and the
        // argument points to our exclusively borrowed context.
        let (info, context) = unsafe { (&*info, &mut *context.cast::<Images<'_>>()) };
        if let Err(error) = check_capture(context.cancelled, context.deadline) {
            context.error = Some(error);
            return 1;
        }
        if info.dlpi_phdr.is_null() {
            return 0;
        }
        // SAFETY: the callback's record describes this many program headers.
        let programs =
            unsafe { std::slice::from_raw_parts(info.dlpi_phdr, usize::from(info.dlpi_phnum)) };
        let base = info.dlpi_addr as usize;
        let path = || -> io::Result<String> {
            if info.dlpi_name.is_null() {
                mapping_path(&context.executable)
            } else {
                // SAFETY: the loader supplies a NUL-terminated name for this callback.
                let name = unsafe { CStr::from_ptr(info.dlpi_name) };
                if name.is_empty() {
                    mapping_path(&context.executable)
                } else {
                    if name.to_bytes().len() > PATH_MAX_BYTES {
                        return Err(path_limit());
                    }
                    mapping_path(&name.to_string_lossy())
                }
            }
        };

        let mut build_id = None;
        for program in programs {
            if program.p_type != libc::PT_LOAD || program.p_flags & object::elf::PF_X.0 == 0 {
                continue;
            }
            let address = base.saturating_add(program.p_vaddr as usize);
            let start = address - address % context.page;
            let end = address
                .saturating_add(program.p_memsz as usize)
                .saturating_add(context.page - 1)
                / context.page
                * context.page;
            if !has_sampled_address(context.addresses, start as u64, end as u64) {
                continue;
            }
            let offset = program.p_offset as usize;
            if context.mappings.len() == MAPPING_LIMIT {
                context.error = Some(mapping_limit());
                return 1;
            }
            context.mappings.push(Mapping {
                start: start as u64,
                end: end as u64,
                offset: (offset - offset % context.page) as u64,
                build_id: build_id
                    .get_or_insert_with(|| loaded_elf_id(programs, base).unwrap_or_default())
                    .clone(),
                path: match path() {
                    Ok(path) => path,
                    Err(error) => {
                        context.error = Some(error);
                        return 1;
                    }
                },
            });
        }
        0
    }

    // SAFETY: sysconf needs only a constant selector. dl_iterate_phdr calls
    // the callback synchronously with our context and pins its loader records.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let mut context = Images {
        mappings: Vec::new(),
        addresses,
        executable: std::env::current_exe()?.to_string_lossy().into_owned(),
        page: usize::try_from(page)
            .ok()
            .filter(|page| *page != 0)
            .ok_or_else(|| io::Error::other("unable to determine the page size"))?,
        cancelled,
        deadline,
        error: None,
    };
    unsafe { libc::dl_iterate_phdr(Some(image), (&raw mut context).cast()) };
    context.error.map_or(Ok(context.mappings), Err)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[cfg(target_pointer_width = "64")]
type NativeProgram = libc::Elf64_Phdr;
#[cfg(any(target_os = "linux", target_os = "android"))]
#[cfg(target_pointer_width = "32")]
type NativeProgram = libc::Elf32_Phdr;

#[cfg(any(target_os = "linux", target_os = "android"))]
fn loaded_elf_id(programs: &[NativeProgram], base: usize) -> Option<String> {
    use object::read::elf::NoteIterator;

    #[cfg(target_pointer_width = "64")]
    type Header = object::elf::FileHeader64<object::NativeEndian>;
    #[cfg(target_pointer_width = "32")]
    type Header = object::elf::FileHeader32<object::NativeEndian>;
    for note in programs
        .iter()
        .filter(|program| program.p_type == libc::PT_NOTE)
    {
        let Some(length) = usize::try_from(note.p_filesz)
            .ok()
            .filter(|size| *size <= 64 * 1024)
        else {
            continue;
        };
        let end = note.p_vaddr.checked_add(note.p_filesz)?;
        let loaded = programs.iter().any(|segment| {
            segment.p_type == libc::PT_LOAD
                && segment.p_flags & object::elf::PF_R.0 != 0
                && segment.p_vaddr <= note.p_vaddr
                && segment.p_vaddr.saturating_add(segment.p_filesz) >= end
        });
        if !loaded || length == 0 {
            continue;
        }
        let address = base.checked_add(note.p_vaddr as usize)?;
        if address == 0 {
            continue;
        }
        // SAFETY: the loader pins this image for the callback, and the note
        // is entirely inside a readable, file-backed PT_LOAD segment.
        let data = unsafe { std::slice::from_raw_parts(address as *const u8, length) };
        if let Ok(mut notes) =
            NoteIterator::<Header>::new(object::NativeEndian::default(), note.p_align, data)
        {
            while let Ok(Some(note)) = notes.next() {
                if note.name() == object::elf::ELF_NOTE_GNU
                    && note.n_type(object::NativeEndian::default()) == object::elf::NT_GNU_BUILD_ID
                    && note.desc().len() <= 64
                {
                    return Some(hex(note.desc()));
                }
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn native_mappings(
    addresses: &[u64],
    cancelled: &AtomicBool,
    deadline: Instant,
) -> io::Result<Vec<Mapping>> {
    let mut mappings: Vec<Mapping> = Vec::new();
    for &address in addresses {
        check_capture(cancelled, deadline)?;
        // SAFETY: dladdr treats the address as a lookup key and initializes
        // the supplied record on success, without dereferencing the frame.
        let mut info = std::mem::MaybeUninit::<libc::Dl_info>::uninit();
        if unsafe { libc::dladdr(address as *const _, info.as_mut_ptr()) } == 0 {
            continue;
        }
        // SAFETY: successful lookup initialized the record.
        let info = unsafe { info.assume_init() };
        let start = info.dli_fbase as u64;
        if let Some(mapping) = mappings.iter_mut().find(|mapping| mapping.start == start) {
            mapping.end = mapping.end.max(address + 1);
        } else if let Some(image) = loaded_macho_identity(start) {
            if mappings.len() == MAPPING_LIMIT {
                return Err(mapping_limit());
            }
            // Shared-cache mappings identify a dylib by its Mach-O install
            // name. For the executable, ask the kernel for an owned path.
            let path = image
                .install_name
                .or_else(|| macos_image_path(start))
                .unwrap_or_default();
            let end =
                (address + 1).max(start.saturating_add(image.executable_size.unwrap_or_default()));
            mappings.push(Mapping {
                start,
                end,
                path: mapping_path(&path)?,
                build_id: image.build_id,
                ..Mapping::default()
            });
        }
    }
    Ok(mappings)
}

#[cfg(target_os = "macos")]
fn macos_image_path(address: u64) -> Option<String> {
    let mut path = [0; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: proc_regionfilename receives a writable buffer of the specified
    // length. It queries our process mapping and never borrows a dyld path.
    let length = unsafe {
        libc::proc_regionfilename(
            libc::getpid(),
            address,
            path.as_mut_ptr().cast(),
            path.len() as u32,
        )
    };
    let length = usize::try_from(length).ok()?;
    let bytes = path.get(..length)?;
    let end = bytes.iter().position(|&byte| byte == 0).unwrap_or(length);
    (end != 0).then(|| String::from_utf8_lossy(&bytes[..end]).into_owned())
}

#[cfg(windows)]
fn native_mappings(
    addresses: &[u64],
    cancelled: &AtomicBool,
    deadline: Instant,
) -> io::Result<Vec<Mapping>> {
    use std::mem::{size_of, size_of_val};
    use windows_sys::Win32::System::ProcessStatus::{
        K32EnumProcessModules, K32GetModuleFileNameExW, K32GetModuleInformation, MODULEINFO,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    const LOADED_MODULE_LIMIT: usize = 1024;
    let mut handles = [std::ptr::null_mut(); LOADED_MODULE_LIMIT];
    let mut bytes = 0;
    // SAFETY: self process handle and writable, correctly sized buffers.
    let process = unsafe { GetCurrentProcess() };
    if unsafe {
        K32EnumProcessModules(
            process,
            handles.as_mut_ptr(),
            size_of_val(&handles) as u32,
            &mut bytes,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if bytes as usize > size_of_val(&handles) {
        return Err(io::Error::other(MappingLimit {
            resource: "loaded modules",
            maximum: LOADED_MODULE_LIMIT,
        }));
    }
    let mut mappings = Vec::new();
    let mut path = [0u16; 32768];
    for &handle in &handles[..bytes as usize / size_of_val(&handles[0])] {
        check_capture(cancelled, deadline)?;
        let mut info = MODULEINFO::default();
        // SAFETY: module enumeration returned these handles, the destination
        // buffers are correctly sized, and the APIs handle stale handles.
        if unsafe {
            K32GetModuleInformation(process, handle, &mut info, size_of::<MODULEINFO>() as u32)
        } == 0
        {
            continue;
        }
        let start = info.lpBaseOfDll as u64;
        let end = start + u64::from(info.SizeOfImage);
        if !has_sampled_address(addresses, start, end) {
            continue;
        }
        if mappings.len() == MAPPING_LIMIT {
            return Err(mapping_limit());
        }
        let length = unsafe {
            K32GetModuleFileNameExW(process, handle, path.as_mut_ptr(), path.len() as u32)
        } as usize;
        if length == 0 || length == path.len() {
            continue;
        }
        if length > PATH_MAX_BYTES {
            return Err(path_limit());
        }
        let path = mapping_path(&String::from_utf16_lossy(&path[..length]))?;
        let build_id = PeImage {
            process,
            start,
            size: end - start,
        }
        .identity()
        .unwrap_or_default();
        mappings.push(Mapping {
            start,
            end,
            path,
            build_id,
            ..Mapping::default()
        });
    }
    Ok(mappings)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
fn native_mappings(_: &[u64], _: &AtomicBool, _: Instant) -> io::Result<Vec<Mapping>> {
    Ok(Vec::new())
}

#[cfg(feature = "listener")]
#[derive(Default)]
pub(crate) struct Memory {
    pub os: serde_json::Value,
    pub allocator: serde_json::Value,
}

// Only the single native observation worker calls this. mallinfo2 acquires
// arena locks and can block, so never call it under the tracker lock.
#[cfg(feature = "listener")]
pub(crate) fn memory() -> Memory {
    Memory {
        os: os_memory(),
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        allocator: glibc::statistics(),
        #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
        allocator: serde_json::Value::Null,
    }
}

#[cfg(all(feature = "listener", target_os = "linux", target_env = "gnu"))]
mod glibc {
    use serde_json::{Value, json};

    type Mallinfo2 = unsafe extern "C" fn() -> libc::mallinfo2;

    pub(super) fn statistics() -> Value {
        // Runtime lookup keeps mallinfo2 optional. Other symbols still
        // determine the minimum glibc version required by the binary.
        // SAFETY: the symbol name is NUL-terminated, RTLD_DEFAULT searches
        // the process and glibc stays loaded for its entire lifetime.
        let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"mallinfo2".as_ptr()) };
        if symbol.is_null() {
            return Value::Null;
        }
        // SAFETY: glibc exports mallinfo2 with no parameters and a struct
        // of ten size_t fields returned by value, as declared by libc.
        let info = unsafe { std::mem::transmute::<*mut libc::c_void, Mallinfo2>(symbol)() };
        counters(info)
    }

    fn counters(info: libc::mallinfo2) -> Value {
        json!({
            "source": "glibc_mallinfo2",
            "arena_bytes": info.arena,
            "arena_in_use_bytes": info.uordblks,
            "arena_free_bytes": info.fordblks,
            "mmap_bytes": info.hblkhd,
            "mmap_count": info.hblks,
            "main_arena_top_bytes": info.keepcost,
        })
    }

    #[test]
    fn allocator_fields_preserve_size_t_and_separate_direct_mappings() {
        let used = usize::MAX / 2;
        let value = counters(libc::mallinfo2 {
            arena: used + 42,
            ordblks: 1,
            smblks: 2,
            hblks: 3,
            hblkhd: 4000,
            usmblks: 5,
            fsmblks: 6,
            uordblks: used,
            fordblks: 42,
            keepcost: 7,
        });
        assert_eq!(
            value,
            json!({
                "source": "glibc_mallinfo2", "arena_bytes": used + 42,
                "arena_in_use_bytes": used, "arena_free_bytes": 42,
                "mmap_bytes": 4000, "mmap_count": 3, "main_arena_top_bytes": 7
            })
        );
    }
}

#[cfg(all(feature = "listener", any(target_os = "linux", target_os = "android")))]
fn os_memory() -> serde_json::Value {
    use std::io::Read;

    fn read(path: &str) -> Option<String> {
        let mut text = String::new();
        let length = std::fs::File::open(path)
            .ok()?
            .take(16 * 1024)
            .read_to_string(&mut text)
            .ok()?;
        (length < 16 * 1024).then_some(text)
    }

    fn bytes(text: Option<&str>, name: &str) -> Option<u64> {
        let line = text?.lines().find_map(|line| line.strip_prefix(name))?;
        let mut fields = line.split_whitespace();
        let kib = fields.next()?.parse::<u64>().ok()?;
        (fields.next()? == "kB").then_some(kib)?.checked_mul(1024)
    }

    let status = read("/proc/self/status");
    let status = status.as_deref();
    let mappings = read("/proc/self/smaps_rollup");
    let mappings = mappings.as_deref();
    serde_json::json!({
        "rss_bytes": bytes(status, "VmRSS:"),
        "rss_anonymous_bytes": bytes(status, "RssAnon:"),
        "rss_file_bytes": bytes(status, "RssFile:"),
        "rss_shared_memory_bytes": bytes(status, "RssShmem:"),
        "mapping_rss_bytes": bytes(mappings, "Rss:"),
        "pss_bytes": bytes(mappings, "Pss:"),
    })
}

#[cfg(all(feature = "listener", target_os = "macos"))]
fn os_memory() -> serde_json::Value {
    let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v0>::uninit();
    // SAFETY: the selected flavor writes an rusage_info_v0 into this buffer.
    let result = unsafe {
        libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V0,
            usage.as_mut_ptr().cast(),
        )
    };
    let usage = (result == 0).then(|| {
        // SAFETY: a zero result means the OS initialized the buffer.
        unsafe { usage.assume_init() }
    });
    serde_json::json!({
        "resident_size_bytes": usage.as_ref().map(|usage| usage.ri_resident_size),
        "physical_footprint_bytes": usage.as_ref().map(|usage| usage.ri_phys_footprint),
    })
}

#[cfg(all(feature = "listener", windows))]
fn os_memory() -> serde_json::Value {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let mut usage = PROCESS_MEMORY_COUNTERS_EX {
        cb: size,
        ..Default::default()
    };
    // SAFETY: the self handle is valid and the size selects the EX layout.
    let result =
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut usage).cast(), size) };
    serde_json::json!({
        "working_set_bytes": (result != 0).then_some(usage.WorkingSetSize),
        "private_commit_bytes": (result != 0).then_some(usage.PrivateUsage),
    })
}

#[cfg(all(
    feature = "listener",
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        windows
    ))
))]
fn os_memory() -> serde_json::Value {
    serde_json::Value::Null
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_path_limit_counts_encoded_bytes_and_reports_overflow() {
        let mut path = "é".repeat(PATH_MAX_BYTES / 2);
        assert_eq!(mapping_path(&path).unwrap(), path);
        path.push('a');
        let error = mapping_path(&path).unwrap_err();
        assert!(error.get_ref().unwrap().is::<MappingLimit>());
    }
}
