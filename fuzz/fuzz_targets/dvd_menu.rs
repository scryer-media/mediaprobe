//! Fuzz target: a DVD's menus, through the folder API.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| mediaprobe_fuzz::targets::dvd_menu(data));
