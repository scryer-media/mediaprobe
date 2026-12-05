//! Fuzz target: the MP4 packet readers, pull and push, on raw bytes.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| mediaprobe_fuzz::targets::packets_mp4(data));
