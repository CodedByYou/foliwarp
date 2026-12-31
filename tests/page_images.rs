//! Page images come from the same instructions as the PDF.
use base64::{Engine, engine::general_purpose::STANDARD};
use foliwarp::{AssetBundle, RenderOptions, raster::{Options, Pixels}, render_image, render_images};
use std::{alloc::{GlobalAlloc, Layout, System}, io::Read};

/// Refuses 2 GB and more, as a busy server does. Rust then ends the process, so
/// a wrong resolution has to be found before memory is taken for it.
struct Tight;

unsafe impl GlobalAlloc for Tight {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() >> 31 > 0 { std::ptr::null_mut() } else { unsafe { System.alloc(layout) } }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) { unsafe { System.dealloc(at, layout) } }
}

#[global_allocator]
static MEMORY: Tight = Tight;

struct Picture { width: usize, rgb: Vec<[u8; 3]>, png: Vec<u8> }

impl Picture {
    fn at(&self, x: usize, y: usize) -> [u8; 3] { self.rgb[y * self.width + x] }
    fn height(&self) -> usize { self.rgb.len() / self.width }
    /// Columns and rows that are not white.
    fn ink(&self) -> Vec<(usize, usize)> {
        (0..self.rgb.len()).filter(|&i| self.rgb[i] != [255; 3]).map(|i| (i % self.width, i / self.width)).collect()
    }
    fn url(&self) -> String { format!("data:image/png;base64,{}", STANDARD.encode(&self.png)) }
}

fn pages(html: &str, dpi: f32) -> Vec<Picture> {
    let mut assets = AssetBundle::new();
    assets.add_font_bytes(include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec()).unwrap();
    let mut out = Vec::new();
    render_images(html, assets, RenderOptions::default(), &Options { dpi }, |index, page| {
        assert_eq!(index, out.len());
        let rgb = page.rows().flat_map(|row| row.chunks_exact(4)).map(|p| {
            assert_eq!(p[3], 255);
            if page.bgr { [p[2], p[1], p[0]] } else { [p[0], p[1], p[2]] }
        }).collect();
        out.push(Picture { width: page.width, rgb, png: page.png()? });
        Ok(())
    }).unwrap();
    out
}

/// Read a PNG file without any code of the engine.
fn open(png: Vec<u8>) -> Picture {
    let number = |i: usize| u32::from_be_bytes(png[i..i + 4].try_into().unwrap()) as usize;
    let (width, height, kind) = (number(16), number(20), png[25]);
    let (mut at, mut packed, mut palette) = (8, Vec::new(), &[][..]);
    while at < png.len() {
        let body = &png[at + 8..at + 8 + number(at)];
        match &png[at + 4..at + 8] { b"IDAT" => packed.extend_from_slice(body), b"PLTE" => palette = body, _ => () }
        at += body.len() + 12;
    }
    let mut rows = Vec::new();
    flate2::read::ZlibDecoder::new(&packed[..]).read_to_end(&mut rows).unwrap();
    let size = if kind == 2 { 3 } else { 1 };
    assert_eq!(rows.len(), (width * size + 1) * height);
    let mut above = vec![0u8; width * size];
    let mut rgb = Vec::with_capacity(width * height);
    for row in rows.chunks_exact(width * size + 1) {
        for (a, b) in above.iter_mut().zip(&row[1..]) { *a = if row[0] == 2 { a.wrapping_add(*b) } else { *b } }
        rgb.extend(above.chunks_exact(size).map(|p| match kind {
            0 => [p[0]; 3],
            2 => [p[0], p[1], p[2]],
            _ => palette[usize::from(p[0]) * 3..][..3].try_into().unwrap(),
        }));
    }
    Picture { width, rgb, png }
}

fn whole(html: &str, dpi: f32) -> Picture {
    let mut assets = AssetBundle::new();
    assets.add_font_bytes(include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec()).unwrap();
    open(render_image(html, assets, RenderOptions::default(), &Options { dpi }).unwrap())
}

/// A page of 200 by 100 pixels.
fn draw(body: &str) -> Picture {
    let mut list = pages(&format!(
        "<!doctype html><style>@page{{size:200px 100px;margin:0}}body{{margin:0;font:20px Bullet}}div{{position:absolute}}svg{{display:block}}</style>{body}"
    ), 96.);
    assert_eq!(list.len(), 1);
    list.remove(0)
}

