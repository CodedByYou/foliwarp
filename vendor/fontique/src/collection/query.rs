// Copyright 2024 the Parley Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Query support.

use crate::{Charmap, CharmapIndex};

use super::super::{Collection, SourceCache};

use alloc::vec::Vec;

use super::{
    super::{Attributes, Blob, FallbackKey, FamilyId, FamilyInfo, GenericFamily, Synthesis},
    Inner,
};

#[derive(Clone)]
enum Pending {
    #[cfg(target_vendor = "apple")]
    Symbol(char, bool),
    Named(alloc::boxed::Box<str>),
    Generic(GenericFamily),
    SystemGeneric(GenericFamily, bool),
    Id(FamilyId),
}

#[derive(Clone, Default)]
pub(super) struct QueryState {
    pending: Vec<Pending>,
    families: Vec<CachedFamily>,
    fallback_families: Vec<CachedFamily>,
}

impl QueryState {
    fn clear(&mut self) {
        self.families.clear();
        self.pending.clear();
        self.fallback_families.clear();
    }
}

/// State for font selection.
///
/// Instances of this can be obtained from [`Collection::query`].
pub struct Query<'a> {
    collection: &'a mut Inner,
    web_fallback: bool,
    state: &'a mut QueryState,
    source_cache: &'a mut SourceCache,
    attributes: Attributes,
    fallbacks: Option<FallbackKey>,
}

impl<'a> Query<'a> {
    pub(super) fn new(collection: &'a mut Collection, source_cache: &'a mut SourceCache) -> Self {
        collection.query_state.clear();
        Self {
            collection: &mut collection.inner,
            web_fallback: collection.web_fallback,
            state: &mut collection.query_state,
            source_cache,
            attributes: Attributes::default(),
            fallbacks: None,
        }
    }

    /// Ask the platform for the default or explicitly textual presentation
    /// of one scalar. Only installed families from this collection qualify.
    #[cfg(target_vendor = "apple")]
    pub fn symbol_family(&self, ch: char, text: bool) -> Option<FamilyId> {
        #[cfg(feature = "system")]
        {
            let names = &self.collection.system.as_ref()?.family_names;
            crate::backend::SystemFonts::symbol_family(names, ch, text)
        }
        #[cfg(not(feature = "system"))]
        {
            let _ = (ch, text);
            None
        }
    }

    /// Whether the document opted into browser font compatibility.
    pub fn web_fallback(&self) -> bool { self.web_fallback }

    // CSS generics may have registered faces (e.g. a supplied monospace
    // family). Consult them before instantiating a system catalog. A miss
    // must resume at the same position in the CSS stack, before the next
    // named family, including when the generic itself was pending.
    fn append_generic(&mut self, generic: GenericFamily, primary: bool) {
        self.collection.sync_shared();
        let registered = self.collection.data.generic_families.get(generic);
        if registered.is_empty() {
            self.state.families.extend(
                self.collection.query_generics(generic, primary).map(CachedFamily::new),
            );
        } else {
            self.state.families.extend(registered.iter().copied().map(CachedFamily::new));
            if self.collection.system.is_some() {
                self.state.pending.push(Pending::SystemGeneric(generic, primary));
            }
        }
    }

