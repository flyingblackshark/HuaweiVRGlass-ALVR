//! Runtime guard for a buffer over-read crash in Huawei HVRSDK 3.5 (`libvrsdk.so`).
//!
//! When Huawei's 6DoF room-scale safety boundary ("electronic fence") initializes inside
//! `xrEndFrame` (`RenderModule::DrawFence -> BoundaryApp::updateTex -> BoundaryApp::Init`),
//! `libvrsdk.so` calls:
//! ```c
//! glBufferData(GL_ARRAY_BUFFER, vec_bytes + 0x7d00, vec.data(), GL_STREAM_DRAW);
//! ```
//! passing a non-null `data` pointer while adding `32,000` (`0x7d00`) bytes to the vector's byte
//! length. For large room-scale boundaries (> 128 KiB), `vec.data()` is page-aligned near an
//! unmapped VMA boundary, causing `libGLES_mali.so`'s `memcpy` inside `glBufferData` to read past
//! the mapping and crash with `SIGSEGV (SEGV_MAPERR)`.
//!
//! This module intercepts `libvrsdk.so`'s `glBufferData` GOT slot (without touching ALVR's own GL
//! calls) and, whenever `[data, data + size)` extends past the mapped readable VMA range, allocates
//! the full requested VBO size with `glBufferData(target, size, NULL, usage)` and uploads the valid
//! mapped prefix via `glBufferSubData(target, 0, readable, data)`.

use std::io::BufRead;

/// Parsed page protection bits from a `/proc/self/maps` entry.
#[cfg_attr(not(all(target_os = "android", target_arch = "arm")), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageProt {
    pub read: bool,
    pub write: bool,
    pub exec: bool,
}

#[cfg_attr(not(all(target_os = "android", target_arch = "arm")), allow(dead_code))]
fn parse_maps_line(line: &str) -> Option<(usize, usize, PageProt)> {
    let mut parts = line.split_whitespace();
    let range = parts.next()?;
    let perms = parts.next()?;
    let (start_hex, end_hex) = range.split_once('-')?;
    let start = usize::from_str_radix(start_hex, 16).ok()?;
    let end = usize::from_str_radix(end_hex, 16).ok()?;
    if end <= start {
        return None;
    }
    let bytes = perms.as_bytes();
    if bytes.len() < 3 {
        return None;
    }
    Some((
        start,
        end,
        PageProt {
            read: bytes[0] == b'r',
            write: bytes[1] == b'w',
            exec: bytes[2] == b'x',
        },
    ))
}

/// Parses `/proc/self/maps` from a buffered reader to find the protection flags of the VMA
/// covering `addr`. Stops reading as soon as `addr` is matched or passed.
#[cfg_attr(not(all(target_os = "android", target_arch = "arm")), allow(dead_code))]
pub fn page_prot_from_maps_reader<R: BufRead>(mut reader: R, addr: usize) -> Option<PageProt> {
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return None,
            Ok(_) => {}
            Err(_) => return None,
        }
        let Some((start, end, prot)) = parse_maps_line(&line) else {
            continue;
        };
        if addr >= start && addr < end {
            return Some(prot);
        }
        if start > addr {
            return None;
        }
    }
}

/// Parses `/proc/self/maps` text to find the protection flags of the VMA covering `addr`.
#[allow(dead_code)]
pub fn page_prot_from_maps(maps: &str, addr: usize) -> Option<PageProt> {
    page_prot_from_maps_reader(maps.as_bytes(), addr)
}

/// Returns `true` if `addr` falls within any of the library's `PT_LOAD` virtual address ranges.
///
/// Used to reject unresolved lazy-binding PLT stubs (which point into the library's own `.plt`
/// section) when falling back to reading a raw GOT slot value.
#[cfg_attr(not(all(target_os = "android", target_arch = "arm")), allow(dead_code))]
pub fn is_addr_in_load_segments(addr: usize, load_segments: &[(usize, usize)]) -> bool {
    load_segments
        .iter()
        .any(|&(start, end)| addr >= start && addr < end)
}

