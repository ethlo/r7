//! Every fuzz target over its seeds from the compat corpus, the seeds slightly broken, and bytes
//! drawn from a fixed seed: on stable Rust, so CI keeps the targets building and sound between
//! fuzzing runs.

use r7_fuzz::corpus::seeds;

/// xorshift: the same bytes every run
fn noise(count: usize, max_len: usize) -> Vec<Vec<u8>> {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    (0..count)
        .map(|_| {
            let len = (next() as usize) % max_len;
            (0..len).map(|_| next() as u8).collect()
        })
        .collect()
}

/// Each seed with a bit flipped and its tail cut at a few places: near the corpus, where
/// parsers branch. The first byte (the target's selector) is left alone.
fn mutated(seeds: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (i, seed) in seeds.iter().enumerate() {
        if seed.len() < 2 {
            continue;
        }
        for k in 1..=3usize {
            let mut copy = seed.clone();
            let at = 1 + (i * 31 + k * 97) % (copy.len() - 1);
            copy[at] ^= 1 << ((k + i) % 8);
            copy.truncate(copy.len() - (k * i) % (copy.len() - 1));
            out.push(copy);
        }
    }
    out
}

fn run(target: &str, each: impl Fn(&[u8]), noise_count: usize, noise_len: usize) {
    let seeds = seeds(target);
    assert!(!seeds.is_empty(), "no seeds for {target}");
    for input in seeds
        .iter()
        .chain(&mutated(&seeds))
        .chain(&noise(noise_count, noise_len))
    {
        each(input);
    }
}

#[test]
fn config() {
    run("config", r7_fuzz::config, 500, 512);
}

#[test]
fn request() {
    for seed in seeds("request") {
        // Every script is a whole request: answered, though the client shut its side after it
        let answer = r7_fuzz::request(&seed);
        assert!(!answer.is_empty(), "no answer to {:?}", String::from_utf8_lossy(&seed));
    }
    run(
        "request",
        |input| {
            r7_fuzz::request(input);
        },
        100,
        2048,
    );
}

#[test]
fn exchange() {
    run("exchange", r7_fuzz::exchange, 100, 2048);
}

#[test]
fn management() {
    run("management", r7_fuzz::management, 100, 2048);
}

#[test]
fn jwt() {
    run("jwt", r7_fuzz::jwt, 500, 256);
}

#[test]
fn journal() {
    run("journal", r7_fuzz::journal::journal, 500, 512);
}

#[test]
fn paths() {
    run("paths", r7_fuzz::paths, 2000, 128);
}

#[test]
fn regex() {
    run("regex", r7_fuzz::regex, 500, 64);
}

#[test]
fn values() {
    run("values", r7_fuzz::values, 2000, 64);
}
