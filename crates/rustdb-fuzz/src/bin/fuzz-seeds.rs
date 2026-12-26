//! Writes the seeds of every target to folders, for libFuzzer:
//! `cargo run -p rustdb-fuzz --bin fuzz-seeds -- fuzz/seeds`.

use std::path::Path;

fn main() -> std::io::Result<()> {
    let folder = std::env::args().nth(1).unwrap_or("fuzz/seeds".into());
    for (name, _) in rustdb_fuzz::TARGETS {
        let folder = Path::new(&folder).join(name);
        std::fs::create_dir_all(&folder)?;
        for (n, seed) in rustdb_fuzz::seeds(name).iter().enumerate() {
            std::fs::write(folder.join(format!("{n:02}")), seed)?;
        }
    }
    Ok(())
}
