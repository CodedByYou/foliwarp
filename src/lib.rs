//! Turn trusted, self-contained HTML into a PDF without launching a browser.
//! Use [Engine] directly for documents with assets registered by name.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use data_url::DataUrl;
pub use fulgur_blitz::{AssetBundle, Engine};
use std::collections::HashMap;
use std::error::Error;

/// Maximum size of the source document, including embedded assets.
pub const MAX_HTML_BYTES: usize = 15 * 1024 * 1024;

/// Render a UTF-8 document with an explicit set of fonts and images.
///
/// This helper registers double-quoted inline image sources before layout.
/// To reuse initialized font assets across calls, pass a clone of the bundle.
pub fn render(html: &str, assets: AssetBundle) -> Result<Vec<u8>, Box<dyn Error>> {
    render_with_options(html, assets, RenderOptions::default())
}

/// Per-document extensions. Native print CSS is always available.
#[derive(Default, Copy, Clone, Debug)]
pub struct RenderOptions {
    /// Honor supported Paged.js markup conventions without executing scripts.
    pub paged_js: bool,
}

pub use fulgur_blitz::raster;

/// Draw each page to an image with Skia. No PDF is written or read.
pub fn render_images(
    html: &str, assets: AssetBundle, options: RenderOptions, image: &raster::Options,
    mut each: impl FnMut(usize, raster::Pixels<'_>) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let replay = page_instructions(html, assets, options)?;
    let mut failed = None;
    let drawn = raster::draw(&replay, image, |index, pixels| each(index, pixels).map_err(|e| {
        let message = e.to_string();
        failed = Some(e);
        fulgur_blitz::Error::PdfGeneration(message)
    }));
    match failed {
        Some(e) => Err(e),
        None => { drawn?; Ok(()) }
    }
}

/// Draw all pages into one PNG, each below the one before.
pub fn render_image(html: &str, assets: AssetBundle, options: RenderOptions, image: &raster::Options)
    -> Result<Vec<u8>, Box<dyn Error>>
{
    Ok(raster::draw_one(&page_instructions(html, assets, options)?, image)?)
}

/// The first half of [render_images]: lay out the pages, draw nothing.
pub fn page_instructions(html: &str, assets: AssetBundle, options: RenderOptions)
    -> Result<fulgur_blitz::Replay, Box<dyn Error>>
{
    let (mut engine, source) = prepare(html, assets, options)?;
    engine.record_pages();
    Ok(engine.replay(&source)?)
}

pub fn render_with_options(html: &str, assets: AssetBundle, options: RenderOptions) -> Result<Vec<u8>, Box<dyn Error>> {
    let (engine, source) = prepare(html, assets, options)?;
    Ok(engine.render(&source)?)
}

/// Write an ordinary print PDF without collecting the whole file.
/// Flush the writer in the caller. Discard partial output on error.
pub fn render_to(html: &str, assets: AssetBundle, sink: &mut dyn std::io::Write) -> Result<(), Box<dyn Error>> {
    render_to_with_options(html, assets, RenderOptions::default(), sink)
}

/// Write a PDF with the same print options and resource handling as `render_with_options`.
pub fn render_to_with_options(
    html: &str,
    assets: AssetBundle,
    options: RenderOptions,
    sink: &mut dyn std::io::Write,
) -> Result<(), Box<dyn Error>> {
    let (engine, source) = prepare(html, assets, options)?;
    Ok(engine.render_to(&source, sink)?)
}

/// Write completed content streams while later pages are painted.
/// Use a disposable destination. After the first write a late table layout
/// rejection is an error. Discard the prefix and use [render_to_with_options]
/// with a fresh destination if automatic layout fallback is required.
pub fn render_progressive_to(
    html: &str, assets: AssetBundle, options: RenderOptions, sink: &mut dyn std::io::Write,
) -> Result<(), Box<dyn Error>> {
    let (engine, source) = prepare(html, assets, options)?;
    Ok(engine.render_progressive_to(&source, sink)?)
}

/// Render a trusted UTF-8 file to a forward-only sink. Keep the file stable
/// until return. Large regular tables are indexed and read back in batches.
/// Unsupported inputs use the same bounded reader as the in-memory API.
pub fn render_file_to(
    path: impl AsRef<std::path::Path>,
    assets: AssetBundle,
    options: RenderOptions,
    sink: &mut dyn std::io::Write,
) -> Result<(), Box<dyn Error>> {
    render_file_impl(path.as_ref(), assets, options, sink, false)
}

/// File variant of [render_progressive_to]. Keep the trusted file stable
/// during rendering and discard the entire destination on error.
pub fn render_file_progressive_to(
    path: impl AsRef<std::path::Path>, assets: AssetBundle, options: RenderOptions,
    sink: &mut dyn std::io::Write,
) -> Result<(), Box<dyn Error>> {
    render_file_impl(path.as_ref(), assets, options, sink, true)
}

fn render_file_impl(
    path: &std::path::Path, assets: AssetBundle, options: RenderOptions,
    sink: &mut dyn std::io::Write, early: bool,
) -> Result<(), Box<dyn Error>> {
    use std::io::{Read, Seek};
    let mut file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    if meta.is_file() && meta.len() > MAX_HTML_BYTES as u64 {
        return Err("expected between one byte and 15 MiB of HTML".into());
    }
    if meta.is_file() && meta.len() >= 128 * 1024 {
        let engine = Engine::builder().assets(assets.clone()).paged_js(options.paged_js).build();
        let len = meta.len() as usize;
        let handled = if early {
            engine.try_progressive_table_file(&file, len, sink)?
        } else {
            engine.try_table_file(&file, len, sink)?
        };
        if handled {
            return Ok(());
        }
        file.rewind()?;
    }
    let mut html = String::new();
    file.take(MAX_HTML_BYTES as u64 + 1).read_to_string(&mut html)?;
    if early {
        render_progressive_to(&html, assets, options, sink)
    } else {
        render_to_with_options(&html, assets, options, sink)
    }
}

fn prepare(html: &str, mut assets: AssetBundle, options: RenderOptions)
    -> Result<(Engine, std::borrow::Cow<'_, str>), Box<dyn Error>>
{
    if html.is_empty() || html.len() > MAX_HTML_BYTES {
        return Err("expected between one byte and 15 MiB of HTML".into());
    }
    let source = register_images(html, &mut assets)?;
    Ok((Engine::builder().assets(assets).paged_js(options.paged_js).build(), source))
}

// Embedded images are registered before the HTML parser resolves character
// references. Decode numeric Base64 punctuation once, without unescaping
// markup or changing percent-encoded data URLs.
fn image_attribute(uri: &str) -> std::borrow::Cow<'_, str> {
    let Some(first) = uri.find("&#") else {
        return std::borrow::Cow::Borrowed(uri);
    };
    let mut out = String::with_capacity(uri.len());
    let mut start = 0;
    for (index, _) in uri[first..].match_indices("&#") {
        let index = first + index;
        let tail = &uri[index + 2..];
        let (digits, radix) = match tail.as_bytes().first() {
            Some(b'x' | b'X') => (&tail[1..], 16),
            _ => (tail, 10),
        };
        let len = digits.bytes().take_while(|b| b.is_ascii_hexdigit()).count();
        if digits.as_bytes().get(len) != Some(&b';') {
            continue;
        }
        if let Ok(byte @ (b'+' | b'/' | b'=')) = u8::from_str_radix(&digits[..len], radix) {
            out.push_str(&uri[start..index]);
            out.push(char::from(byte));
            start = uri.len() - digits.len() + len + 1;
        }
    }
    out.push_str(&uri[start..]);
    std::borrow::Cow::Owned(out)
}

fn image_bytes(uri: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    let decoded = image_attribute(uri);
    let uri = decoded.as_ref();
    if let Some(text) = uri.strip_prefix("data:image/png;base64,")
        .or_else(|| uri.strip_prefix("data:image/jpeg;base64,"))
    {
        if let Ok(bytes) = STANDARD.decode(text) {
            return Ok(bytes);
        }
    }
    let data = DataUrl::process(uri).map_err(|_| "malformed image data URL")?;
    Ok(data
        .decode_to_vec()
        .map_err(|_| "invalid embedded image encoding")?
        .0)
}

fn register_images<'a>(mut html: &'a str, assets: &mut AssetBundle) -> Result<std::borrow::Cow<'a, str>, Box<dyn Error>> {
    const PREFIX: &str = "src=\"data:image/";
    let Some(first) = html.find(PREFIX) else {
        return Ok(std::borrow::Cow::Borrowed(html));
    };
    // Data URLs disappear from the rewritten HTML. Avoid reserving
    // capacity for a large embedded asset that will be replaced by a name.
    let mut out = String::with_capacity(html.len().min(64 * 1024));
    let mut previous: Option<(&str, std::ops::Range<usize>)> = None;
    let mut keys = HashMap::<&str, String>::new();
    let mut next = 0;
    // Reuse the first match instead of scanning the prefix twice.
    let mut pos = first;
    loop {
        let (prefix, rest) = html.split_at(pos + 5);
        out.push_str(prefix);
        // An adjacent repeat still needs exact byte equality and the closing
        // quote. Copy the generated name from our append-only output. This
        // avoids scanning and hashing the entire data URI again on each row.
        if let Some((uri, range)) = &previous {
            if let Some(tail) = rest.strip_prefix(*uri).and_then(|s| s.strip_prefix('"')) {
                out.extend_from_within(range.clone());
                html = tail;
                let Some(next) = html.find(PREFIX) else { break };
                pos = next;
                continue;
            }
        }
        let (uri, tail) = rest.split_once('"').ok_or("unterminated image source")?;
        let key = match keys.entry(uri) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let key = loop {
                    let key = format!("image-{next}.png");
                    next += 1;
                    if assets.get_image(&key).is_none() {
                        break key;
                    }
                };
                let bytes = image_bytes(uri)?;
                if bytes.is_empty() {
                    return Err("empty image source".into());
                }
                assets.add_image(&key, bytes);
                if assets.get_image(&key).is_none() {
                    return Err("embedded image exceeds the asset limits".into());
                }
                e.insert(key)
            }
        };
        let start = out.len();
        out.push_str(key);
        out.push('"');
        previous = Some((uri, start..out.len()));
        html = tail;
        let Some(next) = html.find(PREFIX) else { break };
        pos = next;
    }
    out.push_str(html);
    Ok(std::borrow::Cow::Owned(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn razor_base64_punctuation() {
        for src in ["+/8=", "&#x2B;&#47;8&#x3D;", "&#43;&#x2f;8&#61;", "&#X002b;/8="] {
            let uri = format!("data:image/png;base64,{src}");
            assert_eq!(image_bytes(&uri).unwrap(), [251, 255]);
        }
        let raw = "data:image/png;base64,+/8=";
        assert!(matches!(image_attribute(raw), std::borrow::Cow::Borrowed(_)));
        for text in ["&#x22;", "&amp;#43;", "&#43", "&#999;", "&#x2G;", "&#x2B&amp;"] {
            assert_eq!(image_attribute(text), text);
        }
    }

    #[test]
    fn repeated_sources_share_a_key_and_preserve_existing_assets() {
        let mut assets = AssetBundle::new();
        assets.add_image("image-0.png", vec![1]);
        let tag = r#"<img src="data:image/png;base64,Ag&#61;&#61;">"#;
        let input = tag.repeat(2);
        let html = register_images(&input, &mut assets).unwrap();
        assert_eq!(html, r#"<img src="image-1.png">"#.repeat(2));
        assert_eq!(assets.get_image("image-0.png").unwrap().as_slice(), &[1]);
        assert_eq!(assets.get_image("image-1.png").unwrap().as_slice(), &[2]);
    }
    #[test]
    fn repeats_preserve_boundaries_in_long_sequences() {
        let mut assets = AssetBundle::new();
        let a = r#"<img src="data:image/png;base64,AQID">"#;
        let b = r#"<img src="data:image/png;base64,AQIDBA==">"#;
        let mut html = a.repeat(20);
        html.push_str(&b.repeat(4));
        html.push_str(&a.repeat(3));
        let actual = register_images(&html, &mut assets).unwrap();
        let x = r#"<img src="image-0.png">"#;
        let y = r#"<img src="image-1.png">"#;
        assert_eq!(actual, x.repeat(20) + &y.repeat(4) + &x.repeat(3));
        html.push_str(r#"<img src="data:image/png;base64,AQID"#);
        assert!(register_images(&html, &mut assets).is_err());
    }
    #[test]
    fn invalid_inputs_return_errors() {
        for src in [
            "",
            r#"<img src="data:image/png;base64,X"#,
            r#"<img src="data:image/png;base64,?">"#,
        ] {
            assert!(render(src, AssetBundle::new()).is_err());
        }
    }
}
