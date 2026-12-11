//! AetherOS UEFI loader.
//!
//! Loads `\EFI\OS\KERNEL.ELF` from the ESP it was started from, builds the
//! initial page tables (identity + direct map of the low 64 GiB with 2 MiB
//! pages, kernel segments with 4 KiB pages and W/NX from the ELF flags),
//! gathers GOP / ACPI / memory map into a [`BootInfo`], exits boot services
//! and jumps to the higher-half kernel entry with RDI = direct-map address of
//! the BootInfo.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use bootinfo::{
    BOOTINFO_MAGIC, BOOTINFO_VERSION, BootInfo, DIRECT_MAP_BASE, DIRECT_MAP_SIZE,
    FramebufferFormat, FramebufferInfo, KERNEL_VMA_BASE, PAGE_SIZE, memtype,
};
use core::ptr;
use log::info;
use uefi::boot::{self, AllocateType, MemoryType};
use uefi::mem::memory_map::MemoryMap;
use uefi::prelude::*;
use uefi::proto::console::gop::{GraphicsOutput, PixelFormat};
use uefi::table::cfg::ConfigTableEntry;
use xmas_elf::ElfFile;
use xmas_elf::program::{ProgramHeader, Type as PhType};

const KERNEL_PATH: &uefi::CStr16 = cstr16!("\\EFI\\OS\\KERNEL.ELF");
const CMDLINE_PATH: &uefi::CStr16 = cstr16!("\\EFI\\OS\\CMDLINE");
const MAX_CMDLINE: usize = 2048;

const PTE_PRESENT: u64 = 1 << 0;
const PTE_WRITABLE: u64 = 1 << 1;
const PTE_HUGE: u64 = 1 << 7;
const PTE_NX: u64 = 1 << 63;
const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

/// Allocates `count` zeroed pages of OS memory type `ty` below the direct-map
/// limit so the kernel can always reach them. UEFI runs identity mapped, so
/// the returned pointer is also the physical address.
fn alloc_pages(ty: u32, count: usize) -> u64 {
    let ptr =
        boot::allocate_pages(AllocateType::MaxAddress(DIRECT_MAP_SIZE - 1), MemoryType(ty), count)
            .expect("allocate_pages failed");
    // SAFETY: freshly allocated, `count` pages long, identity mapped.
    unsafe { ptr::write_bytes(ptr.as_ptr(), 0, count * PAGE_SIZE as usize) };
    ptr.as_ptr() as u64
}

/// Minimal 4-level page-table builder over identity-mapped UEFI memory.
struct PageTables {
    pml4: u64,
}

impl PageTables {
    fn new() -> Self {
        Self { pml4: alloc_pages(memtype::PAGE_TABLES, 1) }
    }

    fn table(phys: u64) -> &'static mut [u64; 512] {
        // SAFETY: every table is a page we allocated; identity mapped.
        unsafe { &mut *(phys as *mut [u64; 512]) }
    }

    /// Returns the next-level table behind `table[index]`, allocating it.
    fn next(table: u64, index: usize) -> u64 {
        let entries = Self::table(table);
        if entries[index] & PTE_PRESENT == 0 {
            let new = alloc_pages(memtype::PAGE_TABLES, 1);
            // Intermediate levels are permissive; leaves decide W/NX.
            entries[index] = new | PTE_PRESENT | PTE_WRITABLE;
        }
        entries[index] & ADDR_MASK
    }

    fn map_4k(&mut self, virt: u64, phys: u64, flags: u64) {
        let idx = |shift: u32| ((virt >> shift) & 0x1ff) as usize;
        let pdpt = Self::next(self.pml4, idx(39));
        let pd = Self::next(pdpt, idx(30));
        let pt = Self::next(pd, idx(21));
        let entries = Self::table(pt);
        assert!(entries[idx(12)] & PTE_PRESENT == 0, "kernel segments overlap");
        entries[idx(12)] = phys | flags | PTE_PRESENT;
    }

    /// Maps physical [0, DIRECT_MAP_SIZE) twice through one shared PDPT:
    /// at 0 (identity, needed only until the kernel is running on its own
    /// stack and drops PML4[0]) and at DIRECT_MAP_BASE.
    fn map_low_memory(&mut self) {
        let pdpt = alloc_pages(memtype::PAGE_TABLES, 1);
        let gib = (DIRECT_MAP_SIZE >> 30) as usize;
        for g in 0..gib {
            let pd = alloc_pages(memtype::PAGE_TABLES, 1);
            for (i, e) in Self::table(pd).iter_mut().enumerate() {
                *e = ((g as u64) << 30 | (i as u64) << 21) | PTE_PRESENT | PTE_WRITABLE | PTE_HUGE;
            }
            Self::table(pdpt)[g] = pd | PTE_PRESENT | PTE_WRITABLE;
        }
        let pml4 = Self::table(self.pml4);
        pml4[0] = pdpt | PTE_PRESENT | PTE_WRITABLE;
        pml4[((DIRECT_MAP_BASE >> 39) & 0x1ff) as usize] = pdpt | PTE_PRESENT | PTE_WRITABLE;
    }
}

