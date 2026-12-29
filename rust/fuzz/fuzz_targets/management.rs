#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    r7_fuzz::management(data);
});
