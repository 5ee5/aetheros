//! I/O APIC: routes device interrupts (GSIs) to LAPIC vectors.

use alloc::vec::Vec;

use spin::Once;

use crate::acpi;
use crate::mem::addr::{PhysAddr, VirtAddr};
use crate::mem::vmm;
use crate::sync::IrqSpinLock;

const MASKED: u32 = 1 << 16;
const LEVEL: u32 = 1 << 15;
const ACTIVE_LOW: u32 = 1 << 13;

struct IoApic {
    base: VirtAddr,
    gsi_base: u32,
    entries: u32,
}

impl IoApic {
    fn write(&self, reg: u32, value: u32) {
        // SAFETY: IOREGSEL/IOWIN in this IOAPIC's mapped page; callers hold
        // the IOAPIC lock so the select/data pair is not interleaved.
        unsafe {
            self.base.as_mut_ptr::<u32>().write_volatile(reg);
            self.base.offset(0x10).as_mut_ptr::<u32>().write_volatile(value);
        }
    }
    fn read(&self, reg: u32) -> u32 {
        // SAFETY: as in `write`.
        unsafe {
            self.base.as_mut_ptr::<u32>().write_volatile(reg);
            self.base.offset(0x10).as_ptr::<u32>().read_volatile()
        }
    }
    fn set_entry(&self, index: u32, low: u32, high: u32) {
        self.write(0x10 + 2 * index, MASKED);
        self.write(0x11 + 2 * index, high);
        self.write(0x10 + 2 * index, low);
    }
}

static IOAPICS: Once<IrqSpinLock<Vec<IoApic>>> = Once::new();

pub fn init() {
    let mut list = Vec::new();
    for e in &acpi::madt().ioapics {
        let base =
            vmm::map_mmio(PhysAddr::new(e.address as u64), 0x20).expect("ioapic: map failed");
        let mut io = IoApic { base, gsi_base: e.gsi_base, entries: 0 };
        io.entries = ((io.read(1) >> 16) & 0xff) + 1;
        for i in 0..io.entries {
            io.set_entry(i, MASKED, 0);
        }
        log::info!(
            "ioapic: id {} gsi {}..{} at {:#x}",
            e.id,
            e.gsi_base,
            e.gsi_base + io.entries,
            base
        );
        list.push(io);
    }
    IOAPICS.call_once(|| IrqSpinLock::new(list));
}

/// Routes `gsi` to `vector` on the CPU with LAPIC id `dest`, unmasked.
pub fn route(gsi: u32, vector: u8, dest: u32, active_low: bool, level: bool) {
    let list = IOAPICS.get().expect("ioapic not initialized").lock();
    let io = list
        .iter()
        .find(|io| gsi >= io.gsi_base && gsi < io.gsi_base + io.entries)
        .unwrap_or_else(|| panic!("ioapic: no IOAPIC handles GSI {gsi}"));
    let mut low = vector as u32; // fixed delivery, physical destination
    if active_low {
        low |= ACTIVE_LOW;
    }
    if level {
        low |= LEVEL;
    }
    io.set_entry(gsi - io.gsi_base, low, dest << 24);
}

/// Routes a legacy ISA IRQ, applying the MADT's source overrides.
pub fn route_isa(irq: u8, vector: u8, dest: u32) {
    let o = acpi::madt().isa_irq(irq);
    route(o.gsi, vector, dest, o.active_low, o.level);
}
