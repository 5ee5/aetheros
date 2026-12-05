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