struct LoadedKernel {
    entry: u64,
    phys_start: u64,
    phys_end: u64,
    virt_start: u64,
    virt_end: u64,
}

/// Copies every PT_LOAD segment into one contiguous physical allocation and
/// maps it at its link address.
fn load_kernel(image: &[u8], pt: &mut PageTables) -> LoadedKernel {
    let elf = ElfFile::new(image).expect("KERNEL.ELF: not an ELF file");
    let hdr = &elf.header;
    assert_eq!(hdr.pt1.class(), xmas_elf::header::Class::SixtyFour, "not ELF64");
    assert_eq!(hdr.pt2.machine().as_machine(), xmas_elf::header::Machine::X86_64, "not x86_64");
    assert_eq!(hdr.pt2.type_().as_type(), xmas_elf::header::Type::Executable, "not ET_EXEC");
    let entry = hdr.pt2.entry_point();
    assert!(entry >= KERNEL_VMA_BASE, "entry point not in the higher half");

    let loads: Vec<_> = elf
        .program_iter()
        .filter(|ph| ph.get_type() == Ok(PhType::Load) && ph.mem_size() > 0)
        .collect();
    let virt_start = loads.iter().map(|p| p.virtual_addr()).min().expect("no PT_LOAD") & !0xfff;
    let virt_end = loads
        .iter()
        .map(|p| p.virtual_addr() + p.mem_size())
        .max()
        .unwrap()
        .next_multiple_of(PAGE_SIZE);
    assert!(virt_start >= KERNEL_VMA_BASE, "segment below kernel base");

    let pages = ((virt_end - virt_start) / PAGE_SIZE) as usize;
    let phys_start = alloc_pages(memtype::KERNEL, pages);

    for ph in &loads {
        copy_segment(image, ph, phys_start + (ph.virtual_addr() - virt_start));
        let flags = ph.flags();
        let mut leaf = 0;
        if flags.is_write() {
            leaf |= PTE_WRITABLE;
        }
        if !flags.is_execute() {
            leaf |= PTE_NX;
        }
        let first = ph.virtual_addr() & !0xfff;
        let last = (ph.virtual_addr() + ph.mem_size()).next_multiple_of(PAGE_SIZE);
        for va in (first..last).step_by(PAGE_SIZE as usize) {
            pt.map_4k(va, phys_start + (va - virt_start), leaf);
        }
    }

    LoadedKernel {
        entry,
        phys_start,
        phys_end: phys_start + pages as u64 * PAGE_SIZE,
        virt_start,
        virt_end,
    }
}

fn copy_segment(image: &[u8], ph: &ProgramHeader, dest: u64) {
    let off = ph.offset() as usize;
    let filesz = ph.file_size() as usize;
    let src = image.get(off..off + filesz).expect("segment outside file");
    // SAFETY: `dest` lies inside the kernel allocation (zeroed, so .bss is
    // already clear) and the allocation spans the whole virtual range.
    unsafe { ptr::copy_nonoverlapping(src.as_ptr(), dest as *mut u8, filesz) };
}

fn find_rsdp() -> u64 {
    uefi::system::with_config_table(|tables| {
        let find = |g| tables.iter().find(|t| t.guid == g).map(|t| t.address as u64);
        find(ConfigTableEntry::ACPI2_GUID)
            .or_else(|| find(ConfigTableEntry::ACPI_GUID))
            .unwrap_or(0)
    })
}

fn framebuffer() -> FramebufferInfo {
    let none = FramebufferInfo {
        base: 0,
        width: 0,
        height: 0,
        pixels_per_scanline: 0,
        format: FramebufferFormat::Unknown,
        red_mask: 0,
        green_mask: 0,
        blue_mask: 0,
        reserved_mask: 0,
    };
    let Ok(handle) = boot::get_handle_for_protocol::<GraphicsOutput>() else {
        return none;
    };
    let Ok(mut gop) = boot::open_protocol_exclusive::<GraphicsOutput>(handle) else {
        return none;
    };
    let mode = gop.current_mode_info();
    let (w, h) = mode.resolution();
    let (format, masks) = match mode.pixel_format() {
        PixelFormat::Rgb => (FramebufferFormat::Rgb, (0xff, 0xff00, 0xff_0000, 0xff00_0000)),
        PixelFormat::Bgr => (FramebufferFormat::Bgr, (0xff_0000, 0xff00, 0xff, 0xff00_0000)),
        PixelFormat::Bitmask => {
            let m = mode.pixel_bitmask().unwrap();
            (FramebufferFormat::Bitmask, (m.red, m.green, m.blue, m.reserved))
        }
        PixelFormat::BltOnly => return none,
    };
    FramebufferInfo {
        base: gop.frame_buffer().as_mut_ptr() as u64,
        width: w as u32,
        height: h as u32,
        pixels_per_scanline: mode.stride() as u32,
        format,
        red_mask: masks.0,
        green_mask: masks.1,
        blue_mask: masks.2,
        reserved_mask: masks.3,
    }
}

