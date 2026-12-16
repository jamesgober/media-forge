//! AV1 decodes give back everything they allocate. rav1d 1.1's
//! `dav1d_picture_unref` leaves an allocation behind in the picture it
//! resets (48 bytes a picture), which the decoder adapter frees; this test
//! counts live heap bytes across many decodes, in a binary of its own so
//! no other test allocates beside it.
#![cfg(feature = "avif")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};

use media_forge::Limits;
use media_forge::codec::avif;
use media_forge::frame::{Frame, Layout as PixelLayout};

struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);

// SAFETY: every call is passed to the system allocator unchanged; only the
// count of live bytes is kept beside it.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        // SAFETY: the caller's contract is passed on.
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            LIVE.fetch_add(l.size() as isize, Ordering::Relaxed);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        // SAFETY: as above.
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            LIVE.fetch_add(l.size() as isize, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: as above.
        unsafe { System.dealloc(p, l) };
        LIVE.fetch_sub(l.size() as isize, Ordering::Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        // SAFETY: as above.
        let q = unsafe { System.realloc(p, l, n) };
        if !q.is_null() {
            LIVE.fetch_add(n as isize - l.size() as isize, Ordering::Relaxed);
        }
        q
    }
}

#[global_allocator]
static HEAP: Counting = Counting;

#[test]
fn test_av1_decodes_free_what_they_allocate() {
    let mut d = Vec::new();
    for i in 0..(64u32 * 48) {
        d.extend_from_slice(&[(i * 7) as u8, (i / 5) as u8, (i % 251) as u8]);
    }
    let frame = Frame::from_vec(64, 48, PixelLayout::Rgb, d).expect("frame");
    let bytes = avif::encode(&frame, &avif::EncodeOptions::default()).expect("encode");
    let limits = Limits::default();
    // The first decode may set up what lives for the whole process.
    drop(avif::decode(&bytes, &limits).expect("decode"));
    let before = LIVE.load(Ordering::SeqCst);
    for _ in 0..50 {
        drop(avif::decode(&bytes, &limits).expect("decode"));
    }
    let grown = LIVE.load(Ordering::SeqCst) - before;
    assert!(grown <= 0, "{grown} bytes still held after 50 decodes");
}