fn svg(body: &str) -> Picture { draw(&format!("<svg width=200 height=100 viewBox='0 0 200 100'>{body}</svg>")) }

#[track_caller]
fn near(found: [u8; 3], wanted: [u8; 3], slack: u8) {
    assert!(found.iter().zip(wanted).all(|(a, b)| a.abs_diff(b) <= slack), "found {found:?}, wanted {wanted:?}");
}

const RED: [u8; 3] = [255, 0, 0];
const BLUE: [u8; 3] = [0, 0, 255];
const WHITE: [u8; 3] = [255; 3];

#[test]
fn boxes_cover_whole_pixels_at_every_resolution() {
    let html = "<!doctype html><style>@page{size:201px 100px;margin:0}body{margin:0}div{margin:10.3px;width:50.4px;height:20px;background:#a31}</style><div></div>";
    for dpi in [72., 96., 144., 300.] {
        let page = &pages(html, dpi)[0];
        let edge = |px: f32| (px * dpi / 96. - 0.001).ceil() as usize;
        assert_eq!((page.width, page.height()), (edge(201.), edge(100.)));
        assert!(page.rgb.iter().all(|p| [WHITE, [170, 51, 17]].contains(p)), "blurred edge at {dpi} dpi");
        let ink = page.ink().len() as f32 / (dpi / 96.).powi(2);
        assert!((ink - 50.4 * 20.).abs() < 90., "{ink} at {dpi} dpi");
    }
}

#[test]
fn letters_keep_their_place_spacing_and_color() {
    let page = |style: &str| draw(&format!("<div style='left:20px;top:10px;font-size:40px;{style}'>••</div>"));
    let (plain, wide) = (page("color:#00f"), page("color:#00f;letter-spacing:30px"));
    let columns = |p: &Picture| {
        let mut list: Vec<usize> = p.ink().iter().map(|i| i.0).collect();
        list.sort();
        (list[0], list[list.len() - 1])
    };
    let (first, last) = columns(&plain);
    assert!(first >= 20 && last > first);
    assert_eq!(columns(&wide), (first, last + 30));
    assert!(plain.rgb.contains(&BLUE));
    assert!(plain.rgb.iter().all(|[r, g, b]| r == g && *b == 255));
    let half = page("color:rgba(0,0,0,.5)");
    near(*half.rgb.iter().min().unwrap(), [127; 3], 1);
    // An empty letter shape and a page without any ink.
    assert!(draw("<div>&nbsp;</div>").ink().is_empty());
}

#[test]
fn opacity_applies_to_a_group_once() {
    let page = draw("<div style='width:60px;height:60px;background:#000;opacity:.5'><div style='left:10px;top:10px;width:20px;height:20px;background:#fff'></div></div><div style='left:100px;width:60px;height:60px;background:rgba(255,0,0,.5)'></div>");
    near(page.at(5, 5), [127; 3], 1);
    assert_eq!(page.at(20, 20), WHITE);
    near(page.at(110, 10), [255, 127, 127], 1);
}

#[test]
fn gradients_run_and_repeat() {
    let page = draw("<div style='width:100px;height:40px;background:linear-gradient(90deg,#f00,#00f)'></div><div style='left:100px;width:100px;height:40px;background:conic-gradient(#f00 25%,#00f 0 50%,#0f0 0 75%,#000 0)'></div><div style='top:50px;width:200px;height:40px;background:repeating-linear-gradient(90deg,#f00 0 10px,#00f 0 20px)'></div>");
    near(page.at(0, 20), RED, 4);
    near(page.at(50, 20), [127, 0, 127], 4);
    near(page.at(99, 20), BLUE, 4);
    for (x, y, color) in [(170, 10, RED), (170, 30, BLUE), (130, 30, [0, 255, 0]), (130, 10, [0; 3])] {
        assert_eq!(page.at(x, y), color);
    }
    for x in 0..20 {
        assert_eq!(page.at(x * 10 + 5, 70), if x % 2 == 0 { RED } else { BLUE });
    }
}

#[test]
fn equal_boxes_with_repeating_backgrounds_look_equal() {
    let cell = |x: u32| format!("<div style='left:{x}px;top:10px;width:40px;height:40px;border:1px solid #000;background:linear-gradient(90deg,#f00,#00f)'></div>");
    let page = draw(&[cell(0), cell(50), cell(100)].concat());
    for y in 10..52 {
        for x in 0..42 {
            assert_eq!(page.at(x, y), page.at(x + 50, y));
            assert_eq!(page.at(x, y), page.at(x + 100, y));
        }
    }
    assert_ne!(page.at(2, 30), page.at(38, 30));
}

