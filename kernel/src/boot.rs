//! Access to the loader's [`BootInfo`].

use bootinfo::{BootInfo, MemoryDescriptor};
use spin::Once;

use crate::mem::addr::PhysAddr;

static BOOT_INFO: Once<&'static BootInfo> = Once::new();

/// Records the BootInfo after validating it. Panics if it is malformed.
pub fn init(info: &'static BootInfo) {
    if let Err(why) = info.validate() {
        panic!("invalid BootInfo: {why}");
    }
    BOOT_INFO.call_once(|| info);
}

pub fn info() -> &'static BootInfo {
    BOOT_INFO.get().expect("boot::init not called")
}

/// The kernel command line (UTF-8; invalid input yields "").
pub fn cmdline() -> &'static str {
    let bi = info();
    if bi.cmdline_len == 0 {
        return "";
    }
    // SAFETY: the loader wrote `cmdline_len` bytes into a BOOT_INFO page,
    // which the kernel never frees.
    let bytes = unsafe {
        core::slice::from_raw_parts(
            PhysAddr::new(bi.cmdline).to_virt().as_ptr::<u8>(),
            bi.cmdline_len as usize,
        )
    };
    core::str::from_utf8(bytes).unwrap_or("")
}

/// Whitespace-separated `flag` or `key=value` options.
pub fn cmdline_flag(flag: &str) -> bool {
    cmdline().split_ascii_whitespace().any(|w| w == flag)
}

pub fn cmdline_value(key: &str) -> Option<&'static str> {
    cmdline()
        .split_ascii_whitespace()
        .find_map(|w| w.strip_prefix(key).and_then(|rest| rest.strip_prefix('=')))
}

/// Iterates the UEFI memory map using the firmware's descriptor stride.
pub fn memory_map() -> impl Iterator<Item = MemoryDescriptor> {
    let bi = info();
    let base = PhysAddr::new(bi.memory_map).to_virt().as_u64();
    let stride = bi.memory_descriptor_size;
    let count = bi.memory_map_size / stride;
    (0..count).map(move |i| {
        // SAFETY: the map lives in BOOT_INFO memory; `i < count` keeps the
        // read inside it. Descriptors may be unaligned for odd strides.
        unsafe { core::ptr::read_unaligned((base + i * stride) as *const MemoryDescriptor) }
    })
}

/// Under the test harness a panic should end the VM instead of hanging it.
pub fn exit_on_panic() -> bool {
    BOOT_INFO.get().is_some() && (cmdline_flag("ktest") || cmdline_flag("test"))
}
