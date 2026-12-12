//! The resize kernels (D-047) must give the same bits as the plain loops
//! for any input. The harness is `media_forge::testdata::simd::fuzz_simd`:
//! the first byte picks a kernel or a whole resize, the rest its input.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    media_forge::testdata::simd::fuzz_simd(data);
});