/// Resolves a real GLES function pointer, preferring `dlsym_addr` and only falling back to
/// `got_addr` when it is non-null and outside the library's own `PT_LOAD` segments (rejecting
/// unresolved lazy PLT0 stubs).
#[cfg_attr(not(all(target_os = "android", target_arch = "arm")), allow(dead_code))]
pub fn resolve_real_gles_symbol(
    dlsym_addr: usize,
    got_addr: usize,
    load_segments: &[(usize, usize)],
) -> Option<usize> {
    if dlsym_addr != 0 {
        return Some(dlsym_addr);
    }
    if got_addr != 0 && !is_addr_in_load_segments(got_addr, load_segments) {
        return Some(got_addr);
    }
    None
}

/// Streams `/proc/self/maps` to compute how many contiguous readable bytes are mapped starting at
/// `addr`, stopping early as soon as at least `min_needed` readable bytes are confirmed or a
/// non-readable/unmapped gap is encountered.
///
/// Returns `None` if `addr` is not covered by any VMA (or on I/O error), or `Some(0)` if the VMA
/// covering `addr` is not readable.
#[cfg_attr(not(all(target_os = "android", target_arch = "arm")), allow(dead_code))]
pub fn contiguous_readable_len_from_maps_reader<R: BufRead>(
    mut reader: R,
    addr: usize,
    min_needed: usize,
) -> Option<usize> {
    let mut line = String::new();
    let mut readable_end: Option<usize> = None;

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => return None,
        }
        let Some((start, end, prot)) = parse_maps_line(&line) else {
            continue;
        };

        match readable_end {
            None => {
                if addr >= start && addr < end {
                    if !prot.read {
                        return Some(0);
                    }
                    readable_end = Some(end);
                    let readable = end.saturating_sub(addr);
                    if readable >= min_needed {
                        return Some(readable);
                    }
                } else if start > addr {
                    return None;
                }
            }
            Some(cur_end) => {
                if start == cur_end && prot.read {
                    readable_end = Some(end);
                    let readable = end.saturating_sub(addr);
                    if readable >= min_needed {
                        return Some(readable);
                    }
                } else {
                    break;
                }
            }
        }
    }

    readable_end.map(|end| end.saturating_sub(addr))
}

/// Computes how many contiguous readable bytes are mapped starting at `addr`, based on the contents
/// of `/proc/self/maps`.
///
/// Returns `None` if `addr` is not covered by any VMA, or `Some(0)` if the VMA covering `addr` is
/// not readable.
#[allow(dead_code)]
pub fn contiguous_readable_len_from_maps(maps: &str, addr: usize) -> Option<usize> {
    contiguous_readable_len_from_maps_reader(maps.as_bytes(), addr, usize::MAX)
}