#[test]
fn soft_shadows_fade_out() {
    let page = draw("<div style='left:60px;top:30px;width:60px;height:30px;background:#fff;box-shadow:0 0 12px #000'></div>");
    let row: Vec<u8> = (40..60).map(|x| page.at(x, 45)[0]).collect();
    assert!(row.windows(2).all(|w| w[0] >= w[1]) && row[0] > 250 && row[19] < 170, "{row:?}");
    assert_eq!(page.at(90, 45), WHITE);
}

#[test]
fn vector_drawings_use_dashes_clips_masks_and_blending() {
    let dash = svg("<path d='M0 20H200' stroke='#f00' stroke-width=10 stroke-dasharray='10 20'/>");
    for x in 0..200 { assert_eq!(dash.at(x, 20), if x % 30 < 10 { RED } else { WHITE }, "{x}") }

    let clip = svg("<clipPath id=c><circle cx=50 cy=50 r=30 /></clipPath><rect width=100 height=100 fill=#f00 clip-path=url(#c) />");
    assert_eq!((clip.at(50, 50), clip.at(25, 25)), (RED, WHITE));

    let mask = svg("<mask id=m><rect width=50 height=100 fill=#fff /><rect x=50 width=50 height=100 fill=#808080 /></mask><mask id=a style='mask-type:alpha'><rect width=200 height=100 fill-opacity=.25 /></mask><rect width=150 height=50 fill=#f00 mask=url(#m) /><rect y=50 width=150 height=50 fill=#f00 mask=url(#a) />");
    assert_eq!((mask.at(20, 20), mask.at(120, 20)), (RED, WHITE));
    near(mask.at(70, 20), [255, 127, 127], 1);
    near(mask.at(70, 70), [255, 191, 191], 1);

    let blend = svg("<rect width=100 height=100 fill=#f80 /><rect x=50 width=100 height=100 fill=#08f style='mix-blend-mode:multiply'/>");
    near(blend.at(75, 50), [0, 72, 0], 1);
    assert_eq!(blend.at(120, 50), [0, 136, 255]);
}

#[test]
fn patterns_fill_shapes_letters_and_lines() {
    let cell = "<pattern id=p width=10 height=10 patternUnits=userSpaceOnUse><rect width=5 height=10 fill=#f00 /><rect x=5 width=5 height=10 fill=#00f /></pattern>";
    let page = svg(&format!("{cell}<rect width=100 height=40 fill=url(#p) /><path d='M0 60H100' stroke=url(#p) stroke-width=10 /><text x=110 y=80 font-size=80 fill=url(#p)>•</text>"));
    for x in 0..100 {
        let color = if x % 10 < 5 { RED } else { BLUE };
        assert_eq!((page.at(x, 20), page.at(x, 60)), (color, color), "{x}");
    }
    let letter: Vec<_> = page.ink().into_iter().filter(|i| i.0 >= 105).collect();
    assert!(letter.iter().any(|&(x, y)| page.at(x, y) == RED) && letter.iter().any(|&(x, y)| page.at(x, y) == BLUE));
    assert!(letter.len() < 90 * 95, "the pattern left the letter");

    // A turned pattern has no seams between its cells.
    let turned = svg("<pattern id=p width=7 height=7 patternUnits=userSpaceOnUse patternTransform='rotate(31)'><rect width=7 height=7 fill=#f00 /></pattern><rect width=200 height=100 fill=url(#p) />");
    assert!(turned.rgb.iter().all(|p| *p == RED));
}

/// Pages turned into PNG files serve as pictures on other pages.
#[test]
fn png_files_hold_exactly_the_page() {
    let gray = draw("<div style='width:80px;height:50px;background:#777'></div>");
    let few = draw("<div style='width:80px;height:50px;background:#f00'></div><div style='left:120px;width:80px;height:100px;background:#08f'></div>");
    let many = draw("<div style='width:200px;height:90px;background:linear-gradient(70deg,#f00,#0a4,#00f)'></div>");
    // The kind of color follows the length, name and size in the first chunk.
    assert_eq!([&gray, &few, &many].map(|p| p.png[25]), [0, 3, 2]);
    for page in [&gray, &few, &many] {
        let again = draw(&format!("<img src=\"{}\" style='display:block'>", page.url()));
        assert!(again.rgb == page.rgb);
        assert!(again.png == page.png);
    }
}

