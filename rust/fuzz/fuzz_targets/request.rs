#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let _ = r7_fuzz::request(data);
});
