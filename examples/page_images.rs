//! Draw every page of an HTML file as a PNG, and all of them as one.
//! cargo run --release --example page_images -- 300 out page.html font.ttf...
use foliwarp::{AssetBundle, RenderOptions, raster::Options, render_image, render_images};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [dpi, folder, file, fonts @ ..] = args.as_slice() else {
        return Err("usage: page_images DPI FOLDER FILE.html FONT...".into());
    };
    let options = Options { dpi: dpi.parse()? };
    let assets = AssetBundle::from_font_files(fonts)?;
    let html = std::fs::read_to_string(file)?;
    render_images(&html, assets.clone(), RenderOptions::default(), &options, |index, page| {
        std::fs::write(format!("{folder}/{}.png", index + 1), page.png()?)?;
        Ok(())
    })?;
    std::fs::write(format!("{folder}/all.png"), render_image(&html, assets, RenderOptions::default(), &options)?)?;
    Ok(())
}
