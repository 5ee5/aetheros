//! ACPI table discovery: RSDP -> XSDT/RSDT -> MADT (CPUs, IOAPICs, ISA
//! overrides) and FADT (power-off / reset). No AML interpreter: the S5 sleep
//! type is found by scanning the DSDT for `_S5_`, like the reference.

use alloc::vec::Vec;
use core::mem::size_of;

use spin::Once;

use crate::arch::x86_64::port::{inw, outb, outw};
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
        Self::parse_body(t.body())
    }

    /// Parses the MADT after its standard header. A record shorter than
    /// its type requires is skipped, not read past its end.
    fn parse_body(b: &[u8]) -> Self {
        if b.len() < 8 {
            return Madt::default();
        }
        let mut m = Madt { lapic_address: u32_at(b, 0) as u64, ..Default::default() };
        let mut off = 8;
        while off + 2 <= b.len() {
            let (ty, len) = (b[off], b[off + 1] as usize);
            if len < 2 || off + len > b.len() {
                break;
            }
            let r = &b[off..off + len];
            off += len;
            let min = match ty {
                0 => 8,
                1 => 12,
                2 => 10,
                5 => 12,
                9 => 16,
                _ => 2,
            };
            if len < min {
                log::warn!("acpi: MADT record type {ty} is {len} bytes, skipped");
                continue;
            }
            // Processor entries: only those enabled now. Online-capable ones
            // (bit 1) are hot-pluggable, not present at boot, and get no
            // INIT/SIPI.
            match ty {
                // Processor Local APIC.
                0 if u32_at(r, 4) & 1 != 0 => {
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
                9 if u32_at(r, 8) & 1 != 0 => {
                    m.cpus.push(CpuEntry { acpi_id: u32_at(r, 12), apic_id: u32_at(r, 4) })
                }
                _ => {}
            }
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
    /// SLP_TYPa and SLP_TYPb for S5, from the DSDT's `_S5` package.
    slp_typ_s5: Option<(u16, u16)>,
    /// Reset register (I/O space only) and value.
    reset: Option<(u16, u8)>,
}

impl Fadt {
    fn parse(t: Table) -> Self {
        let b = t.bytes();
        let mut f = Fadt {
            pm1a_cnt: u32_at(b, 64) as u16,
            pm1b_cnt: u32_at(b, 68) as u16,
            slp_typ_s5: None,
            reset: None,
        };
        // RESET_REG (generic address at 116) + RESET_VALUE (128), ACPI 2.0+.
        if b.len() >= 129 && b[116] == 1 && b.len() > 128 {
            f.reset = Some((u64_at(b, 120) as u16, b[128]));
        }
        let dsdt = u32_at(b, 40) as u64;
        if let Some(d) = (dsdt != 0).then(|| Table::at(PhysAddr::new(dsdt))).flatten() {
            f.slp_typ_s5 = s5_package(d.bytes());
        }
        f
    }
}

/// Finds `Name(_S5, Package() { SLP_TYPa, SLP_TYPb, ... })` in AML and
/// returns its first two elements. Returns `None` if `_S5` is missing or
/// is not a plain package of integers (a method, say).
fn s5_package(aml: &[u8]) -> Option<(u16, u16)> {
    let mut from = 0;
    while let Some(i) = aml[from..].windows(4).position(|w| w == b"_S5_") {
        let at = from + i;
        from = at + 4;
        // NameOp, optionally a root prefix, then the name.
        let named = at >= 1 && aml[at - 1] == 0x08
            || at >= 2 && aml[at - 1] == b'\\' && aml[at - 2] == 0x08;
        if !named || aml.get(at + 4) != Some(&0x12) {
            continue; // not a Name with a PackageOp
        }
        // PkgLength: bits 7:6 of the lead byte count the bytes that follow.
        let lead = *aml.get(at + 5)?;
        let mut p = at + 6 + (lead >> 6) as usize;
        let elements = *aml.get(p)?;
        p += 1;
        if elements < 2 {
            return None;
        }
        let a = aml_integer(aml, &mut p)?;
        let b = aml_integer(aml, &mut p)?;
        return Some(((a & 7) as u16, (b & 7) as u16));
    }
    None
}

/// Decodes one AML integer constant at `*p` and advances past it.
fn aml_integer(aml: &[u8], p: &mut usize) -> Option<u64> {
    let op = *aml.get(*p)?;
    let width = match op {
        0x00 | 0x01 => {
            *p += 1;
            return Some(op as u64); // ZeroOp, OneOp
        }
        0xff => {
            *p += 1;
            return Some(u64::MAX); // OnesOp
        }
        0x0a => 1,
        0x0b => 2,
        0x0c => 4,
        0x0e => 8,
        _ => return None,
    };
    let bytes = aml.get(*p + 1..*p + 1 + width)?;
    *p += 1 + width;
    Some(bytes.iter().rev().fold(0, |v, &b| v << 8 | b as u64))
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
    let Some(f) = ACPI.get().and_then(|a| a.fadt.as_ref()) else { return };
    let Some((typ_a, typ_b)) = f.slp_typ_s5 else {
        log::warn!("acpi: no _S5 package in the DSDT, cannot power off");
        return;
    };
    if f.pm1a_cnt == 0 {
        return;
    }
    const SLP_TYP: u16 = 7 << 10;
    const SLP_EN: u16 = 1 << 13;
    // SAFETY: PM1 control ports come from the FADT. Other bits (SCI_EN in
    // particular) are kept; PM1b, if present, is written first, since the
    // PM1a write is the one that usually takes effect.
    unsafe {
        if f.pm1b_cnt != 0 {
            let v = inw(f.pm1b_cnt) & !(SLP_TYP | SLP_EN);
            outw(f.pm1b_cnt, v | typ_b << 10 | SLP_EN);
        }
        let v = inw(f.pm1a_cnt) & !(SLP_TYP | SLP_EN);
        outw(f.pm1a_cnt, v | typ_a << 10 | SLP_EN);
    }
    // The transition is not instantaneous.
    crate::arch::x86_64::time::spin_us(100_000);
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

fn madt_records() {
    let mut b = alloc::vec![0u8; 8];
    b[0..4].copy_from_slice(&0xfee0_0000u32.to_le_bytes());
    b.extend_from_slice(&[0, 8, 0, 0, 1, 0, 0, 0]); // CPU, APIC 0, enabled
    b.extend_from_slice(&[0, 8, 1, 1, 2, 0, 0, 0]); // APIC 1, online-capable only
    b.extend_from_slice(&[0, 8, 2, 2, 0, 0, 0, 0]); // APIC 2, disabled
    b.extend_from_slice(&[1, 4, 0, 0]); // I/O APIC record cut short
    b.extend_from_slice(&[0, 8, 3, 3, 1, 0, 0, 0]); // APIC 3, enabled
    let m = Madt::parse_body(&b);
    crate::check_eq!(m.lapic_address, 0xfee0_0000);
    crate::check_eq!(m.cpus.iter().map(|c| c.apic_id).collect::<Vec<_>>(), alloc::vec![0, 3]);
    crate::check!(m.ioapics.is_empty());
    crate::check!(Madt::parse_body(&[0; 4]).cpus.is_empty()); // truncated header
}
crate::ktest!("acpi_madt", madt_records);

fn s5_parsing() {
    // QEMU: Name(_S5, Package(4) { Zero, Zero, Zero, Zero })
    crate::check_eq!(s5_package(b"\x08_S5_\x12\x06\x04\x00\x00\x00\x00"), Some((0, 0)));
    // BytePrefix values, a two-byte PkgLength and a root prefix.
    crate::check_eq!(
        s5_package(b"\x10_S5_\x08\\_S5_\x12\x40\x00\x02\x0a\x07\x0a\x05"),
        Some((7, 5))
    );
    // A method, not a package.
    crate::check_eq!(s5_package(b"\x14_S5_\x01"), None);
    crate::check_eq!(s5_package(b"\x08_S5_\x12\x03\x02\x0a"), None); // truncated
    // The firmware we boot on must describe S5.
    crate::check!(ACPI.get().and_then(|a| a.fadt.as_ref()).is_some_and(|f| f.slp_typ_s5.is_some()));
}
crate::ktest!("acpi_s5", s5_parsing);
