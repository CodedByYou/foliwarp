//! border-color, border-radius, border-style extraction.
//!
//! border_radii basis is CSS px (Stylo length-percentage operates in CSS px),
//! converted to pt via `.as_px().in_pt()` before storage. See coordinate-system.md.

use super::{StyleContext, absolute_to_rgba};
use crate::draw_primitives::{BlockStyle, BorderStyleValue};
use crate::units::F32Units;

pub(super) fn apply_edges(style: &mut BlockStyle, ctx: &StyleContext<'_>) {
    // Resolve each physical edge independently, including CSS currentColor.
    // The default on all four sides is currentColor. In that common
    // case one color conversion is sufficient, without cloning the values.
    let border = ctx.styles.get_border();
    let colors = [&border.border_top_color, &border.border_right_color,
        &border.border_bottom_color, &border.border_left_color];
    style.border_colors = if colors.iter().all(|c| c.is_currentcolor()) {
        [absolute_to_rgba(*ctx.current_color); 4]
    } else {
        colors.map(|color| absolute_to_rgba(color.resolve_to_absolute(ctx.current_color)))
    };

    style.border_styles = [
        map_border_style(ctx.styles.clone_border_top_style()),
        map_border_style(ctx.styles.clone_border_right_style()),
        map_border_style(ctx.styles.clone_border_bottom_style()),
        map_border_style(ctx.styles.clone_border_left_style()),
    ];
}

/// Collapsed cells still use the CSS radii, but their colors and line
/// styles come entirely from the winners of the shared edge calculation.
pub(super) fn apply_radii(style: &mut BlockStyle, ctx: &StyleContext<'_>) {
    // Border radii. Stylo evaluates length-percentage values in CSS px
    // space, so we feed it the CSS-px border-box basis and convert the
    // returned radius to pt. border_radii is consumed downstream alongside
    // pt-space widths/heights (see `compute_padding_box_inner_radii`).
    let width = ctx.layout.size.width;
    let height = ctx.layout.size.height;

    let tl = ctx.styles.clone_border_top_left_radius();
    let tr = ctx.styles.clone_border_top_right_radius();
    let br = ctx.styles.clone_border_bottom_right_radius();
    let bl = ctx.styles.clone_border_bottom_left_radius();

    style.border_radii = [
        [
            resolve_radius(&tl.0.width, width),
            resolve_radius(&tl.0.height, height),
        ],
        [
            resolve_radius(&tr.0.width, width),
            resolve_radius(&tr.0.height, height),
        ],
        [
            resolve_radius(&br.0.width, width),
            resolve_radius(&br.0.height, height),
        ],
        [
            resolve_radius(&bl.0.width, width),
            resolve_radius(&bl.0.height, height),
        ],
    ];
}

#[cfg(test)]
mod per_side_color_tests {
    use crate::units::F32Units;

    fn colors(css: &str) -> [[u8;4];4] {
        let html = format!("<html><body style='color:#123456'><div style='width:80px;height:40px;{css}'></div></body></html>");
        let doc = crate::blitz_adapter::parse_and_layout(&html, 400.0.as_px(), 600.0.as_px(), &[], true);
        fn find(doc: &blitz_dom::BaseDocument, id: usize) -> Option<usize> {
            let node = doc.get_node(id)?;
            if node.element_data().is_some_and(|e| e.name.local.as_ref() == "div") { return Some(id); }
            node.children.iter().find_map(|&child| find(doc, child))
        }
        let id = find(&doc, doc.root_node().id).unwrap();
        super::super::extract_block_style(doc.get_node(id).unwrap(), None).border_colors
    }

