//! Run in a dedicated integration-test process so the allocator counts only this job.
use foliwarp::{AssetBundle, Engine};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

// Valid sfnt with trailing padding. An unusual size isolates full font copies
// from subset allocations without relying on any platform's installed fonts.
const FONT_LEN: usize = 773_239;
static COPIES: AtomicUsize = AtomicUsize::new(0);
struct CountFontCopies;

#[global_allocator]
static ALLOCATOR: CountFontCopies = CountFontCopies;

unsafe impl GlobalAlloc for CountFontCopies {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() == FONT_LEN {
            COPIES.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[test]
fn streamed_rows_borrow_the_registered_font() {
    let mut font = include_bytes!("support/pairs.ttf").to_vec();
    font.resize(FONT_LEN, 0);
    let mut assets = AssetBundle::new();
    assets.add_font_bytes(font).unwrap();
    let engine = Engine::builder().assets(assets).tagged(false).build();
    // An empty header exercises the first replay before the face cache is warm.
    let html = format!(
        "<!doctype html><style>@page{{size:A4;margin:16mm}}body{{margin:0;font:13px/1.4 PairTest}}table{{border-collapse:collapse;width:100%}}td,th{{padding:3px;border-bottom:1px solid #abc}}</style>\
         <table style='table-layout:fixed'><thead><tr><th></th><th></th><th></th><th></th></tr></thead><tbody>{}</tbody></table>",
        (0..512)
            .map(|i| format!(
                "<tr><td>{i}</td><td>Test {}</td><td>{}</td><td>{i}.00</td></tr>",
                i % 13,
                i % 21
            ))
            .collect::<String>()
    );
    COPIES.store(0, Ordering::Relaxed);
    let pdf = engine.render(&html).unwrap();
    assert!(pdf.starts_with(b"%PDF-"));
    assert_eq!(COPIES.load(Ordering::Relaxed), 0);
}