/// 11 inches at 300 pixels to the inch are 3300 pixels, not one more. A4 is 594.96 points wide, as in Chrome's PDFs.
#[test]
fn pages_have_their_exact_size() {
    for (size, dpi, wanted) in [("8.5in 11in", 300., (2550, 3300)), ("8.5in 11in", 96., (816, 1056)), ("A4", 300., (2479, 3508)), ("A4", 96., (794, 1123))] {
        let page = &pages(&format!("<!doctype html><style>@page{{size:{size}}}</style>"), dpi)[0];
        assert_eq!((page.width, page.height()), wanted, "{size} at {dpi}");
    }
}

/// Sizes and contents that reports do not have, and compression must get right.
#[test]
fn png_files_hold_any_pixels() {
    let mut seed = 7u32;
    let mut random = |n: usize| { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); (seed >> 8) as usize % n };
    for (width, height) in [(1, 1), (1, 9), (2, 3), (4, 700), (255, 259), (300, 40), (11_000, 5), (33_000, 6)] {
        for (colors, run, repeat) in [(1, 1, 0), (2, 1, 1), (250, 9, 1), (256, 1, 0), (257, 1, 0), (90_000, 300, 2), (90_000, 1, 1)] {
            for gray in [false, true] {
                let mut rgb: Vec<[u8; 3]> = Vec::new();
                while rgb.len() < width * height {
                    if rgb.len() >= width && rgb.len() % width == 0 && random(3) < repeat {
                        rgb.extend_from_within(rgb.len() - width..);
                        continue;
                    }
                    let value = (random(colors) as u32).wrapping_mul(0x9e37_79b1).to_be_bytes();
                    let left = (1 + random(run)).min(width - rgb.len() % width);
                    rgb.resize(rgb.len() + left, if gray { [value[0]; 3] } else { [value[0], value[1], value[2]] });
                }
                // Drawing surfaces may have spare bytes after each row.
                let mut bytes = Vec::new();
                for row in rgb.chunks_exact(width) {
                    for [r, g, b] in row { bytes.extend_from_slice(&[*b, *g, *r, 255]) }
                    bytes.extend_from_slice(&[9; 12]);
                }
                let page = Pixels { width, height, row_bytes: width * 4 + 12, bytes: &bytes, bgr: true, dpi: 96. };
                let found = open(page.png().unwrap());
                assert!(found.width == width && found.rgb == rgb, "{width} x {height}, {colors} colors");
            }
        }
    }
}

#[test]
fn one_image_holds_all_pages() {
    let box_ = |background: &str| format!("<div style='width:150px;height:60px;margin:20px;background:{background}'></div>");
    let (gray, red, blend) = (box_("#777"), box_("#f00"), box_("linear-gradient(70deg,#f00,#0a4,#00f)"));
    // Gray pages, then a few colors, then many: each kind has to take over from the one before.
    for (parts, kind) in [
        (vec![&gray, &gray], 0), (vec![&gray, &red, &gray], 3), (vec![&red, &gray, &red], 3),
        (vec![&gray, &red, &blend, &gray], 2), (vec![&blend, &gray], 2),
    ] {
        let body: String = parts.iter().map(|p| format!("<section>{p}</section>")).collect();
        let html = format!("<!doctype html><style>@page{{size:200px 100px;margin:0}}body{{margin:0;font:20px Bullet}}section{{height:100px;overflow:hidden}}</style>{body}");
        for dpi in [96., 200.] {
            let (list, one) = (pages(&html, dpi), whole(&html, dpi));
            assert_eq!(list.len(), parts.len());
            assert_eq!(one.png[25], kind);
            assert_eq!(one.width, list[0].width);
            assert!(one.rgb == list.iter().flat_map(|p| p.rgb.iter().copied()).collect::<Vec<_>>());
            for page in &list { assert!(open(page.png.clone()).rgb == page.rgb) }
        }
    }
}

