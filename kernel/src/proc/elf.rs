//! ELF64 loader for static `ET_EXEC` user programs (the reference userland
//! links at 0x400000 with `ld -Ttext=0x400000`).

use super::USER_STACK_BASE;
use crate::mem::addr::{PAGE_SIZE, Page, VirtAddr};
use crate::mem::pmm;
use crate::mem::vmm::{AddressSpace, PageFlags};
use crate::syscall::Errno;

const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;
const PF_W: u32 = 2;

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

struct Segment {
    vaddr: u64,
    memsz: u64,
    offset: u64,
    filesz: u64,
    flags: u32,
}

fn segments(image: &[u8]) -> Result<(u64, alloc::vec::Vec<Segment>), Errno> {
    let bad = Err(Errno::ENOEXEC);
    if image.len() < 64 || &image[..4] != b"\x7fELF" || image[4] != 2 || image[5] != 1 {
        return bad;
    }
    if u16_at(image, 16) != 2 || u16_at(image, 18) != 0x3e {
        return bad; // ET_EXEC, x86_64
    }
    let entry = u64_at(image, 24);
    let phoff = u64_at(image, 32) as usize;
    let phentsize = u16_at(image, 54) as usize;
    let phnum = u16_at(image, 56) as usize;
    if phentsize < 56 || phoff.checked_add(phentsize * phnum).is_none_or(|e| e > image.len()) {
        return bad;
    }
    let mut out = alloc::vec::Vec::new();
    for i in 0..phnum {
        let ph = &image[phoff + i * phentsize..];
        if u32_at(ph, 0) != PT_LOAD {
            continue;
        }
        let s = Segment {
            flags: u32_at(ph, 4),
            offset: u64_at(ph, 8),
            vaddr: u64_at(ph, 16),
            filesz: u64_at(ph, 32),
            memsz: u64_at(ph, 40),
        };
        let file_ok = s.offset.checked_add(s.filesz).is_some_and(|e| e <= image.len() as u64);
        let mem_ok = s.vaddr >= PAGE_SIZE
            && s.vaddr.checked_add(s.memsz).is_some_and(|e| e <= USER_STACK_BASE);
        if !file_ok || !mem_ok || s.filesz > s.memsz {
            return bad;
        }
        out.push(s);
    }
    if out.is_empty()
        || !out.iter().any(|s| s.flags & PF_X != 0 && (s.vaddr..s.vaddr + s.memsz).contains(&entry))
    {
        return bad;
    }
    Ok((entry, out))
}

/// Maps every `PT_LOAD` segment of `image` into `space` and returns the
/// entry point. Segments sharing a page get the union of their permissions.
pub fn load(space: &mut AddressSpace, image: &[u8]) -> Result<u64, Errno> {
    let (entry, segs) = segments(image)?;
    for s in &segs {
        let mut flags = PageFlags::USER;
        if s.flags & PF_W != 0 {
            flags |= PageFlags::WRITABLE;
        }
        if s.flags & PF_X == 0 {
            flags |= PageFlags::NO_EXECUTE;
        }
        let start = s.vaddr & !(PAGE_SIZE - 1);
        let end = (s.vaddr + s.memsz).div_ceil(PAGE_SIZE) * PAGE_SIZE;
        for va in (start..end).step_by(PAGE_SIZE as usize) {
            let page = Page::new(VirtAddr::new(va));
            match space.translate(page.addr()) {
                Some((_, old)) => {
                    let mut merged = (old | flags) & !PageFlags::NO_EXECUTE;
                    if old.contains(PageFlags::NO_EXECUTE) && flags.contains(PageFlags::NO_EXECUTE)
                    {
                        merged |= PageFlags::NO_EXECUTE;
                    }
                    space.protect(page, merged).map_err(|_| Errno::ENOMEM)?;
                }
                None => {
                    let frame = pmm::alloc_zeroed().ok_or(Errno::ENOMEM)?;
                    if space.map(page, frame, flags).is_err() {
                        pmm::free(frame);
                        return Err(Errno::ENOMEM);
                    }
                }
            }
        }
        let data = &image[s.offset as usize..(s.offset + s.filesz) as usize];
        write(space, s.vaddr, data);
    }
    Ok(entry)
}

/// Copies `bytes` into the (already mapped) user pages of `space` through
/// the direct map, without switching address spaces.
pub fn write(space: &AddressSpace, mut va: u64, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        let n = ((PAGE_SIZE - va % PAGE_SIZE) as usize).min(bytes.len());
        let (pa, _) = space.translate(VirtAddr::new(va)).expect("elf: write to unmapped page");
        let dst: *mut u8 = pa.to_virt().as_mut_ptr();
        // SAFETY: `pa` is a frame owned by `space`, reached via the direct map.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, n) };
        va += n as u64;
        bytes = &bytes[n..];
    }
}

fn rejects_garbage() {
    let mut space = crate::mem::vmm::with_kernel(|k| AddressSpace::new_user(k)).unwrap();
    crate::check_eq!(load(&mut space, b"not an elf at all"), Err(Errno::ENOEXEC));
    let mut hdr = [0u8; 64];
    hdr[..4].copy_from_slice(b"\x7fELF");
    hdr[4] = 2;
    hdr[5] = 1;
    hdr[16] = 3; // ET_DYN
    hdr[18] = 0x3e;
    crate::check_eq!(load(&mut space, &hdr), Err(Errno::ENOEXEC));
    space.destroy_user();
}
crate::ktest!("elf", rejects_garbage);
