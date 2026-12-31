#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| mediasoup_worker::fuzzing::subchannels(data));