#[entry]
fn main() -> Status {
    uefi::helpers::init().expect("uefi helpers");
    boot::set_watchdog_timer(0, 0x10000, None).ok();
    info!("aetheros loader: starting");

    let mut fs = uefi::fs::FileSystem::new(
        boot::get_image_file_system(boot::image_handle()).expect("no filesystem on boot device"),
    );
    let image = fs.read(KERNEL_PATH).expect("cannot read \\EFI\\OS\\KERNEL.ELF");
    let cmdline = fs.read(CMDLINE_PATH).unwrap_or_default();
    drop(fs);

    let mut pt = PageTables::new();
    pt.map_low_memory();
    let kernel = load_kernel(&image, &mut pt);
    drop(image);
    info!(
        "aetheros loader: kernel {:#x}..{:#x} at phys {:#x}, entry {:#x}",
        kernel.virt_start, kernel.virt_end, kernel.phys_start, kernel.entry
    );

    // BootInfo page: struct first, command line right after it.
    let bi_phys = alloc_pages(memtype::BOOT_INFO, 1);
    let cmd_phys = bi_phys + core::mem::size_of::<BootInfo>().next_multiple_of(64) as u64;
    let cmd = cmdline.trim_ascii();
    let cmd_len = cmd.len().min(MAX_CMDLINE);
    // SAFETY: the page is ours and 4 KiB long; struct + 2 KiB cmdline fit.
    unsafe { ptr::copy_nonoverlapping(cmd.as_ptr(), cmd_phys as *mut u8, cmd_len) };

    let rsdp = find_rsdp();
    let fb = framebuffer();
    info!("aetheros loader: exiting boot services");

    // SAFETY: no protocol or pool references survive past this point (the
    // file system and GOP handles were dropped above; `cmdline` is a pool
    // Vec we leak instead of dropping).
    core::mem::forget(cmdline);
    let mmap = unsafe { boot::exit_boot_services(Some(MemoryType(memtype::BOOT_INFO))) };
    let meta = mmap.meta();
    let mmap_phys = mmap.buffer().as_ptr() as u64;
    core::mem::forget(mmap); // backing pages are BOOT_INFO memory, kept by the kernel

    let info = BootInfo {
        magic: BOOTINFO_MAGIC,
        version: BOOTINFO_VERSION,
        size: core::mem::size_of::<BootInfo>() as u32,
        flags: 0,
        rsdp,
        memory_map: mmap_phys,
        memory_map_size: meta.map_size as u64,
        memory_descriptor_size: meta.desc_size as u64,
        memory_descriptor_version: meta.desc_version,
        reserved0: 0,
        framebuffer: fb,
        kernel_phys_start: kernel.phys_start,
        kernel_phys_end: kernel.phys_end,
        kernel_virt_start: kernel.virt_start,
        kernel_virt_end: kernel.virt_end,
        direct_map_base: DIRECT_MAP_BASE,
        direct_map_size: DIRECT_MAP_SIZE,
        page_table_root: pt.pml4,
        cmdline: cmd_phys,
        cmdline_len: cmd_len as u64,
    };
    // SAFETY: bi_phys is our BOOT_INFO page.
    unsafe { ptr::write(bi_phys as *mut BootInfo, info) };

    // SAFETY: the new tables identity-map all low memory (so this code and
    // the firmware stack stay mapped across the CR3 load) and map the kernel
    // at its link address. EFER.NXE must be on before any NX bit is live.
    unsafe {
        core::arch::asm!(
            "mov ecx, 0xC0000080",   // IA32_EFER
            "rdmsr",
            "or eax, 1 << 11",       // NXE
            "wrmsr",
            "mov cr3, rsi",
            "jmp r8",
            in("rsi") pt.pml4,
            in("r8") kernel.entry,
            in("rdi") DIRECT_MAP_BASE + bi_phys,
            options(noreturn),
        );
    }
}
