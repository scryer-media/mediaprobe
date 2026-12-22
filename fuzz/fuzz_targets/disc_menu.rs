//! Fuzz target: a Blu-ray disc's HDMV menu, through the folder API.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| mediaprobe_fuzz::targets::disc_menu(data));
