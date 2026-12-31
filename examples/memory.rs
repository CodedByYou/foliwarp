//! Isolated Rust allocation probe. Use one process per sample.
//! cargo run --release --example memory -- 100 ./Regular.ttf
//! A path to an HTML document can replace the page count.
//! Use --table ROWS COLS or --indented-table ROWS COLS to compare dense tables.
use foliwarp::{AssetBundle, render};
use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

#[cfg(not(target_arch = "wasm32"))]
use mimalloc::MiMalloc as Backend;
#[cfg(target_arch = "wasm32")]
use std::alloc::System as Backend;

#[global_allocator]
static ALLOC: Meter = Meter;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);

struct Meter;
fn record(ptr: *mut u8, old: usize, new: usize) -> *mut u8 {
    if !ptr.is_null() {
        CALLS.fetch_add(1, Relaxed);
        if new > old {
            let growth = new - old;
            PEAK.fetch_max(LIVE.fetch_add(growth, Relaxed) + growth, Relaxed);
        } else {
            LIVE.fetch_sub(old - new, Relaxed);
        }
    }
    ptr
}

// SAFETY: Forward the original pointers, sizes and layouts to the same
// allocator. Accounting uses only atomics and never allocates recursively.
unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(unsafe { Backend.alloc(layout) }, 0, layout.size())
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(unsafe { Backend.alloc_zeroed(layout) }, 0, layout.size())
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        unsafe { Backend.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(
            unsafe { Backend.realloc(ptr, layout, size) },
            layout.size(),
            size,
        )
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::fmt::Write;
    let mut args = std::env::args().skip(1);
    let input = args
        .next()
        .ok_or("Pass a page count or an HTML path, then font files")?;
    let html = if matches!(input.as_str(), "--table" | "--indented-table") {
        let rows = args.next().ok_or("Missing row count")?.parse::<usize>()?;
        let cols = args
            .next()
            .ok_or("Missing column count")?
            .parse::<usize>()?;
        if !(1..=10000).contains(&rows) || !(1..=32).contains(&cols) {
            return Err("Expected 1 to 10000 rows and 1 to 32 columns".into());
        }
        let indent = input == "--indented-table";
        let mut s = String::from(
            "<!doctype html><style>@page{size:A4;margin:10mm}body{font:14px Arial}table{border-collapse:collapse;width:100%}td,th{padding:3px;border:1px solid}</style><table><thead><tr>",
        );
        for _ in 0..cols {
            s.push_str("<th>Top</th>");
        }
        s.push_str("</tr></thead><tbody>");
        for i in 0..rows {
            if indent && i > 0 {
                s.push_str("\n  ");
            }
            s.push_str("<tr>");
            for j in 0..cols {
                if indent && j > 0 {
                    s.push_str("\n    ");
                }
                write!(s, "<td>{}</td>", i + j)?;
            }
            s.push_str("</tr>");
        }
        s.push_str("</tbody></table>");
        s
    } else if let Ok(n) = input.parse::<usize>() {
        if !(1..=10000).contains(&n) {
            return Err("Expected 1 to 10000 pages".into());
        }
        let mut s = String::from(
            "<!doctype html><style>@page{size:A4;margin:12mm}section+section{break-before:page}body{font:14px Arial}</style>",
        );
        for i in 0..n {
            write!(
                s,
                "<section><b>Record {i}</b><p>The quick brown fox jumps over the lazy dog. {i}</p></section>"
            )?;
        }
        s
    } else {
        std::fs::read_to_string(input)?
    };
    let mut assets = AssetBundle::new();
    for font in args {
        assets.add_font_file(font)?;
    }
    drop(render("<p>Warm up</p>", assets.clone())?);
    let start = LIVE.load(Relaxed);
    PEAK.store(start, Relaxed);
    CALLS.store(0, Relaxed);
    let pdf = render(&html, assets.clone())?;
    let peak = PEAK.load(Relaxed);
    let calls = CALLS.load(Relaxed);
    let size = pdf.len();
    let capacity = pdf.capacity();
    drop(pdf);
    let after = LIVE.load(Relaxed);
    println!("start_bytes,peak_bytes,alloc_or_realloc,pdf_bytes,pdf_capacity,after_drop_bytes");
    println!("{start},{peak},{calls},{size},{capacity},{after}");
    Ok(())
}
