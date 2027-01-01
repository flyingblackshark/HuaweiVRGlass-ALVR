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

/// Computes how many contiguous readable bytes are mapped starting at `addr`, based on the contents
/// of `/proc/self/maps`.
///
/// Returns `None` if `addr` is not covered by any VMA, or `Some(0)` if the VMA covering `addr` is
/// not readable.
pub fn contiguous_readable_len_from_maps(maps: &str, addr: usize) -> Option<usize> {
    let mut readable_end: Option<usize> = None;

    for line in maps.lines() {
        let mut parts = line.split_whitespace();
        let Some(range) = parts.next() else {
            continue;
        };
        let Some(perms) = parts.next() else {
            continue;
        };
        let Some((start_hex, end_hex)) = range.split_once('-') else {
            continue;
        };
        let (Ok(start), Ok(end)) = (
            usize::from_str_radix(start_hex, 16),
            usize::from_str_radix(end_hex, 16),
        ) else {
            continue;
        };
        if end <= start {
            continue;
        }
        let is_readable = perms.as_bytes().first() == Some(&b'r');

        match readable_end {
            None => {
                if addr >= start && addr < end {
                    if !is_readable {
                        return Some(0);
                    }
                    readable_end = Some(end);
                } else if start > addr {
                    return None;
                }
            }
            Some(cur_end) => {
                if start == cur_end && is_readable {
                    readable_end = Some(end);
                } else {
                    break;
                }
            }
        }
    }

    readable_end.map(|end| end.saturating_sub(addr))
}

#[cfg(all(target_os = "android", target_arch = "arm"))]
mod android_arm {
    use super::contiguous_readable_len_from_maps;
    use alvr_common::{info, warn};
    use std::{
        ffi::{CStr, c_void},
        fs,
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

    const MIN_GUARD_CHECK_BYTES: usize = 4096;

    static GUARD_INSTALLED: AtomicBool = AtomicBool::new(false);
    static REAL_GL_BUFFER_DATA: AtomicUsize = AtomicUsize::new(0);
    static REAL_GL_BUFFER_SUB_DATA: AtomicUsize = AtomicUsize::new(0);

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
        if requested >= MIN_GUARD_CHECK_BYTES
            && sub_ptr != 0
            && let Ok(maps) = fs::read_to_string("/proc/self/maps")
            && let Some(readable) = contiguous_readable_len_from_maps(&maps, data as usize)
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

    unsafe fn patch_got_slot(slot: *mut usize, replacement: usize) -> Result<usize, i32> {
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as usize;
        let slot_addr = slot as usize;
        let page_start = slot_addr & !(page_size - 1);

        let rc = unsafe {
            libc::mprotect(
                page_start as *mut c_void,
                page_size,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        if rc != 0 {
            return Err(rc);
        }

        let old = unsafe { std::ptr::read_volatile(slot) };
        unsafe { std::ptr::write_volatile(slot, replacement) };

        let _ = unsafe { libc::mprotect(page_start as *mut c_void, page_size, libc::PROT_READ) };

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

        let mut buffer_data_slot: Option<*mut usize> = None;
        let mut buffer_sub_data_fn: usize = 0;

        for idx in 0..rel_count {
            let rel = unsafe { &*jmprel.add(idx) };
            let r_type = rel.r_info & 0xff;
            if r_type != R_ARM_JUMP_SLOT {
                continue;
            }
            let sym_idx = (rel.r_info >> 8) as usize;
            let sym = unsafe { &*symtab.add(sym_idx) };
            let sym_name =
                unsafe { CStr::from_ptr(strtab.add(sym.st_name as usize)) }.to_bytes();

            let slot = base.wrapping_add(rel.r_offset as usize) as *mut usize;
            if sym_name == b"glBufferData" {
                buffer_data_slot = Some(slot);
            } else if sym_name == b"glBufferSubData" {
                buffer_sub_data_fn = unsafe { std::ptr::read_volatile(slot) };
            }
        }

        if buffer_sub_data_fn == 0 {
            let sym = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"glBufferSubData".as_ptr()) };
            buffer_sub_data_fn = sym as usize;
        }

        let Some(slot) = buffer_data_slot else {
            return 1;
        };

        let existing = unsafe { std::ptr::read_volatile(slot) };
        let wrapper_addr = huawei_safe_gl_buffer_data as *const () as usize;
        if existing == 0 || existing == wrapper_addr {
            result.patched = existing == wrapper_addr;
            return 1;
        }

        REAL_GL_BUFFER_DATA.store(existing, Ordering::Release);
        REAL_GL_BUFFER_SUB_DATA.store(buffer_sub_data_fn, Ordering::Release);

        match unsafe { patch_got_slot(slot, wrapper_addr) } {
            Ok(_) => {
                result.patched = true;
            }
            Err(err) => {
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

    const SAMPLE_MAPS: &str = "\
b1a00000-b1a80000 rw-p 00000000 00:00 0          [anon:libc_malloc]
b1a80000-b1b00000 rw-p 00000000 00:00 0          [anon:libc_malloc]
b1b00000-b1b04000 ---p 00000000 00:00 0          [anon:guard]
b1b04000-b1b80000 rw-p 00000000 00:00 0          [anon:libc_malloc]
c0000000-c0010000 r--p 00000000 00:00 0
c0020000-c0030000 rw-p 00000000 00:00 0
";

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
}