    #[test]
    fn independent_colors_preserved() {
        assert_eq!(colors("border:3px solid;border-color:red green blue orange"),
            [[255,0,0,255],[0,128,0,255],[0,0,255,255],[255,165,0,255]]);
    }
    #[test]
    fn omitted_colors_resolve_to_inherited_current_color() {
        assert_eq!(colors("border:3px solid"), [[18,52,86,255];4]);
    }
    #[test]
    fn bottom_color_does_not_use_invisible_top_color() {
        let actual = colors("border:0;border-bottom:3px solid #009933");
        assert_eq!(actual[0], [18,52,86,255]);
        assert_eq!(actual[2], [0,153,51,255]);
    }
    #[test]
    fn per_side_alpha_and_current_color_are_independent() {
        let actual = colors("border:3px solid;border-top-color:transparent;border-right-color:rgba(0,255,0,0.5);border-bottom-color:currentColor");
        assert_eq!(actual[0][3], 0);
        assert_eq!(actual[1], [0,255,0,128]);
        assert_eq!(actual[2], [18,52,86,255]);
    }
}

/// Resolve one border-radius corner component to PDF pt. Stylo resolves the
/// length-percentage in CSS px (`Length::px()` -> f32 CSS px); `F32Units`
/// (`f32 -> Px`) then `.in_pt()` converts to `Pt`. Byte-neutral.
fn resolve_radius(
    r: &style::values::computed::length_percentage::NonNegativeLengthPercentage,
    basis: f32,
) -> crate::units::Pt {
    let radius_css_px: f32 =
        r.0.resolve(style::values::computed::Length::new(basis))
            .px();
    radius_css_px.as_px().in_pt()
}

pub(super) fn map_border_style(bs: style::values::specified::BorderStyle) -> BorderStyleValue {
    use style::values::specified::BorderStyle as BS;
    match bs {
        BS::None | BS::Hidden => BorderStyleValue::None,
        BS::Dashed => BorderStyleValue::Dashed,
        BS::Dotted => BorderStyleValue::Dotted,
        BS::Double => BorderStyleValue::Double,
        BS::Groove => BorderStyleValue::Groove,
        BS::Ridge => BorderStyleValue::Ridge,
        BS::Inset => BorderStyleValue::Inset,
        BS::Outset => BorderStyleValue::Outset,
        BS::Solid => BorderStyleValue::Solid,
    }
}

#[cfg(test)]
mod tests {
    use super::{map_border_style, resolve_radius};
    use crate::draw_primitives::BorderStyleValue;
    use style::values::computed::{Length, LengthPercentage, Percentage};
    use style::values::generics::NonNegative;
    use style::values::specified::BorderStyle as BS;

    #[test]
    fn resolve_radius_absolute_via_in_pt() {
        // An absolute 8 CSS px radius converts to 8 * 0.75 = 6 pt, and the
        // basis is irrelevant for an absolute length (pass a nonzero basis to
        // prove it is ignored).
        let r = NonNegative(LengthPercentage::new_length(Length::new(8.0)));
        assert_eq!(resolve_radius(&r, 200.0).to_f32(), 6.0);
    }

    #[test]
    fn resolve_radius_percentage_of_basis_to_pt() {
        // 50% of a 100 CSS px basis is 50 CSS px, which converts to
        // 50 * 0.75 = 37.5 pt.
        let r = NonNegative(LengthPercentage::new_percent(Percentage(0.5)));
        assert_eq!(resolve_radius(&r, 100.0).to_f32(), 37.5);
    }

    #[test]
    fn none_and_hidden_collapse_to_none() {
        assert_eq!(map_border_style(BS::None), BorderStyleValue::None);
        assert_eq!(map_border_style(BS::Hidden), BorderStyleValue::None);
    }

    #[test]
    fn dashed_dotted_double() {
        assert_eq!(map_border_style(BS::Dashed), BorderStyleValue::Dashed);
        assert_eq!(map_border_style(BS::Dotted), BorderStyleValue::Dotted);
        assert_eq!(map_border_style(BS::Double), BorderStyleValue::Double);
    }

    #[test]
    fn groove_ridge_inset_outset() {
        assert_eq!(map_border_style(BS::Groove), BorderStyleValue::Groove);
        assert_eq!(map_border_style(BS::Ridge), BorderStyleValue::Ridge);
        assert_eq!(map_border_style(BS::Inset), BorderStyleValue::Inset);
        assert_eq!(map_border_style(BS::Outset), BorderStyleValue::Outset);
    }

    #[test]
    fn solid() {
        assert_eq!(map_border_style(BS::Solid), BorderStyleValue::Solid);
    }
}
