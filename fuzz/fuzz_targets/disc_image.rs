//! DVD and Blu-ray images through both the seekable reader and path API.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| mediaprobe_fuzz::targets::disc(data));