    /// Sets the ordered sequence of families to match against.
    pub fn set_families<'f, I>(&mut self, families: I)
    where
        I: IntoIterator,
        I::Item: Into<QueryFamily<'f>>,
    {
        self.state.families.clear();
        self.state.pending.clear();
        for family in families {
            let family = family.into();
            if !self.state.families.is_empty()
                && (!self.state.pending.is_empty() || !matches!(family, QueryFamily::Id(_)))
            {
                self.state.pending.push(match family {
                    QueryFamily::Named(name) => Pending::Named(name.into()),
                    QueryFamily::Generic(generic) => Pending::Generic(generic),
                    QueryFamily::Id(id) => Pending::Id(id),
                    #[cfg(target_vendor = "apple")]
                    QueryFamily::Symbol(ch, text) => Pending::Symbol(ch, text),
                });
                continue;
            }
            match family {
                QueryFamily::Named(name) => {
                    if let Some(id) = self.collection.family_id(name) {
                        self.state.families.push(CachedFamily::new(id));
                    }
                }
                #[cfg(target_vendor = "apple")]
                QueryFamily::Symbol(ch, text) => {
                    if let Some(id) = self.symbol_family(ch, text) {
                        self.state.families.push(CachedFamily::new(id));
                    }
                }
                QueryFamily::Id(id) => {
                    self.state.families.push(CachedFamily::new(id));
                }
                QueryFamily::Generic(generic) => self.append_generic(generic, true),
            }
        }
        // Pop in CSS order only after all earlier families miss a cluster.
        self.state.pending.reverse();
        // Blink tries the configured standard family before last resort.
        // Do not fall through to other families for a missing glyph here.
        if self.web_fallback && self.state.families.is_empty() {
            self.append_generic(crate::GenericFamily::Serif, false);
        }
    }

    /// Sets the primary attributes to match against.
    pub fn set_attributes(&mut self, attributes: Attributes) {
        if self.attributes != attributes {
            for family in &mut self.state.families {
                family.clear_fonts();
            }
            self.attributes = attributes;
        }
    }

    /// Sets the script and locale for fallback fonts.
    pub fn set_fallbacks(&mut self, key: impl Into<FallbackKey>) {
        let key = key.into();
        if self.fallbacks != Some(key) {
            self.state.fallback_families.clear();
            self.fallbacks = Some(key);
        }
    }

    /// Invokes the given callback with all fonts that match the current
    /// settings.
    ///
    /// Return [`QueryStatus::Stop`] to end iterating over the matching
    /// fonts or [`QueryStatus::Continue`] to continue iterating.
    pub fn matches_with(&mut self, mut f: impl FnMut(&QueryFont) -> QueryStatus) {
        // A primary face covering the cluster avoids all fallback work.
        // Retain the original order and stop semantics on a coverage miss.
        let mut next = 0;
        loop {
            let fallback = next == self.state.families.len();
            if let Some(family) = fallback.then(|| self.state.pending.pop()).flatten() {
                let families = &mut self.state.families;
                match family {
                    Pending::Named(name) => {
                        if let Some(id) = self.collection.family_id(&name) {
                            families.push(CachedFamily::new(id));
                        }
                    }
                    // A coverage miss may require script or emoji fallback.
                    // Avoid building a primary-only catalog on the way there.
                    Pending::Generic(generic) => self.append_generic(generic, false),
                    Pending::SystemGeneric(generic, primary) => {
                        let system = self.collection.query_generics(generic, primary).system;
                        if let Some(ids) = system {
                            families.extend(ids.map(CachedFamily::new));
                        }
                    }
                    Pending::Id(id) => families.push(CachedFamily::new(id)),
                    #[cfg(target_vendor = "apple")]
                    Pending::Symbol(ch, text) => {
                        if let Some(id) = self.symbol_family(ch, text) {
                            self.state.families.push(CachedFamily::new(id));
                        }
                    }
                }
                continue;
            }
            let families = if fallback {
                let Some(key) = self.fallbacks else { return };
                if self.state.fallback_families.is_empty() {
                    self.state.fallback_families.extend(
                        self.collection.fallback_families(key).map(CachedFamily::new),
                    );
                }
                &mut self.state.fallback_families[..]
            } else {
                let start = next;
                next = self.state.families.len();
                &mut self.state.families[start..]
            };
            for family in families {
                match &mut family.family {
                    Entry::Error => continue,
                    Entry::Ok(..) => {}
                    status @ Entry::Vacant => {
                        if let Some(info) = self.collection.family(family.id) {
                            *status = Entry::Ok(info);
                        } else {
                            *status = Entry::Error;
                            continue;
                        }
                    }
                }
                let Entry::Ok(family_info) = &family.family else {
                    continue;
                };
                let mut best_index = None;
                if let Some(font) = load_font(
                    family_info,
                    self.attributes,
                    &mut family.best,
                    fallback,
                    false,
                    self.source_cache,
                ) {
                    best_index = Some(font.family.1);
                    if f(font) == QueryStatus::Stop {
                        return;
                    }
                }
                // Don't invoke for the default font if it's the same as the
                // best match.
                // In macOS web fallback an italic face missing the glyph
                // falls through to the cascade before an upright family face.
                if best_index == Some(family_info.default_font_index())
                    || (cfg!(target_os = "macos") && !fallback
                        && matches!(self.attributes.style, crate::FontStyle::Italic)) {
                    continue;
                }
                if let Some(font) = load_font(
                    family_info,
                    self.attributes,
                    &mut family.default,
                    fallback,
                    true,
                    self.source_cache,
                ) {
                    if f(font) == QueryStatus::Stop {
                        return;
                    }
                }
            }
            if fallback {
                return;
            }
        }
    }
}

