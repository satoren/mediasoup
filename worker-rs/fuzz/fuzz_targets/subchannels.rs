#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| misosoup_worker::fuzzing::subchannels(data));