#[test]
fn narrow_pages_stay_in_the_middle_of_one_image() {
    use krilla::{Document, SerializeSettings, color::rgb, geom::PathBuilder, page::PageSettings, paint::Fill};
    let mut document = Document::new_with(SerializeSettings { record: true, ..Default::default() });
    for (width, height, red) in [(30., 20., 0), (90., 40., 0), (60., 10., 200)] {
        let mut sheet = document.start_page_with(PageSettings::from_wh(width, height).unwrap());
        let mut surface = sheet.surface();
        surface.set_fill(Some(Fill { paint: rgb::Color::new(red, 0, 0).into(), ..Default::default() }));
        let mut path = PathBuilder::new();
        for (x, y) in [(width, 0.), (width, height), (0., height)] {
            if x == width && y == 0. { path.move_to(0., 0.) }
            path.line_to(x, y);
        }
        surface.draw_path(&path.finish().unwrap());
        surface.finish();
        sheet.finish();
    }
    let one = open(foliwarp::raster::draw_one(&document.finish_replay(), &Options { dpi: 72. }).unwrap());
    assert_eq!((one.width, one.height()), (90, 70));
    for y in 0..70 {
        for x in 0..90 {
            let wanted = match (y, x) {
                (0..20, 30..60) | (20..60, _) => [0; 3],
                (60.., 15..75) => [200, 0, 0],
                _ => WHITE,
            };
            assert_eq!(one.at(x, y), wanted, "{x}, {y}");
        }
    }
}

#[test]
fn pictures_shrink_to_their_average_and_turn_without_blur() {
    let stripes = svg(&(0..50).map(|i| format!("<rect x={} width=2 height=100 />", i * 4)).collect::<String>());
    let half = draw(&format!("<img src=\"{}\" style='display:block;width:50px'>", stripes.url()));
    for x in 0..50 { near(half.at(x, 10), [127; 3], 1) }

    let flag = draw("<div style='width:100px;height:100px;background:#f00'></div><div style='left:100px;width:100px;height:100px;background:#00f'></div>");
    let turn = |change: &str| draw(&format!("<div style='left:50px;width:100px;height:50px;top:25px;transform:{change}'><img src=\"{}\" style='display:block;width:100px'></div>", flag.url()));
    let (right, left, mirror) = (turn("rotate(90deg)"), turn("rotate(-90deg)"), turn("scaleX(-1)"));
    assert_eq!((right.at(100, 10), right.at(100, 90)), (RED, BLUE));
    assert_eq!((left.at(100, 10), left.at(100, 90)), (BLUE, RED));
    assert_eq!((mirror.at(60, 50), mirror.at(140, 50)), (BLUE, RED));
    for page in [right, left, mirror] {
        assert!(page.rgb.iter().all(|p| [WHITE, RED, BLUE].contains(p)), "blurred");
    }
}

#[test]
fn picture_backgrounds_repeat_and_grow_smoothly() {
    let tile = {
        let list = pages("<!doctype html><style>@page{size:4px 4px;margin:0}body{margin:0}div{width:2px;height:4px;background:#f00}</style><div></div>", 96.);
        list.into_iter().next().unwrap().png
    };
    let page = |style: &str| {
        let mut assets = AssetBundle::new();
        assets.add_image("tile.png", tile.clone());
        let mut found = None;
        let html = format!("<!doctype html><style>@page{{size:200px 100px;margin:0}}body{{margin:0}}div{{width:200px;height:100px;background:url(tile.png);{style}}}</style><div></div>");
        render_images(&html, assets, RenderOptions::default(), &Options { dpi: 96. }, |_, p| {
            found = Some((0..200).map(|x| p.rows().nth(50).unwrap()[x * 4 + 1]).collect::<Vec<u8>>());
            Ok(())
        }).unwrap();
        found.unwrap()
    };
    let small = page("");
    for (x, &green) in small.iter().enumerate() { assert_eq!(green, if x % 4 < 2 { 0 } else { 255 }, "{x}") }
    // Forty times the size: the middle of the edge is a mix, both ends are pure.
    let large = page("background-size:40px 40px");
    assert_eq!(large[..200 - 40], large[40..]);
    assert_eq!((large[8], large[32]), (0, 255));
    assert!((100..155).contains(&large[19]) || (100..155).contains(&large[20]), "{:?}", &large[..40]);
}