impl Drop for Query<'_> {
    fn drop(&mut self) {
        self.state.clear();
    }
}

/// Determines whether a font query operation will continue.
///
/// See [`Query::matches_with`].
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum QueryStatus {
    /// Query should continue with the next font.
    Continue,
    /// Query should stop.
    Stop,
}

/// Family descriptor for a font query.
///
/// This allows [`Query::set_families`] to
/// take a variety of family types.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub enum QueryFamily<'a> {
    /// Resolve a single symbol through CoreText only after earlier families
    /// miss. The flag requests explicit text presentation (VS15).
    #[cfg(target_vendor = "apple")]
    Symbol(char, bool),
    /// A named font family.
    Named(&'a str),
    /// An identifier for a font family.
    Id(FamilyId),
    /// A generic font family.
    Generic(GenericFamily),
}

impl<'a> From<&'a str> for QueryFamily<'a> {
    fn from(value: &'a str) -> Self {
        Self::Named(value)
    }
}

impl From<FamilyId> for QueryFamily<'static> {
    fn from(value: FamilyId) -> Self {
        Self::Id(value)
    }
}

impl From<GenericFamily> for QueryFamily<'static> {
    fn from(value: GenericFamily) -> Self {
        Self::Generic(value)
    }
}

/// Candidate font generated by a [`Query`].
#[derive(Clone, Debug)]
pub struct QueryFont {
    /// Legacy macOS web metrics apply to the selected face, not the CSS name.
    pub mac_web_ascent: bool,
    /// Family identifier and index of the font in the family font list.
    pub family: (FamilyId, usize),
    /// Blob containing the font data.
    pub blob: Blob<u8>,
    /// Index of a font in a font collection (`ttc`) file.
    pub index: u32,
    /// Synthesis suggestions for this font based on the requested attributes.
    pub synthesis: Synthesis,
    /// Data used for constructing a character map for this font.
    pub charmap_index: CharmapIndex,
}

impl QueryFont {
    /// Attempts to construct a [Charmap] for this font.
    pub fn charmap(&self) -> Option<Charmap<'_>> {
        self.charmap_index.charmap(self.blob.as_ref())
    }
}

