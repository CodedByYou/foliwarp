// Copyright 2024 the Parley Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use super::{
    FallbackKey, FamilyId, FamilyInfo, FamilyNameMap, GenericFamily, GenericFamilyMap, scan,
};
use alloc::{string::String, sync::Arc};
use core::ptr::{null, null_mut};
use hashbrown::HashMap;
use objc2_core_foundation::{CFDictionary, CFRange, CFRetained, CFString};
use objc2_core_text::{CTFont, CTFontDescriptor, CTFontUIFontType};
use objc2_foundation::{
    NSSearchPathDirectory, NSSearchPathDomainMask, NSSearchPathForDirectoriesInDomains,
};

const DEFAULT_GENERIC_FAMILIES: &[(GenericFamily, &[&str])] = &[
    // A generic resolves to one primary family. Let CoreText choose
    // missing-script fallback instead of inserting a second Latin face.
    (GenericFamily::Serif, &["Times"]),
    (GenericFamily::SansSerif, &["Helvetica"]),
    (GenericFamily::Monospace, &["Courier", "Courier New"]),
    (GenericFamily::Cursive, &["Apple Chancery"]),
    (GenericFamily::Fantasy, &["Papyrus"]),
    (GenericFamily::SystemUi, &["System Font", ".SF NS"]),
    (GenericFamily::Emoji, &["Apple Color Emoji"]),
    (GenericFamily::Math, &["STIX Two Math"]),
];

pub(crate) struct SystemFonts {
    pub(crate) name_map: Arc<FamilyNameMap>,
    pub(crate) generic_families: Arc<GenericFamilyMap>,
    family_map: HashMap<FamilyId, FamilyInfo>,
}

impl SystemFonts {
    fn directories() -> impl Iterator<Item = String> {
        NSSearchPathForDirectoriesInDomains(
            NSSearchPathDirectory::LibraryDirectory,
            NSSearchPathDomainMask::AllDomainsMask,
            true,
        )
        .into_iter()
        .map(|p| format!("{p}/Fonts/"))
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn new() -> Self {
        Self::from_scan(scan::ScannedCollection::from_paths(Self::directories(), 8))
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn complete(previous: Option<&FamilyNameMap>) -> Self {
        Self::from_scan(scan::ScannedCollection::for_coretext(Self::directories(), 8, previous))
    }

    /// Use the standard macOS Latin collections for CSS generics. Keep
    /// non-system directories in discovery order so user faces and aliases
    /// still take precedence. Unknown installations use the full scanner.
    #[cfg(target_os = "macos")]
    pub(crate) fn common() -> Option<Self> {
        use std::path::Path;
        let mut paths = Vec::new();
        let mut builtin = false;
        for dir in Self::directories() {
            if Path::new(&dir) != Path::new("/System/Library/Fonts") {
                paths.push(dir);
                continue;
            }
            builtin = true;
            let first = paths.len();
            for face in ["Helvetica", "Courier", "Times"] {
                paths.push(format!("{dir}{face}.ttc"));
            }
            for style in ["", " Bold", " Italic", " Bold Italic"] {
                paths.push(format!("{dir}Supplemental/Courier New{style}.ttf"));
            }
            if !paths[first..].iter().all(|path| Path::new(path).is_file()) {
                return None;
            }
        }
        if !builtin {
            return None;
        }
        let mut fonts = Self::from_scan(scan::ScannedCollection::for_coretext(paths, 8, None));
        let mut selected = Vec::new();
        for (generic, names) in DEFAULT_GENERIC_FAMILIES {
            if matches!(generic, GenericFamily::Serif | GenericFamily::SansSerif | GenericFamily::Monospace) {
                let ids = fonts.generic_families.get(*generic);
                if ids.len() != names.len() {
                    return None;
                }
                selected.extend_from_slice(ids);
            }
        }
        // Only these faces can be queried through the primary shortcut.
        fonts.family_map.retain(|id, _| selected.contains(id));
        Some(fonts)
    }

    fn from_scan(scanned: scan::ScannedCollection) -> Self {
        let name_map = scanned.family_names;
        let mut generic_families = GenericFamilyMap::default();
        for (family, names) in DEFAULT_GENERIC_FAMILIES {
            generic_families.set(
                *family,
                names
                    .iter()
                    .filter_map(|name| name_map.get(name))
                    .map(|name| name.id()),
            );
        }
        Self {
            name_map: Arc::new(name_map),
            generic_families: Arc::new(generic_families),
            family_map: scanned.families,
        }
    }

    pub(crate) fn family(&mut self, id: FamilyId) -> Option<FamilyInfo> {
        self.family_map.get(&id).cloned()
    }

    // Common-script symbols need a fallback for the actual scalar.
    // A script sample cannot distinguish text from colour presentation.
    pub(crate) fn symbol_family(names: &FamilyNameMap, ch: char, text: bool) -> Option<FamilyId> {
        let mut bytes = [0u8; 7];
        let len = ch.encode_utf8(&mut bytes).len();
        let len = if text {
            '\u{fe0e}'.encode_utf8(&mut bytes[len..]);
            len + 3
        } else {
            len
        };
        let sample = core::str::from_utf8(&bytes[..len]).ok()?;
        let font = create_fallback_font_for_text(sample, None, false)?;
        let name = unsafe { font.family_name() };
        names.get(&name.to_string()).map(|family| family.id())
    }

    pub(crate) fn fallback(&mut self, key: impl Into<FallbackKey>) -> Option<FamilyId> {
        let key = key.into();
        let sample = key.script().sample()?;
        let font = create_fallback_font_for_text(sample, key.locale(), false)?;
        let family_name = unsafe { font.family_name() };
        self.name_map.get(&family_name.to_string()).map(|n| n.id())
    }
}

fn create_base_font(prefer_ui_font: bool) -> CFRetained<CTFont> {
    if prefer_ui_font {
        if let Some(font) =
            unsafe { CTFont::new_ui_font_for_language(CTFontUIFontType::System, 0.0, None) }
        {
            return font;
        }
    }
    unsafe {
        let attrs = CFDictionary::new(None, null_mut(), null_mut(), 0, null(), null());
        let desc = CTFontDescriptor::with_attributes(&attrs.unwrap());
        CTFont::with_font_descriptor(&desc, 0.0, null())
    }
}

fn create_fallback_font_for_text(
    text: &str,
    locale: Option<&str>,
    prefer_ui_font: bool,
) -> Option<CFRetained<CTFont>> {
    let text = CFString::from_str(text);
    let text_range = CFRange {
        location: 0,
        length: text.length(),
    };
    let locale = locale.map(CFString::from_str);
    let base_font = create_base_font(prefer_ui_font);
    let font = unsafe {
        if let Some(locale) = locale {
            CTFont::for_string_with_language(&base_font, &text, text_range, Some(&locale))
        } else {
            CTFont::for_string(&base_font, &text, text_range)
        }
    };
    Some(font)
}
