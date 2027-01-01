//! In-process render timing. Build with `--release` and pass an HTML path,
//! iteration count, then font files.
//!
//! cargo run --release --example speed -- examples/invoice.html 200 Regular.ttf
use foliwarp::{AssetBundle, render};
use std::time::Instant;

fn summarize(mut samples: Vec<f64>) -> (f64, f64, f64) {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p95 = samples[((samples.len() as f64 * 0.95) as usize).min(samples.len() - 1)];
    let mean = samples.iter().sum::<f64>() / samples.len() as f64;
    (samples[samples.len() / 2], p95, mean)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or("Pass an HTML path, iteration count, then font files")?;
    let iters: usize = args.next().ok_or("Missing iteration count")?.parse()?;
    if iters == 0 {
        return Err("iteration count must be positive".into());
    }
    let html = std::fs::read_to_string(path)?;
    let mut assets = AssetBundle::new();
    for font in args {
        assets.add_font_file(font)?;
    }
    for _ in 0..5 {
        drop(render(&html, assets.clone())?);
    }
    let mut samples = Vec::with_capacity(iters);
    let mut pdf_len = 0;
    for _ in 0..iters {
        let started = Instant::now();
        let pdf = render(&html, assets.clone())?;
        samples.push(started.elapsed().as_secs_f64() * 1000.0);
        pdf_len = pdf.len();
    }
    let (median, p95, mean) = summarize(samples);
    println!("iters,median_ms,p95_ms,mean_ms,pdf_bytes");
    println!("{iters},{median:.3},{p95:.3},{mean:.3},{pdf_len}");
    Ok(())
}
