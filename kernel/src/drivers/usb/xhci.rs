//! xHCI host controller, polled. Every device on a connected root-hub port
//! is enumerated and its bulk and interrupt-IN endpoints configured (no
//! hubs, no hot plug). One event ring serves everything: whoever waits for
//! a completion drains it under the controller lock and files each event
//! by the address of the TRB it completes, so transfers on different
//! endpoints never lose each other's events.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use super::{Endpoint, EndpointKind, Interface, Setup, TransferError};
use crate::arch::x86_64::time;
use crate::drivers::mmio::{Mmio, poll};
use crate::drivers::pci;
use crate::mem::dma::DmaBuffer;
use crate::sync::IrqSpinLock;

// Operational registers (relative to CAPLENGTH).
const USBCMD: u64 = 0x00;
const USBSTS: u64 = 0x04;
const CRCR: u64 = 0x18;
const DCBAAP: u64 = 0x30;
const CONFIG: u64 = 0x38;
const PORTSC: u64 = 0x400;

const CMD_RUN: u32 = 1 << 0;
const CMD_RESET: u32 = 1 << 1;
const STS_HALTED: u32 = 1 << 0;
const STS_NOT_READY: u32 = 1 << 11;

const PORT_CONNECTED: u32 = 1 << 0;
const PORT_ENABLED: u32 = 1 << 1;
const PORT_RESET: u32 = 1 << 4;
const PORT_RESET_CHANGE: u32 = 1 << 21;
/// Write-1-to-clear change bits (and PED, which a 1 would disable): never
/// write these back by accident.
const PORT_PRESERVE_MASK: u32 = !(PORT_ENABLED | (0x7f << 17));

// Interrupter 0 (relative to the runtime base).
const IR0: u64 = 0x20;
const ERSTSZ: u64 = IR0 + 0x08;
const ERSTBA: u64 = IR0 + 0x10;
const ERDP: u64 = IR0 + 0x18;
const ERDP_BUSY: u64 = 1 << 3;

// TRB types.
const NORMAL: u32 = 1;
const SETUP: u32 = 2;
const DATA: u32 = 3;
const STATUS: u32 = 4;
const LINK: u32 = 6;
const ENABLE_SLOT: u32 = 9;
const ADDRESS_DEVICE: u32 = 11;
const CONFIGURE_ENDPOINT: u32 = 12;
const EVALUATE_CONTEXT: u32 = 13;
const RESET_ENDPOINT: u32 = 14;
const SET_TR_DEQUEUE: u32 = 16;
const EV_TRANSFER: u32 = 32;
const EV_COMMAND: u32 = 33;

const CYCLE: u32 = 1 << 0;
const TOGGLE_CYCLE: u32 = 1 << 1;
const IOC: u32 = 1 << 5;
const IDT: u32 = 1 << 6;
const DIR_IN: u32 = 1 << 16;

const CC_SUCCESS: u32 = 1;
const CC_SHORT_PACKET: u32 = 13;

const RING_TRBS: usize = 256;
const COMMAND_TIMEOUT_MS: u64 = 1000;
const TRANSFER_TIMEOUT_MS: u64 = 5000;

fn trb_type(t: u32) -> u32 {
    t << 10
}

/// A producer ring (command or transfer): one page of TRBs, the last a
/// link back to the start that flips the cycle state.
struct Ring {
    buf: DmaBuffer,
    enq: usize,
    cycle: u32,
}

impl Ring {
    fn new() -> Option<Self> {
        let buf = DmaBuffer::new(RING_TRBS * 16)?;
        let link = buf.ptr::<[u32; 4]>((RING_TRBS - 1) * 16);
        let phys = buf.phys();
        // SAFETY: in bounds; the controller has not seen the ring yet.
        unsafe {
            link.write_volatile([
                phys as u32,
                (phys >> 32) as u32,
                0,
                trb_type(LINK) | TOGGLE_CYCLE,
            ])
        };
        Some(Self { buf, enq: 0, cycle: 1 })
    }

