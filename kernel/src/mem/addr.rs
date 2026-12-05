//! Physical/virtual address newtypes.

use bootinfo::{DIRECT_MAP_BASE, DIRECT_MAP_SIZE};
use core::fmt;

pub const PAGE_SIZE: u64 = 4096;

/// A physical address.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(transparent)]
pub struct PhysAddr(u64);

/// A canonical virtual address.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(transparent)]
pub struct VirtAddr(u64);

impl PhysAddr {
    pub const fn new(addr: u64) -> Self {
        Self(addr)
    }
    pub const fn as_u64(self) -> u64 {
        self.0
    }
    pub const fn align_down(self, align: u64) -> Self {
        Self(self.0 & !(align - 1))
    }
    pub const fn align_up(self, align: u64) -> Self {
        Self((self.0 + align - 1) & !(align - 1))
    }
    pub const fn is_aligned(self, align: u64) -> bool {
        self.0 & (align - 1) == 0
    }
    pub const fn offset(self, by: u64) -> Self {
        Self(self.0 + by)
    }
    /// The direct-map alias of this address.
    ///
    /// Panics if the address is outside the direct map.
    pub fn to_virt(self) -> VirtAddr {
        assert!(self.0 < DIRECT_MAP_SIZE, "phys {:#x} outside the direct map", self.0);
        VirtAddr(DIRECT_MAP_BASE + self.0)
    }
}

impl VirtAddr {
    /// Panics on a non-canonical address.
    pub const fn new(addr: u64) -> Self {
        assert!(Self::is_canonical(addr), "non-canonical virtual address");
        Self(addr)
    }
    pub const fn is_canonical(addr: u64) -> bool {
        let top = addr >> 47;
        top == 0 || top == 0x1ffff
    }
    pub fn from_ptr<T>(ptr: *const T) -> Self {
        Self::new(ptr as u64)
    }
    pub const fn as_u64(self) -> u64 {
        self.0
    }
    pub const fn as_ptr<T>(self) -> *const T {
        self.0 as *const T
    }
    pub const fn as_mut_ptr<T>(self) -> *mut T {
        self.0 as *mut T
    }
    pub const fn align_down(self, align: u64) -> Self {
        Self(self.0 & !(align - 1))
    }
    pub const fn is_aligned(self, align: u64) -> bool {
        self.0 & (align - 1) == 0
    }
    pub const fn offset(self, by: u64) -> Self {
        Self(self.0.wrapping_add(by))
    }
    /// The physical address behind a direct-map virtual address.
    pub fn direct_map_to_phys(self) -> Option<PhysAddr> {
        (self.0 >= DIRECT_MAP_BASE && self.0 < DIRECT_MAP_BASE + DIRECT_MAP_SIZE)
            .then(|| PhysAddr(self.0 - DIRECT_MAP_BASE))
    }
}

impl fmt::Debug for PhysAddr {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "PhysAddr({:#x})", self.0)
    }
}
impl fmt::Debug for VirtAddr {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "VirtAddr({:#x})", self.0)
    }
}
impl fmt::LowerHex for PhysAddr {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::LowerHex::fmt(&self.0, f)
    }
}
impl fmt::LowerHex for VirtAddr {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::LowerHex::fmt(&self.0, f)
    }
}

/// A 4 KiB-aligned physical page frame.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
#[repr(transparent)]
pub struct Frame(PhysAddr);

impl Frame {
    /// Panics if `addr` is not page aligned.
    pub fn new(addr: PhysAddr) -> Self {
        assert!(addr.is_aligned(PAGE_SIZE), "unaligned frame {addr:?}");
        Self(addr)
    }
    pub const fn containing(addr: PhysAddr) -> Self {
        Self(addr.align_down(PAGE_SIZE))
    }
    pub const fn from_index(index: u64) -> Self {
        Self(PhysAddr::new(index * PAGE_SIZE))
    }
    pub const fn addr(self) -> PhysAddr {
        self.0
    }
    pub const fn index(self) -> u64 {
        self.0.as_u64() / PAGE_SIZE
    }
    /// Direct-map pointer to the frame's contents.
    pub fn as_mut_ptr<T>(self) -> *mut T {
        self.0.to_virt().as_mut_ptr()
    }
}

/// A 4 KiB-aligned virtual page.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
#[repr(transparent)]
pub struct Page(VirtAddr);

impl Page {
    /// Panics if `addr` is not page aligned.
    pub fn new(addr: VirtAddr) -> Self {
        assert!(addr.is_aligned(PAGE_SIZE), "unaligned page {addr:?}");
        Self(addr)
    }
    pub const fn containing(addr: VirtAddr) -> Self {
        Self(addr.align_down(PAGE_SIZE))
    }
    pub const fn addr(self) -> VirtAddr {
        self.0
    }
    pub fn next(self) -> Self {
        Self(self.0.offset(PAGE_SIZE))
    }
    pub fn is_user(self) -> bool {
        self.0.as_u64() < 0x0000_8000_0000_0000
    }
}