#[test]
fn print_photos_and_deep_colors_become_plain_colors() {
    let cmyk = draw("<img style='display:block' src=\"data:image/jpeg;base64,/9j/7gAOQWRvYmUAZAAAAAAA/9sAQwANCQoLCggNCwoLDg4NDxMgFRMSEhMnHB4XIC4pMTAuKS0sMzpKPjM2RjcsLUBXQUZMTlJTUjI+WmFaUGBKUVJP/8AAFAgACAAQBEMRAE0RAFkRAEsRAP/EABYAAQEBAAAAAAAAAAAAAAAAAAcIBv/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAOBEMATQBZAEsAAD8AThgMCcmJTqnWAf/Z\">");
    near(cmyk.at(3, 4), RED, 3);
    near(cmyk.at(12, 4), [0, 153, 153], 3);
    let deep = draw("<img style='display:block;width:20px;height:10px' src=\"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAABEAYAAACksqPJAAAAFElEQVR4nGP4/58BCEBkA5BsYAAAPNgG+4Gjts4AAAAASUVORK5CYII=\">");
    assert_eq!(deep.at(1, 5), RED);
    near(deep.at(18, 5), [127, 191, 255], 1);
    // A logo with a see-through half.
    let clear = draw("<img style='display:block;width:20px;height:10px' src=\"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAABCAYAAAD0In+KAAAAEUlEQVR4nGP4z8DQwMDw/z8ADX4DfuoeFyEAAAAASUVORK5CYII=\">");
    near(clear.at(1, 5), [255, 127, 127], 1);
    assert_eq!(clear.at(18, 5), BLUE);
}

#[test]
fn shared_table_rows_appear_on_every_page() {
    let rows = "<tr><td>•</td><td>••</td></tr>".repeat(700);
    let list = pages(&format!(
        "<!doctype html><style>@page{{size:200px 500px;margin:20px}}body{{margin:0;font:12px Bullet}}table{{border-collapse:collapse;width:100%}}td{{border:1px solid #888;height:16px;padding:0}}tr:nth-child(even){{background:#def}}</style><table>{rows}</table>"
    ), 96.);
    assert!(list.len() > 16, "{} pages", list.len());
    assert!(!list[2].ink().is_empty());
    for page in &list[3..list.len() - 1] { assert!(page.rgb == list[1].rgb || page.rgb == list[2].rgb) }
}

#[test]
fn mistakes_are_reported() {
    use krilla::{Document, SerializeSettings, color::cmyk, geom::PathBuilder, page::PageSettings, paint::Fill};
    let page = |dpi| render_images("<p>x", AssetBundle::new(), RenderOptions::default(), &Options { dpi }, |_, _| Err("disk full".into()));
    assert_eq!(page(96.).unwrap_err().to_string(), "disk full");
    // A page of 100 GB must be refused before any memory is taken.
    for dpi in [0., -96., f32::NAN, f32::INFINITY, f32::MAX, 1e9, 20_000.] {
        let one = render_image("<p>x", AssetBundle::new(), RenderOptions::default(), &Options { dpi });
        for error in [page(dpi).unwrap_err(), one.unwrap_err()] {
            assert!(error.to_string().contains("resolution"), "{error}");
        }
    }

    // Every page fits, but not all of them in one file.
    let mut document = Document::new_with(SerializeSettings { record: true, ..Default::default() });
    for _ in 0..2_000 { document.start_page_with(PageSettings::from_wh(3., 14_400.).unwrap()).finish() }
    let error = foliwarp::raster::draw_one(&document.finish_replay(), &Options { dpi: 5_600. }).unwrap_err();
    assert!(error.to_string().contains("too tall"), "{error}");

    // An object without a drawing rule must never leave a gap silently.
    let mut document = Document::new_with(SerializeSettings { record: true, ..Default::default() });
    let mut sheet = document.start_page_with(PageSettings::from_wh(90., 90.).unwrap());
    let mut surface = sheet.surface();
    surface.set_fill(Some(Fill { paint: cmyk::Color::new(1, 2, 3, 4).into(), ..Default::default() }));
    let mut path = PathBuilder::new();
    path.move_to(0., 0.);
    path.line_to(50., 0.);
    path.line_to(50., 50.);
    surface.draw_path(&path.finish().unwrap());
    surface.finish();
    sheet.finish();
    let error = foliwarp::raster::draw(&document.finish_replay(), &Options::default(), |_, _| Ok(())).unwrap_err();
    assert!(error.to_string().contains("unsupported"), "{error}");
}