    fn phys(&self) -> u64 {
        self.buf.phys()
    }

    /// Queues one TRB and returns its physical address.
    fn push(&mut self, param: u64, status: u32, control: u32) -> u64 {
        let at = self.enq * 16;
        let p = self.buf.ptr::<[u32; 4]>(at);
        // SAFETY: in bounds. The dword with the cycle bit goes last, so the
        // controller never sees a half-written TRB as valid.
        unsafe {
            let w = p.cast::<u32>();
            w.write_volatile(param as u32);
            w.add(1).write_volatile((param >> 32) as u32);
            w.add(2).write_volatile(status);
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            w.add(3).write_volatile(control | self.cycle);
        }
        let phys = self.buf.phys() + at as u64;
        self.enq += 1;
        if self.enq == RING_TRBS - 1 {
            // Hand the link TRB over with the current cycle, then flip.
            let link = self.buf.ptr::<u32>((RING_TRBS - 1) * 16 + 12);
            // SAFETY: in bounds.
            unsafe { link.write_volatile(trb_type(LINK) | TOGGLE_CYCLE | self.cycle) };
            self.enq = 0;
            self.cycle ^= 1;
        }
        phys
    }
}

#[derive(Clone, Copy, Debug)]
struct Completion {
    code: u32,
    residue: u32,
    slot: u8,
}

struct EndpointState {
    info: Endpoint,
    dci: u8,
    ring: Ring,
}

struct Device {
    slot: u8,
    _dev_ctx: DmaBuffer,
    ep0: Ring,
    eps: Vec<EndpointState>,
}

struct State {
    dcbaa: DmaBuffer,
    _scratchpad: Vec<DmaBuffer>,
    commands: Ring,
    events: DmaBuffer,
    _erst: DmaBuffer,
    ev_deq: usize,
    ev_cycle: u32,
    /// Completion events not yet collected, by TRB address.
    done: BTreeMap<u64, Completion>,
    devices: BTreeMap<u8, Device>,
}

pub struct Xhci {
    cap: Mmio,
    op: u64,
    rt: u64,
    db: u64,
    ctx_size: usize,
    ports: u8,
    state: IrqSpinLock<State>,
}

/// A handle on one enumerated device.
#[derive(Clone, Copy, Debug)]
pub struct DeviceId {
    pub slot: u8,
}

impl Xhci {
    fn op_read(&self, off: u64) -> u32 {
        self.cap.read32(self.op + off)
    }
    fn op_write(&self, off: u64, v: u32) {
        self.cap.write32(self.op + off, v)
    }
    fn portsc(&self, port: u8) -> u32 {
        self.op_read(PORTSC + 0x10 * (port as u64 - 1))
    }
    fn set_portsc(&self, port: u8, v: u32) {
        self.op_write(PORTSC + 0x10 * (port as u64 - 1), v)
    }
    fn ring_doorbell(&self, slot: u8, target: u32) {
        self.cap.write32(self.db + 4 * slot as u64, target);
    }

