//! Big buffers come straight from the system and go straight back.
//!
//! A block, its packed form and the compressor's tables are tens to hundreds of MiB
//! each and live for one block. The system allocator on macOS keeps such buffers after
//! they are freed (of any size, for reuse), still counted against the process: packing
//! two blocks at a time held 170 MiB of dead buffers, and a block freed halfway through
//! its own compression never left. So allocations from [`BIG`] up are mapped and
//! unmapped directly, which returns the memory the moment it is freed. Everything
//! smaller goes to the system allocator as usual.

use std::alloc::{GlobalAlloc, Layout, System};

/// Allocations from this size on are mapped directly.
pub const BIG: usize = 1 << 20;

pub struct Alloc;

#[cfg(unix)]
fn direct(l: Layout) -> bool {
    // a mapping is page aligned, which covers every alignment up to 4 KiB
    l.size() >= BIG && l.align() <= 4096
}

#[cfg(not(unix))]
fn direct(_: Layout) -> bool {
    false
}

#[cfg(unix)]
unsafe fn map(size: usize) -> *mut u8 {
    // SAFETY: fresh private anonymous mapping; nothing else refers to it.
    let p = unsafe { libc::mmap(std::ptr::null_mut(), size, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANON, -1, 0) };
    if p == libc::MAP_FAILED { std::ptr::null_mut() } else { p as *mut u8 }
}

#[cfg(unix)]
unsafe fn unmap(p: *mut u8, size: usize) {
    // SAFETY: `p` came from `map(size)` and is not used again.
    unsafe { libc::munmap(p as *mut libc::c_void, size) };
}

#[cfg(not(unix))]
unsafe fn map(_: usize) -> *mut u8 {
    unreachable!()
}

#[cfg(not(unix))]
unsafe fn unmap(_: *mut u8, _: usize) {
    unreachable!()
}

// SAFETY: every block is handed out by exactly one of the two allocators, and `direct`
// (a function of the layout alone) says which one gets it back.
unsafe impl GlobalAlloc for Alloc {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        unsafe { if direct(l) { map(l.size()) } else { System.alloc(l) } }
    }

    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        // a fresh mapping is zero-filled
        unsafe { if direct(l) { map(l.size()) } else { System.alloc_zeroed(l) } }
    }

    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { if direct(l) { unmap(p, l.size()) } else { System.dealloc(p, l) } }
    }

    unsafe fn realloc(&self, p: *mut u8, l: Layout, new_size: usize) -> *mut u8 {
        unsafe {
            let new = Layout::from_size_align_unchecked(new_size, l.align());
            if !direct(l) && !direct(new) {
                return System.realloc(p, l, new_size);
            }
            let q = self.alloc(new);
            if !q.is_null() {
                std::ptr::copy_nonoverlapping(p, q, l.size().min(new_size));
                self.dealloc(p, l);
            }
            q
        }
    }
}