#[cfg(all(target_os = "android", target_arch = "arm"))]
mod android_arm {
    use super::{
        PageProt, contiguous_readable_len_from_maps_reader, page_prot_from_maps_reader,
        resolve_real_gles_symbol,
    };
    use alvr_common::{info, warn};
    use std::{
        ffi::{CStr, c_void},
        fs,
        io::BufReader,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    type GlBufferDataFn = unsafe extern "C" fn(u32, isize, *const c_void, u32);
    type GlBufferSubDataFn = unsafe extern "C" fn(u32, isize, isize, *const c_void);

    const DT_NULL: i32 = 0;
    const DT_PLTRELSZ: i32 = 2;
    const DT_STRTAB: i32 = 5;
    const DT_SYMTAB: i32 = 6;
    const DT_REL: i32 = 17;
    const DT_PLTREL: i32 = 20;
    const DT_JMPREL: i32 = 23;
    const R_ARM_JUMP_SLOT: u32 = 22;

    const GL_ARRAY_BUFFER: u32 = 0x8892;
    const MIN_GUARD_CHECK_BYTES: usize = 4096;

    static GUARD_INSTALLED: AtomicBool = AtomicBool::new(false);
    static REAL_GL_BUFFER_DATA: AtomicUsize = AtomicUsize::new(0);
    static REAL_GL_BUFFER_SUB_DATA: AtomicUsize = AtomicUsize::new(0);

    impl PageProt {
        fn to_libc_prot(self) -> libc::c_int {
            let mut prot = libc::PROT_NONE;
            if self.read {
                prot |= libc::PROT_READ;
            }
            if self.write {
                prot |= libc::PROT_WRITE;
            }
            if self.exec {
                prot |= libc::PROT_EXEC;
            }
            prot
        }
    }

    enum PatchGotError {
        MapsOpenFailed(std::io::Error),
        PageNotFound(usize),
        MprotectFailed(i32),
    }

    #[repr(C)]
    struct Elf32Dyn {
        d_tag: i32,
        d_val: u32,
    }

    #[repr(C)]
    struct Elf32Rel {
        r_offset: u32,
        r_info: u32,
    }

    #[repr(C)]
    struct Elf32Sym {
        st_name: u32,
        st_value: u32,
        st_size: u32,
        st_info: u8,
        st_other: u8,
        st_shndx: u16,
    }

    #[derive(Default)]
    struct PatchResult {
        found_vrsdk: bool,
        patched: bool,
    }

    unsafe extern "C" fn huawei_safe_gl_buffer_data(
        target: u32,
        size: isize,
        data: *const c_void,
        usage: u32,
    ) {
        let real_ptr = REAL_GL_BUFFER_DATA.load(Ordering::Acquire);
        if real_ptr == 0 {
            return;
        }
        let real_buffer_data: GlBufferDataFn = unsafe { std::mem::transmute(real_ptr) };

        if data.is_null() || size <= 0 {
            unsafe { real_buffer_data(target, size, data, usage) };
            return;
        }

        let requested = size as usize;
        let sub_ptr = REAL_GL_BUFFER_SUB_DATA.load(Ordering::Acquire);
        if target == GL_ARRAY_BUFFER
            && requested >= MIN_GUARD_CHECK_BYTES
            && sub_ptr != 0
            && let Ok(file) = fs::File::open("/proc/self/maps")
            && let Some(readable) = contiguous_readable_len_from_maps_reader(
                BufReader::new(file),
                data as usize,
                requested,
            )
            && readable < requested
        {
            let real_buffer_sub_data: GlBufferSubDataFn = unsafe { std::mem::transmute(sub_ptr) };
            crate::huawei::diag_log(&format!(
                "Guarded libvrsdk glBufferData over-read: target=0x{target:x}, requested={requested}, readable={readable}, usage=0x{usage:x}"
            ));
            unsafe {
                real_buffer_data(target, size, std::ptr::null(), usage);
                if readable > 0 {
                    real_buffer_sub_data(target, 0, readable as isize, data);
                }
            }
            return;
        }

        unsafe { real_buffer_data(target, size, data, usage) };
    }

    fn resolve_elf_ptr(base: usize, raw: u32) -> usize {
        let addr = raw as usize;
        if addr == 0 {
            0
        } else if addr < base {
            base.wrapping_add(addr)
        } else {
            addr
        }
    }

    unsafe fn patch_got_slot(slot: *mut usize, replacement: usize) -> Result<usize, PatchGotError> {
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as usize;
        let slot_addr = slot as usize;
        let page_start = slot_addr & !(page_size - 1);

        let file = fs::File::open("/proc/self/maps").map_err(PatchGotError::MapsOpenFailed)?;
        let orig_prot = page_prot_from_maps_reader(BufReader::new(file), page_start)
            .ok_or(PatchGotError::PageNotFound(page_start))?;

        if orig_prot.read && orig_prot.write {
            let old = unsafe { std::ptr::read_volatile(slot) };
            unsafe { std::ptr::write_volatile(slot, replacement) };
            return Ok(old);
        }

        let orig_libc_prot = orig_prot.to_libc_prot();
        let rc = unsafe {
            libc::mprotect(
                page_start as *mut c_void,
                page_size,
                orig_libc_prot | libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        if rc != 0 {
            return Err(PatchGotError::MprotectFailed(rc));
        }

        let old = unsafe { std::ptr::read_volatile(slot) };
        unsafe { std::ptr::write_volatile(slot, replacement) };

        let restore_rc =
            unsafe { libc::mprotect(page_start as *mut c_void, page_size, orig_libc_prot) };
        if restore_rc != 0 {
            warn!(
                "[HVR-DIAG] Failed to restore libvrsdk GOT page 0x{page_start:x} protections (prot=0x{orig_libc_prot:x}): rc={restore_rc}"
            );
        }

        Ok(old)
    }

    unsafe extern "C" fn phdr_callback(
        info: *mut libc::dl_phdr_info,
        _size: libc::size_t,
        data: *mut c_void,
    ) -> libc::c_int {
        let result = unsafe { &mut *(data.cast::<PatchResult>()) };
        let info = unsafe { &*info };
        if info.dlpi_name.is_null() {
            return 0;
        }
        let name = unsafe { CStr::from_ptr(info.dlpi_name) }.to_string_lossy();
        if !name.ends_with("libvrsdk.so") {
            return 0;
        }

        result.found_vrsdk = true;
        let base = info.dlpi_addr as usize;
        let phdrs = unsafe { std::slice::from_raw_parts(info.dlpi_phdr, info.dlpi_phnum as usize) };

        let Some(dyn_phdr) = phdrs.iter().find(|p| p.p_type == libc::PT_DYNAMIC) else {
            return 1;
        };

        let load_segments: Vec<(usize, usize)> = phdrs
            .iter()
            .filter(|p| p.p_type == libc::PT_LOAD && p.p_memsz > 0)
            .map(|p| {
                let start = base.wrapping_add(p.p_vaddr as usize);
                let end = start.saturating_add(p.p_memsz as usize);
                (start, end)
            })
            .collect();

        let mut symtab_raw = 0u32;
        let mut strtab_raw = 0u32;
        let mut jmprel_raw = 0u32;
        let mut pltrelsz = 0usize;
        let mut pltrel_type = 0i32;

        let mut dyn_ptr = base.wrapping_add(dyn_phdr.p_vaddr as usize) as *const Elf32Dyn;
        loop {
            let entry = unsafe { &*dyn_ptr };
            match entry.d_tag {
                DT_NULL => break,
                DT_SYMTAB => symtab_raw = entry.d_val,
                DT_STRTAB => strtab_raw = entry.d_val,
                DT_JMPREL => jmprel_raw = entry.d_val,
                DT_PLTRELSZ => pltrelsz = entry.d_val as usize,
                DT_PLTREL => pltrel_type = entry.d_val as i32,
                _ => {}
            }
            dyn_ptr = unsafe { dyn_ptr.add(1) };
        }

        if pltrel_type != DT_REL
            || symtab_raw == 0
            || strtab_raw == 0
            || jmprel_raw == 0
            || pltrelsz == 0
        {
            return 1;
        }

        let symtab = resolve_elf_ptr(base, symtab_raw) as *const Elf32Sym;
        let strtab = resolve_elf_ptr(base, strtab_raw) as *const libc::c_char;
        let jmprel = resolve_elf_ptr(base, jmprel_raw) as *const Elf32Rel;
        let rel_count = pltrelsz / std::mem::size_of::<Elf32Rel>();

        // Resolve real GLES function pointers via dlsym first so unresolved lazy PLT0 stubs in
        // libvrsdk.so's GOT are never captured as real targets.
        let dlsym_buffer_data =
            unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"glBufferData".as_ptr()) } as usize;
        let dlsym_buffer_sub_data =
            unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"glBufferSubData".as_ptr()) } as usize;

