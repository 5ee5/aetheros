//! Boot handoff contract shared by the UEFI loader and the kernel.
//!
//! The layout follows the reference `include/os/bootinfo.h` field for field.
//! Version 2 appends the command line. All addresses in [`BootInfo`] are
//! **physical** unless the field name says otherwise. The kernel reaches them
//! through the direct map.
#![no_std]

/// Kernel image virtual base (top 2 GiB, `-mcmodel=kernel` / `code-model=kernel`).
pub const KERNEL_VMA_BASE: u64 = 0xffff_ffff_8000_0000;
/// All physical memory below [`DIRECT_MAP_SIZE`] is mapped here.
pub const DIRECT_MAP_BASE: u64 = 0xffff_8000_0000_0000;
/// Size of the loader-built direct map (2 MiB pages).
pub const DIRECT_MAP_SIZE: u64 = 64 << 30;
/// Kernel heap virtual base.
pub const HEAP_BASE: u64 = 0xffff_9000_0000_0000;
/// MMIO window (LAPIC at +0, IOAPIC at +0x1000, ...).
pub const MMIO_BASE: u64 = 0xffff_a000_0000_0000;
pub const PAGE_SIZE: u64 = 4096;

pub const BOOTINFO_MAGIC: u64 = 0x4f53_424f_4f54_494e; // "OSBOOTIN"
pub const BOOTINFO_VERSION: u32 = 2;

/// OS-defined UEFI memory types (the spec reserves 0x8000_0000.. for loaders).
/// The kernel must never reclaim these.
pub mod memtype {
    /// Kernel ELF segments.
    pub const KERNEL: u32 = 0x8000_0001;
    /// Page tables built by the loader.
    pub const PAGE_TABLES: u32 = 0x8000_0002;
    /// BootInfo page, command line, and the final memory map.
    pub const BOOT_INFO: u32 = 0x8000_0003;

    // Standard UEFI types the kernel cares about.
    pub const LOADER_CODE: u32 = 1;
    pub const LOADER_DATA: u32 = 2;
    pub const BOOT_SERVICES_CODE: u32 = 3;
    pub const BOOT_SERVICES_DATA: u32 = 4;
    pub const CONVENTIONAL: u32 = 7;
    pub const ACPI_RECLAIM: u32 = 9;
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FramebufferFormat {
    Rgb = 0,
    Bgr = 1,
    Bitmask = 2,
    Unknown = 0xffff_ffff,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FramebufferInfo {
    /// Physical base; 0 if no GOP was found.
    pub base: u64,
    pub width: u32,
    pub height: u32,
    pub pixels_per_scanline: u32,
    pub format: FramebufferFormat,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
    pub reserved_mask: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BootInfo {
    pub magic: u64,
    pub version: u32,
    pub size: u32,
    pub flags: u64,

    pub rsdp: u64,

    pub memory_map: u64,
    pub memory_map_size: u64,
    pub memory_descriptor_size: u64,
    pub memory_descriptor_version: u32,
    pub reserved0: u32,

    pub framebuffer: FramebufferInfo,

    pub kernel_phys_start: u64,
    pub kernel_phys_end: u64,
    pub kernel_virt_start: u64,
    pub kernel_virt_end: u64,

    pub direct_map_base: u64,
    pub direct_map_size: u64,
    pub page_table_root: u64,

    // --- version 2 ---
    /// Physical address of the UTF-8 command line (not NUL-terminated).
    pub cmdline: u64,
    pub cmdline_len: u64,
}

/// UEFI memory descriptor as laid out by firmware. Iterate with
/// `memory_descriptor_size` as the stride, never `size_of::<Self>()`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct MemoryDescriptor {
    pub ty: u32,
    pub pad: u32,
    pub physical_start: u64,
    pub virtual_start: u64,
    pub number_of_pages: u64,
    pub attribute: u64,
}

impl BootInfo {
    /// Checks the fields the kernel relies on before touching anything else.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.magic != BOOTINFO_MAGIC {
            return Err("bad magic");
        }
        if self.version != BOOTINFO_VERSION || self.size as usize != core::mem::size_of::<Self>() {
            return Err("version/size mismatch");
        }
        if self.memory_map == 0
            || self.memory_descriptor_size < core::mem::size_of::<MemoryDescriptor>() as u64
        {
            return Err("missing memory map");
        }
        if self.direct_map_base != DIRECT_MAP_BASE || self.direct_map_size < DIRECT_MAP_SIZE {
            return Err("unexpected direct map");
        }
        Ok(())
    }
}
