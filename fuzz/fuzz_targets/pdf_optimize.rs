#![no_main]
// Arbitrary bytes into the PDF reader and writer: a smaller file, the input untouched or a clean error,
// never a panic. The library's guard turns a panic into Error::Internal, which is the bug this target
// hunts, so that result fails the run too. So does a failed self-check: the input comes back whole, but the
// output made from it did not read back as the same document.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let opt = gpress::Options::default().effort(0).max_input(1 << 22).max_stream(1 << 22).threads(1);
    // Lossless, with the lossy image step at its strongest level, and with every floor asked lower, the few-colours
    // step (off by default) and a value for each rule taken from the input's last bytes: 0 leaves the default, any other byte is a point of the
    // rule's range, 1 its lowest value and 255 its highest.
    // The rules count at the engine level the input's length picks, one of the three the public efforts mean (its first
    // byte is the same in every PDF).
    let level = [0, 20, 100][data.len() % 3];
    let mut ruled = opt.clone().engine_effort(Some(level));
    ruled = ruled.lossy(Some(gpress::Lossy { photo_ppi: 1, art_ppi: 1, ..gpress::Lossy::level(3) })).palette(true);
    for ((name, _, lowest, highest), &b) in gpress::Options::rules().iter().zip(data.iter().rev()) {
        if b > 0 {
            let value = lowest + ((highest - lowest) as u128 * (b as u128 - 1) / 254) as u64;
            ruled.set_rule(name, value).expect("a value of the rule's range");
        }
    }
    for opt in [opt.clone(), opt.lossy(Some(gpress::Lossy::level(3))), ruled] {
        match gpress::optimize(data, &opt) {
            Ok(r) => {
                if let gpress::Outcome::Untouched(why) = r.outcome {
                    assert_eq!(r.data, data);
                    assert!(!why.starts_with("self-check"), "{why}");
                }
            }
            Err(gpress::Error::Internal(why)) => panic!("a panic reached the guard: {why}"),
            Err(_) => {}
        }
    }
});