        let mut buffer_data_slot: Option<*mut usize> = None;
        let mut buffer_sub_data_slot: Option<*mut usize> = None;

        for idx in 0..rel_count {
            let rel = unsafe { &*jmprel.add(idx) };
            let r_type = rel.r_info & 0xff;
            if r_type != R_ARM_JUMP_SLOT {
                continue;
            }
            let sym_idx = (rel.r_info >> 8) as usize;
            let sym = unsafe { &*symtab.add(sym_idx) };
            let sym_name = unsafe { CStr::from_ptr(strtab.add(sym.st_name as usize)) }.to_bytes();

            let slot = base.wrapping_add(rel.r_offset as usize) as *mut usize;
            if sym_name == b"glBufferData" {
                buffer_data_slot = Some(slot);
            } else if sym_name == b"glBufferSubData" {
                buffer_sub_data_slot = Some(slot);
            }
        }

        let Some(slot) = buffer_data_slot else {
            return 1;
        };

        let existing = unsafe { std::ptr::read_volatile(slot) };
        let wrapper_addr = huawei_safe_gl_buffer_data as *const () as usize;
        if existing == wrapper_addr {
            result.patched = true;
            return 1;
        }

        let Some(real_buffer_data_fn) =
            resolve_real_gles_symbol(dlsym_buffer_data, existing, &load_segments)
        else {
            warn!(
                "[HVR-DIAG] Could not safely resolve glBufferData (dlsym=0x{dlsym_buffer_data:x}, got=0x{existing:x}); skipping guard"
            );
            return 1;
        };

