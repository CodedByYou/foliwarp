//! Compare ordered multi-file loading with sequential decoding on the same inputs.
//! Run with cargo run --release --example woff_timing -- <font files...>
use foliwarp::AssetBundle;
use std::{error::Error, time::Instant};

#[cfg(not(target_arch = "wasm32"))]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> Result<(), Box<dyn Error>> {
    let paths: Vec<_> = std::env::args_os().skip(1).collect();
    if paths.is_empty() {
        return Err("Pass at least one font file".into());
    }
    let sequential = || -> Result<AssetBundle, Box<dyn Error>> {
        let mut assets = AssetBundle::new();
        for path in &paths {
            assets.add_font_file(path)?;
        }
        Ok(assets)
    };
    let reference = sequential()?;
    let mut samples = [Vec::new(), Vec::new()];
    // Alternate order to reduce timing bias. Compare bytes outside the timed region.
    for i in 0..105 {
        for index in [i % 2, 1 - i % 2] {
            let start = Instant::now();
            let loaded = if index == 0 {
                sequential()?
            } else {
                AssetBundle::from_font_files(&paths)?
            };
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            if loaded.fonts != reference.fonts {
                return Err("Decoded font bytes or registration order changed".into());
            }
            if i >= 5 {
                samples[index].push(ms);
            }
        }
    }
    for (name, mut values) in ["Sequential", "Ordered set"].into_iter().zip(samples) {
        values.sort_by(f64::total_cmp);
        println!(
            "{name}    median {:.4} ms    p95 {:.4} ms",
            (values[49] + values[50]) * 0.5,
            values[94]
        );
    }
    Ok(())
}
