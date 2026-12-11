//! Safe access to user memory.
//!
//! Every user pointer the kernel touches goes through here. Ranges are
//! checked against the user half; the copy itself is one `rep movsb` inside
//! a STAC/CLAC window whose address is listed in the `.extable` section. If
//! it faults (unmapped or non-canonical user address), the exception handler
//! resumes at the fixup label with RCX = bytes left, and the caller gets
//! [`Fault`] (`-EFAULT`) instead of a kernel crash.

use alloc::string::String;
use alloc::vec::Vec;
use core::arch::asm;
use core::sync::atomic::{AtomicBool, Ordering};

/// First address above user space.
pub const USER_LIMIT: u64 = 0x0000_8000_0000_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fault;

/// Whether SMAP is on (then user accesses need STAC/CLAC).
pub static SMAP: AtomicBool = AtomicBool::new(false);

#[repr(C)]
struct ExtableEntry {
    fault: u64,
    fixup: u64,
}

/// Fixup address for a faulting kernel RIP inside a user-copy routine.
pub fn extable_lookup(rip: u64) -> Option<u64> {
    unsafe extern "C" {
        static __extable_start: u8;
        static __extable_end: u8;
    }
    let start = (&raw const __extable_start).cast::<ExtableEntry>();
    let end = (&raw const __extable_end).cast::<ExtableEntry>();
    // SAFETY: the linker script brackets `.extable`, which holds only the
    // 16-byte entries emitted below.
    let table = unsafe { core::slice::from_raw_parts(start, end.offset_from(start) as usize) };
    table.iter().find(|e| e.fault == rip).map(|e| e.fixup)
}

/// Checks that `[addr, addr + len)` lies in user space.
pub fn range_ok(addr: u64, len: usize) -> bool {
    addr.checked_add(len as u64).is_some_and(|end| end <= USER_LIMIT)
}

/// Copies `len` bytes with fault recovery. Returns the bytes not copied.
///
/// # Safety
/// The kernel side of the copy must be valid for `len` bytes; the user side
/// must have passed [`range_ok`].
unsafe fn raw_copy(dst: *mut u8, src: *const u8, len: usize) -> usize {
    let smap = SMAP.load(Ordering::Relaxed);
    let mut left = len;
    // SAFETY: per the caller; faults on the user side are fixed up.
    unsafe {
        if smap {
            asm!("stac", options(nomem, nostack));
        }
        asm!(
            "2: rep movsb",
            "3:",
            ".pushsection .extable, \"a\"",
            ".balign 8",
            ".quad 2b, 3b",
            ".popsection",
            inout("rcx") left,
            inout("rsi") src => _,
            inout("rdi") dst => _,
            options(nostack, preserves_flags),
        );
        if smap {
            asm!("clac", options(nomem, nostack));
        }
    }
    left
}

pub fn copy_from_user(dst: &mut [u8], src: u64) -> Result<(), Fault> {
    if !range_ok(src, dst.len()) {
        return Err(Fault);
    }
    // SAFETY: `dst` is a valid kernel buffer; `src` is range-checked.
    match unsafe { raw_copy(dst.as_mut_ptr(), src as *const u8, dst.len()) } {
        0 => Ok(()),
        _ => Err(Fault),
    }
}

pub fn copy_to_user(dst: u64, src: &[u8]) -> Result<(), Fault> {
    if !range_ok(dst, src.len()) {
        return Err(Fault);
    }
    // SAFETY: `src` is a valid kernel buffer; `dst` is range-checked.
    match unsafe { raw_copy(dst as *mut u8, src.as_ptr(), src.len()) } {
        0 => Ok(()),
        _ => Err(Fault),
    }
}

/// Reads a plain-old-data value from user memory.
pub fn read_user<T: Copy + Default>(src: u64) -> Result<T, Fault> {
    let mut v = T::default();
    // SAFETY: `T: Copy` POD; we overwrite all of its bytes.
    let bytes =
        unsafe { core::slice::from_raw_parts_mut((&mut v as *mut T).cast::<u8>(), size_of::<T>()) };
    copy_from_user(bytes, src)?;
    Ok(v)
}

/// Writes a plain-old-data value to user memory.
pub fn write_user<T: Copy>(dst: u64, value: &T) -> Result<(), Fault> {
    // SAFETY: viewing a `Copy` value's bytes.
    let bytes =
        unsafe { core::slice::from_raw_parts((value as *const T).cast::<u8>(), size_of::<T>()) };
    copy_to_user(dst, bytes)
}

/// Copies a NUL-terminated string of at most `max` bytes (excluding the
/// NUL). Too long, faulting, or not UTF-8-clean (lossily decoded) inputs:
/// too long and faulting are errors.
pub fn read_cstr(src: u64, max: usize) -> Result<String, Fault> {
    let mut out = Vec::new();
    let mut addr = src;
    loop {
        // Copy up to the end of the page so we never fault past the NUL.
        let chunk = (4096 - (addr % 4096) as usize).min(max + 1 - out.len());
        let mut buf = alloc::vec![0u8; chunk];
        copy_from_user(&mut buf, addr)?;
        if let Some(nul) = buf.iter().position(|&b| b == 0) {
            out.extend_from_slice(&buf[..nul]);
            return Ok(String::from_utf8_lossy(&out).into_owned());
        }
        out.extend_from_slice(&buf);
        if out.len() > max {
            return Err(Fault);
        }
        addr += chunk as u64;
    }
}

fn rejects_kernel_and_wrapping_ranges() {
    let mut buf = [0u8; 8];
    crate::check_eq!(copy_from_user(&mut buf, 0xffff_8000_0000_0000), Err(Fault));
    crate::check_eq!(copy_from_user(&mut buf, USER_LIMIT - 4), Err(Fault));
    crate::check_eq!(copy_to_user(u64::MAX - 2, &buf), Err(Fault));
    crate::check!(range_ok(USER_LIMIT - 8, 8));
    crate::check!(!range_ok(USER_LIMIT - 8, 9));
}
crate::ktest!("uaccess", rejects_kernel_and_wrapping_ranges);

fn unmapped_user_address_faults_cleanly() {
    // Nothing is mapped in the lower half of the kernel address space, so
    // this exercises the #PF -> extable fixup path.
    let mut buf = [0u8; 16];
    crate::check_eq!(copy_from_user(&mut buf, 0x1000), Err(Fault));
    crate::check_eq!(copy_to_user(0x7fff_0000_0000, &buf), Err(Fault));
    crate::check_eq!(read_cstr(0x2000, 64), Err(Fault));
    crate::check!(extable_lookup(0).is_none());
}
crate::ktest!("uaccess", unmapped_user_address_faults_cleanly);
