//! Writes each target's seeds from the compat corpus to `<dir>/<target>/`, the layout
//! `cargo fuzz run <target>` reads (rust/fuzz/corpus by default).

fn main() -> std::io::Result<()> {
    let dir = std::env::args().nth(1).unwrap_or_else(|| "corpus".to_owned());
    for target in r7_fuzz::corpus::TARGETS {
        let into = std::path::Path::new(&dir).join(target);
        std::fs::create_dir_all(&into)?;
        let seeds = r7_fuzz::corpus::seeds(target);
        for (n, seed) in seeds.iter().enumerate() {
            std::fs::write(into.join(format!("compat-{n:04}")), seed)?;
        }
        println!("{target}: {} seeds in {}", seeds.len(), into.display());
    }
    Ok(())
}