        let got_sub_data = buffer_sub_data_slot
            .map(|sub_slot| unsafe { std::ptr::read_volatile(sub_slot) })
            .unwrap_or(0);
        let Some(real_buffer_sub_data_fn) =
            resolve_real_gles_symbol(dlsym_buffer_sub_data, got_sub_data, &load_segments)
        else {
            warn!(
                "[HVR-DIAG] Could not safely resolve glBufferSubData (dlsym=0x{dlsym_buffer_sub_data:x}, got=0x{got_sub_data:x}); skipping guard"
            );
            return 1;
        };

        REAL_GL_BUFFER_DATA.store(real_buffer_data_fn, Ordering::Release);
        REAL_GL_BUFFER_SUB_DATA.store(real_buffer_sub_data_fn, Ordering::Release);

        match unsafe { patch_got_slot(slot, wrapper_addr) } {
            Ok(_) => {
                result.patched = true;
            }
            Err(PatchGotError::MapsOpenFailed(err)) => {
                warn!(
                    "[HVR-DIAG] Failed to read /proc/self/maps before patching libvrsdk GOT: {err}"
                );
            }
            Err(PatchGotError::PageNotFound(page_start)) => {
                warn!(
                    "[HVR-DIAG] Could not find libvrsdk GOT page 0x{page_start:x} in /proc/self/maps; aborting patch"
                );
            }
            Err(PatchGotError::MprotectFailed(err)) => {
                warn!("[HVR-DIAG] Failed to mprotect libvrsdk GOT for glBufferData: rc={err}");
            }
        }

        1
    }

    pub fn install_vrsdk_gl_buffer_data_guard() {
        if GUARD_INSTALLED.load(Ordering::Acquire) {
            return;
        }

        let mut result = PatchResult::default();
        unsafe {
            libc::dl_iterate_phdr(
                Some(phdr_callback),
                (&mut result as *mut PatchResult).cast::<c_void>(),
            );
        }

        if result.patched {
            GUARD_INSTALLED.store(true, Ordering::Release);
            info!("[HVR-DIAG] Installed libvrsdk glBufferData over-read guard");
            crate::huawei::diag_log("Installed libvrsdk glBufferData over-read guard");
        } else if result.found_vrsdk {
            warn!("[HVR-DIAG] Found libvrsdk.so but could not install glBufferData guard");
        }
    }
}