fn load_font<'a>(
    family: &FamilyInfo,
    attributes: Attributes,
    font: &'a mut Entry<QueryFont>,
    fallback: bool,
    is_default: bool,
    source_cache: &mut SourceCache,
) -> Option<&'a QueryFont> {
    match font {
        Entry::Error => None,
        Entry::Ok(font) => Some(font),
        status @ Entry::Vacant => {
            // Set to error in case we fail. This simplifies
            // the following code.
            *status = Entry::Error;
            let family_index = if is_default {
                family.default_font_index()
            } else {
                family.match_index(attributes.width, attributes.style, attributes.weight, true)?
            };
            let font_info = family.fonts().get(family_index)?;
            let blob = font_info.load(Some(source_cache))?;
            let blob_index = font_info.index();
            let mut synthesis =
                font_info.synthesis(attributes.width, attributes.style, attributes.weight);
            // Chromium's Mac fallback path derives slant from the substitute
            // traits, separately from CSS synthesis on a matched family.
            synthesis.fallback_skew = cfg!(target_os="macos") && fallback && synthesis.skew().is_some();
            *status = Entry::Ok(QueryFont {
                mac_web_ascent: cfg!(target_os = "macos") && matches!(family.name(), "Times" | "Helvetica" | "Courier"),
                family: (family.id(), family_index),
                blob,
                index: blob_index,
                synthesis,
                charmap_index: font_info.charmap_index(),
            });
            if let Entry::Ok(font) = status {
                Some(font)
            } else {
                None
            }
        }
    }
}

#[derive(Clone)]
struct CachedFamily {
    id: FamilyId,
    family: Entry<FamilyInfo>,
    best: Entry<QueryFont>,
    default: Entry<QueryFont>,
}

impl CachedFamily {
    fn new(id: FamilyId) -> Self {
        Self {
            id,
            family: Entry::Vacant,
            best: Entry::Vacant,
            default: Entry::Vacant,
        }
    }

    fn clear_fonts(&mut self) {
        self.best = Entry::Vacant;
        self.default = Entry::Vacant;
    }
}

#[derive(Clone)]
enum Entry<T> {
    Ok(T),
    Vacant,
    Error,
}

#[cfg(all(test, target_vendor = "apple"))]
#[test]
fn symbol_lookup_waits_for_author_fonts_and_precedes_emoji() {
    let mut fonts = Collection::new(crate::CollectionOptions {
        system_fonts: false,
        ..Default::default()
    });
    let mut cache = SourceCache::default();
    let mut query = fonts.query(&mut cache);
    for text in [false, true] {
        query.set_families([
            QueryFamily::Id(FamilyId::new()),
            QueryFamily::Symbol('↗', text),
            QueryFamily::Generic(GenericFamily::Emoji),
        ]);
        // Pending families are popped in reverse storage order.
        assert_eq!(query.state.families.len(), 1);
        assert!(matches!(
            query.state.pending.as_slice(),
            [Pending::Generic(GenericFamily::Emoji), Pending::Symbol('↗', flag)] if *flag == text
        ));
    }
}

#[cfg(all(test, feature = "system"))]
#[test]
fn registered_generic_precedes_system_and_later_css_families() {
    let mut fonts = Collection::new(crate::CollectionOptions {
        system_fonts: true,
        shared: false,
    });
    let first = FamilyId::new();
    let second = FamilyId::new();
    let next = FamilyId::new();
    let mono = GenericFamily::Monospace;
    fonts.set_generic_families(mono, [first, second].into_iter());
    let mut cache = SourceCache::default();
    let mut query = fonts.query(&mut cache);
    query.set_families([QueryFamily::Generic(mono), QueryFamily::Id(next)]);
    assert_eq!(query.state.families.len(), 2);
    assert_eq!(query.state.families[0].id, first);
    assert_eq!(query.state.families[1].id, second);
    assert!(matches!(query.state.pending.as_slice(),
        [Pending::Id(id), Pending::SystemGeneric(GenericFamily::Monospace, true)] if *id == next
    ));
    // The registered IDs are deliberately vacant. On a miss, walk the
    // rest of the CSS stack once and retain it for subsequent clusters.
    query.matches_with(|_| QueryStatus::Continue);
    assert!(query.state.pending.is_empty());
    assert_eq!(query.state.families.last().unwrap().id, next);
    assert_eq!(query.state.families.iter().filter(|f| f.id == first).count(), 1);
    let count = query.state.families.len();
    query.matches_with(|_| QueryStatus::Continue);
    assert_eq!(query.state.families.len(), count);
}
