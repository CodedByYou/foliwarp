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
pub fn render(html: &str, mut assets: AssetBundle) -> Result<Vec<u8>, Box<dyn Error>> {
    if html.is_empty() || html.len() > MAX_HTML_BYTES {
        return Err("expected between one byte and 15 MiB of HTML".into());
    }
    let prepared;
    let source = if html.contains("src=\"data:image/") {
        prepared = register_images(html, &mut assets)?;
        prepared.as_str()
    } else {
        html
    };
    Ok(Engine::builder().assets(assets).build().render(source)?)
}

fn image_bytes(uri: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    let decoded;
    let uri = if uri.contains('&') {
        decoded = uri
            .replace("&#x3D;", "=")
            .replace("&#x3d;", "=")
            .replace("&#61;", "=");
        &decoded
    } else {
        uri
    };
    if let Some(text) = uri.strip_prefix("data:image/png;base64,") {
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

fn register_images(mut html: &str, assets: &mut AssetBundle) -> Result<String, Box<dyn Error>> {
    let mut out = String::with_capacity(html.len());
    let mut keys = HashMap::<&str, String>::new();
    let mut next = 0;
    while let Some(pos) = html.find("src=\"data:image/") {
        let (prefix, rest) = html.split_at(pos + 5);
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
        out.push_str(prefix);
        out.push_str(key);
        out.push('"');
        html = tail;
    }
    out.push_str(html);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_sources_share_a_key_and_preserve_existing_assets() {
        let mut assets = AssetBundle::new();
        assets.add_image("image-0.png", vec![1]);
        let tag = r#"<img src="data:image/png;base64,Ag&#61;&#61;">"#;
        let html = register_images(&tag.repeat(2), &mut assets).unwrap();
        assert_eq!(html, r#"<img src="image-1.png">"#.repeat(2));
        assert_eq!(assets.get_image("image-0.png").unwrap().as_slice(), &[1]);
        assert_eq!(assets.get_image("image-1.png").unwrap().as_slice(), &[2]);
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