    /// Moves every pending event into the completion table.
    fn reap(&self, s: &mut State) {
        loop {
            let ev = s.events.ptr::<u32>(s.ev_deq * 16);
            // SAFETY: in bounds; volatile because the controller writes it.
            // The cycle dword is read first, and the rest only once it shows
            // the TRB is ours: read in any other order, a TRB being written
            // can pair the new cycle bit with the last lap's TRB pointer.
            let control = unsafe { ev.add(3).read_volatile() };
            if control & CYCLE != s.ev_cycle {
                break;
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
            // SAFETY: as above.
            let (lo, hi, status) = unsafe {
                (ev.read_volatile(), ev.add(1).read_volatile(), ev.add(2).read_volatile())
            };
            let ty = (control >> 10) & 0x3f;
            if ty == EV_TRANSFER || ty == EV_COMMAND {
                let trb = lo as u64 | (hi as u64) << 32;
                let c = Completion {
                    code: status >> 24,
                    residue: status & 0xff_ffff,
                    slot: (control >> 24) as u8,
                };
                s.done.insert(trb, c);
            }
            s.ev_deq += 1;
            if s.ev_deq == RING_TRBS {
                s.ev_deq = 0;
                s.ev_cycle ^= 1;
            }
            let erdp = s.events.phys() + (s.ev_deq * 16) as u64;
            self.cap.write64(self.rt + ERDP, erdp | ERDP_BUSY);
        }
    }

    /// Takes the completion for `trb` if it has arrived.
    fn try_collect(&self, trb: u64) -> Option<Completion> {
        let mut s = self.state.lock();
        self.reap(&mut s);
        s.done.remove(&trb)
    }

    fn wait(&self, trb: u64, timeout_ms: u64) -> Option<Completion> {
        let mut got = None;
        poll(timeout_ms, || {
            got = self.try_collect(trb);
            got.is_some()
        });
        got
    }

    fn command(&self, param: u64, control: u32) -> Option<Completion> {
        let trb = {
            let mut s = self.state.lock();
            let trb = s.commands.push(param, 0, control);
            s.done.remove(&trb);
            self.ring_doorbell(0, 0);
            trb
        };
        let c = self.wait(trb, COMMAND_TIMEOUT_MS);
        if c.is_none() {
            log::warn!("xhci: command {:#x} timed out", control >> 10 & 0x3f);
        }
        c
    }

    fn command_ok(&self, param: u64, control: u32) -> Option<Completion> {
        self.command(param, control).filter(|c| c.code == CC_SUCCESS)
    }

    /// A control transfer on endpoint 0; `data` is a DMA buffer region
    /// (physical address and length) for the data stage, if any.
    pub fn control(
        &self,
        dev: DeviceId,
        setup: Setup,
        data: Option<u64>,
    ) -> Result<(), TransferError> {
        let input = setup.request_type & 0x80 != 0;
        let len = setup.length as u32;
        let trb = {
            let mut s = self.state.lock();
            let d = s.devices.get_mut(&dev.slot).ok_or(TransferError::NoDevice)?;
            let trt = match (len, input) {
                (0, _) => 0,
                (_, false) => 2,
                (_, true) => 3,
            };
            d.ep0.push(setup.to_u64(), 8, trb_type(SETUP) | IDT | trt << 16);
            if len > 0 {
                let buf = data.ok_or(TransferError::Stall)?;
                d.ep0.push(buf, len, trb_type(DATA) | if input { DIR_IN } else { 0 });
            }
            // The status stage runs opposite to the data stage.
            let status_in = len == 0 || !input;
            let trb = d.ep0.push(0, 0, trb_type(STATUS) | IOC | if status_in { DIR_IN } else { 0 });
            s.done.remove(&trb);
            self.ring_doorbell(dev.slot, 1);
            trb
        };
        match self.wait(trb, TRANSFER_TIMEOUT_MS) {
            Some(c) if c.code == CC_SUCCESS || c.code == CC_SHORT_PACKET => Ok(()),
            Some(c) => Err(TransferError::Failed(c.code)),
            None => Err(TransferError::Timeout),
        }
    }

    /// Queues a transfer on endpoint `ep` (an index into the device's
    /// endpoint list) and returns the TRB to wait for.
    fn queue(&self, dev: DeviceId, ep: usize, buf: u64, len: u32) -> Result<u64, TransferError> {
        let mut s = self.state.lock();
        let d = s.devices.get_mut(&dev.slot).ok_or(TransferError::NoDevice)?;
        let e = d.eps.get_mut(ep).ok_or(TransferError::NoDevice)?;
        let dci = e.dci;
        let trb = e.ring.push(buf, len, trb_type(NORMAL) | IOC);
        // A completion left from an earlier lap (one that arrived after its
        // waiter timed out) must not answer this TRB.
        s.done.remove(&trb);
        self.ring_doorbell(dev.slot, dci as u32);
        Ok(trb)
    }

    fn finish(c: Completion, len: u32) -> Result<usize, TransferError> {
        match c.code {
            CC_SUCCESS | CC_SHORT_PACKET => Ok(len.saturating_sub(c.residue) as usize),
            code => Err(TransferError::Failed(code)),
        }
    }

    /// A bulk transfer; returns the bytes moved.
    pub fn bulk(
        &self,
        dev: DeviceId,
        ep: usize,
        buf: u64,
        len: u32,
    ) -> Result<usize, TransferError> {
        let trb = self.queue(dev, ep, buf, len)?;
        let c = self.wait(trb, TRANSFER_TIMEOUT_MS).ok_or(TransferError::Timeout)?;
        Self::finish(c, len)
    }

    /// Recovers endpoint `ep` after a failed transfer. An error halts the
    /// endpoint, and the controller then ignores the doorbell: Reset
    /// Endpoint clears the halt, and Set TR Dequeue Pointer moves the
    /// controller past the failed TRB to where the next one will be queued.
    /// The caller still clears any halt on the device side.
    pub fn reset_endpoint(&self, dev: DeviceId, ep: usize) -> Result<(), TransferError> {
        let (dci, deq) = {
            let s = self.state.lock();
            let d = s.devices.get(&dev.slot).ok_or(TransferError::NoDevice)?;
            let e = d.eps.get(ep).ok_or(TransferError::NoDevice)?;
            (e.dci, (e.ring.phys() + e.ring.enq as u64 * 16) | e.ring.cycle as u64)
        };
        let target = (dci as u32) << 16 | (dev.slot as u32) << 24;
        // Fails with a context-state error if the endpoint was not halted;
        // the dequeue pointer is moved either way.
        let _ = self.command_ok(0, trb_type(RESET_ENDPOINT) | target);
        let c =
            self.command(deq, trb_type(SET_TR_DEQUEUE) | target).ok_or(TransferError::Timeout)?;
        if c.code != CC_SUCCESS {
            return Err(TransferError::Failed(c.code));
        }
        Ok(())
    }

    /// Arms an interrupt-IN transfer; collect it with [`Self::interrupt_result`].
    pub fn interrupt_arm(
        &self,
        dev: DeviceId,
        ep: usize,
        buf: u64,
        len: u32,
    ) -> Result<u64, TransferError> {
        self.queue(dev, ep, buf, len)
    }

    /// `Ok(None)` while the device has nothing to report.
    pub fn interrupt_result(&self, trb: u64, len: u32) -> Result<Option<usize>, TransferError> {
        self.try_collect(trb).map(|c| Self::finish(c, len)).transpose()
    }

    pub fn endpoints(&self, dev: DeviceId) -> Vec<Endpoint> {
        let s = self.state.lock();
        s.devices.get(&dev.slot).map(|d| d.eps.iter().map(|e| e.info).collect()).unwrap_or_default()
    }

    /// Resets `port` and returns its speed if a device is enabled on it.
    fn reset_port(&self, port: u8) -> Option<u32> {
        let sc = self.portsc(port);
        if sc & PORT_CONNECTED == 0 {
            return None;
        }
        self.set_portsc(port, (sc & PORT_PRESERVE_MASK) | PORT_RESET);
        if !poll(500, || self.portsc(port) & PORT_RESET_CHANGE != 0) {
            return None;
        }
        let sc = self.portsc(port);
        // Acknowledge every change bit.
        self.set_portsc(port, (sc & PORT_PRESERVE_MASK) | (sc & (0x7f << 17)));
        (sc & PORT_ENABLED != 0).then_some((sc >> 10) & 0xf)
    }

    fn slot_ctx(&self, ctx: &DmaBuffer, input: bool) -> *mut [u32; 8] {
        ctx.ptr(if input { self.ctx_size } else { 0 })
    }

    /// Endpoint context `dci` inside an input context.
    fn ep_ctx(&self, input: &DmaBuffer, dci: u8) -> *mut [u32; 8] {
        input.ptr((dci as usize + 1) * self.ctx_size)
    }

    /// Enable Slot, Address Device, and read the descriptors.
    fn enumerate(&self, port: u8, speed: u32) -> Option<(DeviceId, Vec<Interface>, u8)> {
        let slot = self.command_ok(0, trb_type(ENABLE_SLOT))?.slot;
        let dev_ctx = DmaBuffer::new(32 * self.ctx_size)?;
        let input = DmaBuffer::new(33 * self.ctx_size)?;
        let ep0 = Ring::new()?;
        // EP0's size is fixed for low, high and super speed. A full-speed
        // device may use 8, 16, 32 or 64: start at 64 and correct it from
        // bMaxPacketSize0 below.
        let mps0: u32 = match speed {
            2 => 8,     // low speed
            4.. => 512, // super speed
            _ => 64,    // full / high speed
        };
        let ring = ep0.phys();
        // CErr 3, control, dequeue cycle 1, average TRB length 8.
        let ep0_ctx = move |mps: u32| {
            [0, 3 << 1 | 4 << 3 | mps << 16, ring as u32 | 1, (ring >> 32) as u32, 8, 0, 0, 0]
        };
        // SAFETY (all context writes below): in bounds of their buffers,
        // which the controller only reads during the commands that follow.
        unsafe {
            input.ptr::<[u32; 8]>(0).write_volatile([0, 0b11, 0, 0, 0, 0, 0, 0]); // add slot + EP0
            self.slot_ctx(&input, true).write_volatile([
                speed << 20 | 1 << 27,
                (port as u32) << 16,
                0,
                0,
                0,
                0,
                0,
                0,
            ]);
            self.ep_ctx(&input, 1).write_volatile(ep0_ctx(mps0));
        }
        {
            let s = self.state.lock();
            // SAFETY: slot < MaxSlots (the controller handed it out).
            unsafe { s.dcbaa.ptr::<u64>(slot as usize * 8).write_volatile(dev_ctx.phys()) };
        }
        self.state
            .lock()
            .devices
            .insert(slot, Device { slot, _dev_ctx: dev_ctx, ep0, eps: Vec::new() });
        if self.command_ok(input.phys(), trb_type(ADDRESS_DEVICE) | (slot as u32) << 24).is_none() {
            log::warn!("xhci: port {port}: address device failed");
            return None;
        }
        let id = DeviceId { slot };
        let buf = DmaBuffer::new(4096)?;
        let get = |ty: u16, len: u16| {
            let setup =
                Setup { request_type: 0x80, request: 6, value: ty << 8, index: 0, length: len };
            self.control(id, setup, Some(buf.phys())).ok()
        };
        // The first 8 bytes of the device descriptor arrive in one packet
        // whatever EP0's size, and end with bMaxPacketSize0.
        get(1, 8)?;
        let real = buf.as_mut_slice()[7] as u32;
        if speed == 1 && real != mps0 && matches!(real, 8 | 16 | 32) {
            // SAFETY: as above; the controller reads it during Evaluate Context.
            unsafe {
                input.ptr::<[u32; 8]>(0).write_volatile([0, 0b10, 0, 0, 0, 0, 0, 0]); // EP0 only
                self.ep_ctx(&input, 1).write_volatile(ep0_ctx(real));
            }
            let cmd = trb_type(EVALUATE_CONTEXT) | (slot as u32) << 24;
            if self.command_ok(input.phys(), cmd).is_none() {
                log::warn!("xhci: port {port}: setting EP0 size {real} failed");
                return None;
            }
            log::info!("xhci: port {port}: EP0 max packet size {real}");
        }
        get(1, 18)?; // the whole device descriptor
        get(2, 9)?;
        let total = u16::from_le_bytes([buf.as_mut_slice()[2], buf.as_mut_slice()[3]]).min(4096);
        get(2, total)?;
        let config = buf.as_mut_slice()[..total as usize].to_vec();
        let (value, interfaces) = super::parse_configuration(&config)?;
        self.configure(id, port, speed, &input, &interfaces)?;
        Some((id, interfaces, value))
    }

    /// Configure Endpoint for every bulk and interrupt-IN endpoint.
    fn configure(
        &self,
        id: DeviceId,
        port: u8,
        speed: u32,
        input: &DmaBuffer,
        interfaces: &[Interface],
    ) -> Option<()> {
        input.as_mut_slice().fill(0);
        let mut eps = Vec::new();
        let mut add = 1u32;
        let mut max_dci = 1u8;
        for e in interfaces.iter().flat_map(|i| i.endpoints.iter()) {
            let (ty, interval) = match e.kind {
                EndpointKind::BulkIn => (6, 0),
                EndpointKind::BulkOut => (2, 0),
                EndpointKind::InterruptIn => {
                    // xHCI intervals are 2^n x 125 us: HS/SS descriptors
                    // already use exponents, FS/LS give milliseconds.
                    let n = if speed >= 3 {
                        e.interval.clamp(1, 16) as u32 - 1
                    } else {
                        (e.interval.max(1) as u32 * 8).ilog2().clamp(3, 10)
                    };
                    (7, n)
                }
            };
            let dci = 2 * (e.address & 0x0f) + e.kind.is_in() as u8;
            let ring = Ring::new()?;
            let mps = e.max_packet as u32;
            let esit = if e.kind == EndpointKind::InterruptIn { mps } else { 0 };
            // SAFETY: in bounds of the input context.
            unsafe {
                self.ep_ctx(input, dci).write_volatile([
                    interval << 16,
                    3 << 1 | ty << 3 | mps << 16,
                    ring.phys() as u32 | 1,
                    (ring.phys() >> 32) as u32,
                    mps.min(1024) | esit << 16,
                    0,
                    0,
                    0,
                ]);
            }
            add |= 1 << dci;
            max_dci = max_dci.max(dci);
            eps.push(EndpointState { info: *e, dci, ring });
        }
        // SAFETY: in bounds of the input context.
        unsafe {
            input.ptr::<[u32; 8]>(0).write_volatile([0, add, 0, 0, 0, 0, 0, 0]);
            self.slot_ctx(input, true).write_volatile([
                speed << 20 | (max_dci as u32) << 27,
                (port as u32) << 16,
                0,
                0,
                0,
                0,
                0,
                0,
            ]);
        }
        if let Some(d) = self.state.lock().devices.get_mut(&id.slot) {
            d.eps = eps;
        }
        self.command_ok(input.phys(), trb_type(CONFIGURE_ENDPOINT) | (id.slot as u32) << 24)?;
        Some(())
    }

    fn init(dev: &pci::Device) -> Option<Self> {
        dev.enable();
        let cap = Mmio::map(dev.bar(0), 64 * 1024)?;
        let caplen = cap.read32(0) & 0xff;
        let hcs1 = cap.read32(0x04);
        let hcs2 = cap.read32(0x08);
        let hcc1 = cap.read32(0x10);
        let op = caplen as u64;
        let x = Self::bare(cap, op, hcs1, hcc1)?;
        x.bios_handoff(hcc1);
        let rerouted = route_intel_ports(dev);
        // Stop, then reset.
        x.op_write(USBCMD, x.op_read(USBCMD) & !CMD_RUN);
        poll(100, || x.op_read(USBSTS) & STS_HALTED != 0);
        x.op_write(USBCMD, x.op_read(USBCMD) | CMD_RESET);
        if !poll(1000, || {
            x.op_read(USBCMD) & CMD_RESET == 0 && x.op_read(USBSTS) & STS_NOT_READY == 0
        }) {
            log::warn!("xhci: reset timed out");
            return None;
        }
        let slots = hcs1 & 0xff;
        let pages = ((hcs2 >> 27) & 0x1f | ((hcs2 >> 21) & 0x1f) << 5) as usize;
        let dcbaa = DmaBuffer::new(4096)?;
        let mut scratchpad = Vec::new();
        if pages > 0 {
            let list = DmaBuffer::new(pages * 8)?;
            for i in 0..pages {
                let page = DmaBuffer::new(4096)?;
                // SAFETY: in bounds of `list`.
                unsafe { list.ptr::<u64>(i * 8).write_volatile(page.phys()) };
                scratchpad.push(page);
            }
            // SAFETY: entry 0 of the DCBAA points at the scratchpad list.
            unsafe { dcbaa.ptr::<u64>(0).write_volatile(list.phys()) };
            scratchpad.push(list);
        }
        let commands = Ring::new()?;
        let events = DmaBuffer::new(RING_TRBS * 16)?;
        let erst = DmaBuffer::new(16)?;
        // SAFETY: in bounds; one segment covering the whole event ring.
        unsafe {
            erst.ptr::<[u32; 4]>(0).write_volatile([
                events.phys() as u32,
                (events.phys() >> 32) as u32,
                RING_TRBS as u32,
                0,
            ])
        };
        x.op_write(CONFIG, slots);
        x.cap.write64(x.op + DCBAAP, dcbaa.phys());
        x.cap.write64(x.op + CRCR, commands.phys() | 1);
        x.cap.write32(x.rt + ERSTSZ, 1);
        x.cap.write64(x.rt + ERDP, events.phys());
        x.cap.write64(x.rt + ERSTBA, erst.phys());
        *x.state.lock() = State {
            dcbaa,
            _scratchpad: scratchpad,
            commands,
            events,
            _erst: erst,
            ev_deq: 0,
            ev_cycle: 1,
            done: BTreeMap::new(),
            devices: BTreeMap::new(),
        };
        x.op_write(USBCMD, x.op_read(USBCMD) | CMD_RUN);
        if rerouted {
            // Devices just moved over from EHCI: let them reconnect and
            // debounce before the root ports are scanned.
            time::spin_us(PORT_SETTLE_MS * 1000);
        }
        if !poll(100, || x.op_read(USBSTS) & STS_HALTED == 0) {
            log::warn!("xhci: controller did not start");
            return None;
        }
        Some(x)
    }

    /// The register layout, with placeholder rings until `init` fills them.
    fn bare(cap: Mmio, op: u64, hcs1: u32, hcc1: u32) -> Option<Self> {
        let placeholder = State {
            dcbaa: DmaBuffer::new(16)?,
            _scratchpad: Vec::new(),
            commands: Ring::new()?,
            events: DmaBuffer::new(16)?,
            _erst: DmaBuffer::new(16)?,
            ev_deq: 0,
            ev_cycle: 1,
            done: BTreeMap::new(),
            devices: BTreeMap::new(),
        };
        Some(Self {
            cap,
            op,
            rt: (cap.read32(0x18) & !0x1f) as u64,
            db: (cap.read32(0x14) & !0x3) as u64,
            ctx_size: if hcc1 & (1 << 2) != 0 { 64 } else { 32 },
            ports: (hcs1 >> 24) as u8,
            state: IrqSpinLock::new(placeholder),
        })
    }

    /// Takes the controller from firmware (USB Legacy Support capability).
    fn bios_handoff(&self, hcc1: u32) {
        let mut off = ((hcc1 >> 16) as u64) * 4;
        while off != 0 {
            let cap = self.cap.read32(off);
            if cap & 0xff == 1 {
                self.cap.write32(off, cap | 1 << 24);
                if !poll(1000, || self.cap.read32(off) & 1 << 16 == 0) {
                    log::warn!("xhci: firmware kept the controller");
                }
                // Disable SMIs.
                let ctl = self.cap.read32(off + 4);
                self.cap.write32(off + 4, ctl & !0xe01f);
                return;
            }
            let next = (cap >> 8) & 0xff;
            off = if next == 0 { 0 } else { off + next as u64 * 4 };
        }
    }
}

// Intel PCH port routing (xHCI PCI config space). On these chipsets the
// USB ports power up on the companion EHCI controllers until the OS moves
// them, so without this the xHCI sees no devices.
const XUSB2PR: u8 = 0xd0; // USB 2.0 port routing, 1 = xHCI
const XUSB2PRM: u8 = 0xd4; // USB 2.0 ports that may be routed
const USB3_PSSEN: u8 = 0xd8; // USB 3.0 SuperSpeed enable
const USB3PRM: u8 = 0xdc; // USB 3.0 ports that may be enabled
const PORT_SETTLE_MS: u64 = 200;

/// Intel PCH xHCI controllers with EHCI port routing: Panther Point,
/// Lynx Point (and -LP), Wildcat Point (and -LP).
pub(super) fn intel_switchable(vendor: u16, device: u16) -> bool {
    vendor == 0x8086 && matches!(device, 0x1e31 | 0x8c31 | 0x9c31 | 0x8cb1 | 0x9cb1)
}

/// Routes every switchable port to the xHCI, as Linux does in
/// `usb_enable_intel_xhci_ports`. Returns whether the routing changed.
fn route_intel_ports(dev: &pci::Device) -> bool {
    if !intel_switchable(dev.vendor, dev.device) {
        return false;
    }
    let before = (dev.read32(USB3_PSSEN), dev.read32(XUSB2PR));
    dev.write32(USB3_PSSEN, dev.read32(USB3PRM));
    dev.write32(XUSB2PR, dev.read32(XUSB2PRM));
    let after = (dev.read32(USB3_PSSEN), dev.read32(XUSB2PR));
    log::info!(
        "xhci: intel port routing usb3 {:#x} -> {:#x}, usb2 {:#x} -> {:#x}",
        before.0,
        after.0,
        before.1,
        after.1
    );
    before != after
}

/// An enumerated device and what it offers.
pub struct Attached {
    pub id: DeviceId,
    pub port: u8,
    pub interfaces: Vec<Interface>,
}

/// Brings up the first xHCI controller and enumerates its root ports.
pub fn probe() -> Option<(&'static Xhci, Vec<Attached>)> {
    let dev = pci::find(0x0c, 0x03, 0x30).next()?;
    let x: &'static Xhci = alloc::boxed::Box::leak(alloc::boxed::Box::new(Xhci::init(dev)?));
    log::info!(
        "xhci: {:02x}:{:02x}.{}, {} ports, {}-byte contexts",
        dev.bus,
        dev.dev,
        dev.func,
        x.ports,
        x.ctx_size
    );
    let mut found = Vec::new();
    for port in 1..=x.ports {
        let Some(speed) = x.reset_port(port) else { continue };
        match x.enumerate(port, speed) {
            Some((id, interfaces, config)) => {
                let set = Setup {
                    request_type: 0,
                    request: 9,
                    value: config as u16,
                    index: 0,
                    length: 0,
                };
                if x.control(id, set, None).is_err() {
                    log::warn!("xhci: port {port}: set configuration failed");
                    continue;
                }
                for i in &interfaces {
                    log::info!(
                        "xhci: port {port} slot {}: class {:02x}:{:02x}:{:02x}, {} endpoints",
                        id.slot,
                        i.class,
                        i.subclass,
                        i.protocol,
                        i.endpoints.len()
                    );
                }
                found.push(Attached { id, port, interfaces });
            }
            None => log::warn!("xhci: port {port}: enumeration failed"),
        }
    }
    Some((x, found))
}
