//! Fuzz target: a DVD or Blu-ray disc stored as a folder, through the folder API.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| mediaprobe_fuzz::targets::disc_folder(data));
