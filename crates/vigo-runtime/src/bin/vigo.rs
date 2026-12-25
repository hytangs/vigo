use mimalloc::MiMalloc;
use std::alloc::{GlobalAlloc, Layout};

/// Responses are trees of small JSON values; mimalloc allocates and frees
/// them faster than the platform allocators. It also packs larger blocks
/// several to a 4 MiB page and keeps the whole page while one of them lives,
/// so what preparing a City frees would stay charged to the engine. While it
/// prepares one, blocks from `LARGE` on therefore get a mapping of their own,
/// which goes back to the system the moment they are freed. A search uses its
/// large blocks again and again, and a new mapping each time costs more than
/// the search.
struct Allocator;

const LARGE: usize = 128 * 1024;

/// mimalloc maps a block by itself once its alignment exceeds 64 KiB.
fn placed(layout: Layout, size: usize) -> Layout {
    if size < LARGE || !vigo_routing_kernel::preparing() {
        return layout;
    }
    layout.align_to(LARGE).unwrap_or(layout)
}

// SAFETY: every call goes to mimalloc, with the caller's layout or the same
// one at a stricter alignment. mimalloc finds a block by its address, so it
// frees and resizes one whatever alignment it was asked for.
unsafe impl GlobalAlloc for Allocator {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { MiMalloc.alloc(placed(layout, layout.size())) }
    }
    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        unsafe { MiMalloc.alloc_zeroed(placed(layout, layout.size())) }
    }
    #[inline]
    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        unsafe { MiMalloc.dealloc(block, layout) }
    }
    #[inline]
    unsafe fn realloc(&self, block: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        unsafe { MiMalloc.realloc(block, placed(layout, size), size) }
    }
}

#[global_allocator]
static ALLOCATOR: Allocator = Allocator;

fn main() {
    std::process::exit(vigo_routing_kernel::standalone::main());
}
