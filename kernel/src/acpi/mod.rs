//! ACPI table discovery: RSDP -> XSDT/RSDT -> MADT (CPUs, IOAPICs, ISA
//! overrides) and FADT (power-off / reset). No AML interpreter: the S5 sleep
//! type is found by scanning the DSDT for `_S5_`, like the reference.

use alloc::vec::Vec;
use core::mem::size_of;

use spin::Once;

use crate::arch::x86_64::port::{outb, outw};
use crate::mem::addr::PhysAddr;

#[repr(C, packed)]
struct Rsdp {
    signature: [u8; 8],
    checksum: u8,
    oem_id: [u8; 6],
    revision: u8,
    rsdt_address: u32,
    length: u32,
    xsdt_address: u64,
    extended_checksum: u8,
    reserved: [u8; 3],
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct SdtHeader {
    signature: [u8; 4],
    length: u32,
    revision: u8,
    checksum: u8,
    oem_id: [u8; 6],
    oem_table_id: [u8; 8],
    oem_revision: u32,
    creator_id: u32,
    creator_revision: u32,
}

/// A validated ACPI table in physical memory.
#[derive(Clone, Copy)]
struct Table {
    phys: PhysAddr,
    len: usize,
}

impl Table {
    /// Validates the header and checksum of the table at `phys`.
    fn at(phys: PhysAddr) -> Option<Self> {
        // SAFETY: ACPI tables live in reserved firmware memory covered by the
        // direct map; the header is read unaligned.
        let hdr: SdtHeader = unsafe { phys.to_virt().as_ptr::<SdtHeader>().read_unaligned() };
        let len = hdr.length as usize;
        if len < size_of::<SdtHeader>() {
            return None;
        }
        let t = Self { phys, len };
        (t.bytes().iter().fold(0u8, |a, &b| a.wrapping_add(b)) == 0).then_some(t)
    }

    fn bytes(&self) -> &'static [u8] {
        // SAFETY: see `at`; the length comes from the header.
        unsafe { core::slice::from_raw_parts(self.phys.to_virt().as_ptr(), self.len) }
    }

    fn signature(&self) -> [u8; 4] {
        self.bytes()[..4].try_into().unwrap()
    }

    fn body(&self) -> &'static [u8] {
        &self.bytes()[size_of::<SdtHeader>()..]
    }
}

fn u16_at(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(b[off..off + 2].try_into().unwrap())
}
fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

#[derive(Clone, Copy, Debug)]
pub struct CpuEntry {
    pub acpi_id: u32,
    pub apic_id: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct IoApicEntry {
    pub id: u8,
    pub address: u32,
    pub gsi_base: u32,
}

/// ISA IRQ -> GSI remapping (MADT type 2).
#[derive(Clone, Copy, Debug)]
pub struct IsaOverride {
    pub irq: u8,
    pub gsi: u32,
    pub active_low: bool,
    pub level: bool,
}

#[derive(Debug, Default)]
pub struct Madt {
    pub lapic_address: u64,
    /// Usable CPUs in MADT order; the firmware lists the BSP first.
    pub cpus: Vec<CpuEntry>,
    pub ioapics: Vec<IoApicEntry>,
    pub overrides: Vec<IsaOverride>,
}

impl Madt {
    fn parse(t: Table) -> Self {
        let b = t.body();
        let mut m = Madt { lapic_address: u32_at(b, 0) as u64, ..Default::default() };
        let mut off = 8;
        while off + 2 <= b.len() {
            let (ty, len) = (b[off], b[off + 1] as usize);
            if len < 2 || off + len > b.len() {
                break;
            }
            let r = &b[off..off + len];
            match ty {
                // Processor Local APIC: enabled or online-capable.
                0 if u32_at(r, 4) & 3 != 0 => {
                    m.cpus.push(CpuEntry { acpi_id: r[2] as u32, apic_id: r[3] as u32 })
                }
                1 => m.ioapics.push(IoApicEntry {
                    id: r[2],
                    address: u32_at(r, 4),
                    gsi_base: u32_at(r, 8),
                }),
                2 => {
                    let flags = u16_at(r, 8);
                    m.overrides.push(IsaOverride {
                        irq: r[3],
                        gsi: u32_at(r, 4),
                        active_low: flags & 3 == 3,
                        level: (flags >> 2) & 3 == 3,
                    });
                }
                // Local APIC address override.
                5 => m.lapic_address = u64_at(r, 4),
                // Processor Local x2APIC.
                9 if u32_at(r, 8) & 3 != 0 => {
                    m.cpus.push(CpuEntry { acpi_id: u32_at(r, 12), apic_id: u32_at(r, 4) })
                }
                _ => {}
            }
            off += len;
        }
        m
    }