#[cfg(all(target_os = "android", target_arch = "arm"))]
pub use android_arm::install_vrsdk_gl_buffer_data_guard;

#[cfg(not(all(target_os = "android", target_arch = "arm")))]
#[allow(dead_code)]
pub fn install_vrsdk_gl_buffer_data_guard() {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, BufRead, Read};

    const SAMPLE_MAPS: &str = "\
b1a00000-b1a80000 rw-p 00000000 00:00 0          [anon:libc_malloc]
b1a80000-b1b00000 rw-p 00000000 00:00 0          [anon:libc_malloc]
b1b00000-b1b04000 ---p 00000000 00:00 0          [anon:guard]
b1b04000-b1b80000 rw-p 00000000 00:00 0          [anon:libc_malloc]
c0000000-c0010000 r--p 00000000 00:00 0
c0020000-c0030000 rw-p 00000000 00:00 0
c0040000-c0050000 r-xp 00000000 00:00 0          /system/lib/libvrsdk.so
";

    struct CountingLinesReader<'a> {
        lines: std::str::Lines<'a>,
        lines_read: usize,
    }

    impl<'a> CountingLinesReader<'a> {
        fn new(input: &'a str) -> Self {
            Self {
                lines: input.lines(),
                lines_read: 0,
            }
        }
    }

    impl Read for CountingLinesReader<'_> {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            unreachable!("read_line is used directly")
        }
    }

    impl BufRead for CountingLinesReader<'_> {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            unreachable!("read_line is used directly")
        }

        fn consume(&mut self, _amt: usize) {
            unreachable!("read_line is used directly")
        }

        fn read_line(&mut self, buf: &mut String) -> io::Result<usize> {
            match self.lines.next() {
                Some(line) => {
                    self.lines_read += 1;
                    buf.push_str(line);
                    buf.push('\n');
                    Ok(line.len() + 1)
                }
                None => Ok(0),
            }
        }
    }

    #[test]
    fn stops_at_guard_page_like_boundary_app_crash() {
        // Exact crash geometry: vector starts inside b1a00000..b1b00000, ends near 0xb1b00000,
        // and libvrsdk requests +0x7d00 bytes past the end into the guard page at 0xb1b00000.
        let vec_addr = 0xb1a80000 - 0x0000_0040;
        let readable = contiguous_readable_len_from_maps(SAMPLE_MAPS, vec_addr).unwrap();
        assert_eq!(readable, 0x80040);
        assert!(readable < 0x868b8);
    }

    #[test]
    fn spans_contiguous_readable_vmas_and_stops_at_unmapped_gap() {
        assert_eq!(
            contiguous_readable_len_from_maps(SAMPLE_MAPS, 0xb1a00000),
            Some(0x100000)
        );
        assert_eq!(
            contiguous_readable_len_from_maps(SAMPLE_MAPS, 0xc000_1000),
            Some(0xf000)
        );
    }

    #[test]
    fn returns_zero_for_guard_page_and_none_for_unmapped() {
        assert_eq!(
            contiguous_readable_len_from_maps(SAMPLE_MAPS, 0xb1b0_0000),
            Some(0)
        );
        assert_eq!(
            contiguous_readable_len_from_maps(SAMPLE_MAPS, 0xc001_5000),
            None
        );
    }

    #[test]
    fn page_prot_from_maps_parses_ro_rw_exec_guard_and_unmapped() {
        assert_eq!(
            page_prot_from_maps(SAMPLE_MAPS, 0xc000_0000),
            Some(PageProt {
                read: true,
                write: false,
                exec: false,
            })
        );
        assert_eq!(
            page_prot_from_maps(SAMPLE_MAPS, 0xc002_1000),
            Some(PageProt {
                read: true,
                write: true,
                exec: false,
            })
        );
        assert_eq!(
            page_prot_from_maps(SAMPLE_MAPS, 0xc004_0000),
            Some(PageProt {
                read: true,
                write: false,
                exec: true,
            })
        );
        assert_eq!(
            page_prot_from_maps(SAMPLE_MAPS, 0xb1b0_0000),
            Some(PageProt {
                read: false,
                write: false,
                exec: false,
            })
        );
        assert_eq!(page_prot_from_maps(SAMPLE_MAPS, 0xc001_5000), None);
        assert_eq!(page_prot_from_maps(SAMPLE_MAPS, 0x1000_0000), None);
    }

    #[test]
    fn pt_load_check_rejects_lazy_plt_stubs_and_prefers_dlsym() {
        let load_segments = [(0xa000_0000, 0xa012_0000), (0xa012_1000, 0xa013_0000)];
        let plt_stub = 0xa000_4320;
        let gles_fn = 0xd400_1234;
        let dlsym_fn = 0xd400_5678;

        assert!(is_addr_in_load_segments(0xa000_0000, &load_segments));
        assert!(is_addr_in_load_segments(plt_stub, &load_segments));
        assert!(!is_addr_in_load_segments(0xa012_0000, &load_segments));
        assert!(!is_addr_in_load_segments(gles_fn, &load_segments));

        // dlsym result wins even when GOT still holds a lazy PLT0 stub or 0.
        assert_eq!(
            resolve_real_gles_symbol(dlsym_fn, plt_stub, &load_segments),
            Some(dlsym_fn)
        );
        assert_eq!(
            resolve_real_gles_symbol(dlsym_fn, 0, &load_segments),
            Some(dlsym_fn)
        );

        // When dlsym returns null, a GOT slot pointing into libvrsdk.so PT_LOAD is rejected.
        assert_eq!(resolve_real_gles_symbol(0, plt_stub, &load_segments), None);
        assert_eq!(resolve_real_gles_symbol(0, 0, &load_segments), None);

        // When dlsym returns null, an already-resolved external GLES pointer is accepted.
        assert_eq!(
            resolve_real_gles_symbol(0, gles_fn, &load_segments),
            Some(gles_fn)
        );
    }

    #[test]
    fn streaming_vma_check_stops_early_once_requested_or_guard_page_is_reached() {
        // First VMA alone satisfies requested=0x10000: should stop after line 1.
        let mut reader = CountingLinesReader::new(SAMPLE_MAPS);
        let readable = contiguous_readable_len_from_maps_reader(&mut reader, 0xb1a0_0000, 0x10000);
        assert_eq!(readable, Some(0x80000));
        assert_eq!(reader.lines_read, 1);

        // Spanning two readable VMAs satisfies requested=0x90000: should stop after line 2.
        let mut reader = CountingLinesReader::new(SAMPLE_MAPS);
        let readable = contiguous_readable_len_from_maps_reader(&mut reader, 0xb1a0_0000, 0x90000);
        assert_eq!(readable, Some(0x100000));
        assert_eq!(reader.lines_read, 2);

        // Hitting the ---p guard page on line 3 stops immediately without reading lines 4..7.
        let mut reader = CountingLinesReader::new(SAMPLE_MAPS);
        let readable =
            contiguous_readable_len_from_maps_reader(&mut reader, 0xb1a8_0000 - 0x40, 0x868b8);
        assert_eq!(readable, Some(0x80040));
        assert_eq!(reader.lines_read, 3);

        // Starting directly inside the ---p guard page returns Some(0) on line 3.
        let mut reader = CountingLinesReader::new(SAMPLE_MAPS);
        let readable = contiguous_readable_len_from_maps_reader(&mut reader, 0xb1b0_0000, 0x1000);
        assert_eq!(readable, Some(0));
        assert_eq!(reader.lines_read, 3);
    }
}