    /// GSI and polarity/trigger for an ISA IRQ, honouring overrides
    /// (e.g. QEMU routes the PIT's IRQ0 to GSI2).
    pub fn isa_irq(&self, irq: u8) -> IsaOverride {
        self.overrides.iter().find(|o| o.irq == irq).copied().unwrap_or(IsaOverride {
            irq,
            gsi: irq as u32,
            active_low: false,
            level: false,
        })
    }
}

/// Power-management data from the FADT.
#[derive(Debug, Default)]
struct Fadt {
    pm1a_cnt: u16,
    pm1b_cnt: u16,
    slp_typ_s5: u16,
    /// Reset register (I/O space only) and value.
    reset: Option<(u16, u8)>,
}

impl Fadt {
    fn parse(t: Table) -> Self {
        let b = t.bytes();
        let mut f = Fadt {
            pm1a_cnt: u32_at(b, 64) as u16,
            pm1b_cnt: u32_at(b, 68) as u16,
            slp_typ_s5: 5, // QEMU's value; refined from the DSDT below
            reset: None,
        };
        // RESET_REG (generic address at 116) + RESET_VALUE (128), ACPI 2.0+.
        if b.len() >= 129 && b[116] == 1 && b.len() > 128 {
            f.reset = Some((u64_at(b, 120) as u16, b[128]));
        }
        let dsdt = u32_at(b, 40) as u64;
        if let Some(d) = (dsdt != 0).then(|| Table::at(PhysAddr::new(dsdt))).flatten() {
            let bytes = d.bytes();
            if let Some(i) = bytes.windows(4).position(|w| w == b"_S5_") {
                // NameOp _S5_ PackageOp PkgLength NumElements BytePrefix(0x0a) value
                if let Some(j) =
                    bytes[i + 4..(i + 18).min(bytes.len())].iter().position(|&x| x == 0x0a)
                {
                    f.slp_typ_s5 = bytes.get(i + 4 + j + 1).copied().unwrap_or(5) as u16;
                }
            }
        }
        f
    }
}

struct Acpi {
    madt: Madt,
    fadt: Option<Fadt>,
}

static ACPI: Once<Acpi> = Once::new();

/// Parses the tables the kernel needs. Panics without an RSDP or MADT:
/// the kernel cannot run interrupts without them.
pub fn init(rsdp_phys: u64) {
    assert!(rsdp_phys != 0, "acpi: no RSDP from the loader");
    // SAFETY: the RSDP lives in firmware memory under the direct map.
    let rsdp: Rsdp =
        unsafe { PhysAddr::new(rsdp_phys).to_virt().as_ptr::<Rsdp>().read_unaligned() };
    assert!(&rsdp.signature == b"RSD PTR ", "acpi: bad RSDP signature");

    let (root, entry_size) = if rsdp.revision >= 2 && rsdp.xsdt_address != 0 {
        (rsdp.xsdt_address, 8)
    } else {
        (rsdp.rsdt_address as u64, 4)
    };
    let root = Table::at(PhysAddr::new(root)).expect("acpi: bad XSDT/RSDT checksum");
    let entries = root.body();
    let tables = (0..entries.len() / entry_size).filter_map(|i| {
        let addr =
            if entry_size == 8 { u64_at(entries, i * 8) } else { u32_at(entries, i * 4) as u64 };
        Table::at(PhysAddr::new(addr))
    });

    let mut madt = None;
    let mut fadt = None;
    for t in tables {
        match &t.signature() {
            b"APIC" => madt = Some(Madt::parse(t)),
            b"FACP" => fadt = Some(Fadt::parse(t)),
            _ => {}
        }
    }
    let madt = madt.expect("acpi: MADT not found");
    log::info!(
        "acpi: rev {}, {} cpus, {} ioapic(s), lapic {:#x}, {} ISA overrides",
        rsdp.revision,
        madt.cpus.len(),
        madt.ioapics.len(),
        madt.lapic_address,
        madt.overrides.len()
    );
    ACPI.call_once(|| Acpi { madt, fadt });
}

pub fn madt() -> &'static Madt {
    &ACPI.get().expect("acpi not initialized").madt
}

/// Enters S5 (soft off). Returns only if that failed.
pub fn poweroff() {
    if let Some(f) = ACPI.get().and_then(|a| a.fadt.as_ref())
        && f.pm1a_cnt != 0
    {
        let v = (f.slp_typ_s5 << 10) | (1 << 13); // SLP_TYPx | SLP_EN
        // SAFETY: PM1 control ports come from the FADT.
        unsafe {
            outw(f.pm1a_cnt, v);
            if f.pm1b_cnt != 0 {
                outw(f.pm1b_cnt, v);
            }
        }
    }
}

/// Resets the machine via the FADT reset register, then port 0xCF9.
pub fn reboot() -> ! {
    // SAFETY: the reset register and 0xCF9 are reset controls; resetting is
    // the intent.
    unsafe {
        if let Some((port, value)) = ACPI.get().and_then(|a| a.fadt.as_ref()).and_then(|f| f.reset)
        {
            outb(port, value);
        }
        outb(0xcf9, 0x06);
    }
    crate::arch::x86_64::cpu::halt_forever()
}

fn madt_sane() {
    let m = madt();
    crate::check!(!m.cpus.is_empty());
    crate::check!(!m.ioapics.is_empty());
    crate::check!(m.lapic_address != 0);
    // Tests may run on any CPU: ours must be listed, and the BSP (CPU 0) first.
    crate::check!(m.cpus.iter().any(|c| c.apic_id == crate::arch::x86_64::lapic::id()));
    let bsp = crate::arch::x86_64::percpu::all().next().map(|c| c.lapic_id);
    crate::check_eq!(Some(m.cpus[0].apic_id), bsp);
}
crate::ktest!("acpi", madt_sane);
