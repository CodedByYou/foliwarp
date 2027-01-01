// Copyright 2024 the Parley Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Support for working with font collections.

mod query;

pub use query::{Query, QueryFamily, QueryFont, QueryStatus};

use crate::font::FontInfoOverride;

use super::SourceCache;

use super::{
    Blob, GenericFamily, Script,
    attributes::{FontStyle, FontWeight, FontWidth},
    backend::SystemFonts,
    fallback::{FallbackKey, FallbackMap},
    family::{FamilyId, FamilyInfo},
    family_name::{FamilyName, FamilyNameMap},
    font::FontInfo,
    generic::GenericFamilyMap,
    source::{SourceId, SourceInfo, SourceKind},
};
use alloc::{string::String, sync::Arc, vec::Vec};
use core::sync::atomic::AtomicU64;
use hashbrown::HashMap;
use read_fonts::types::NameId;
#[cfg(feature = "std")]
use std::sync::{Mutex, atomic::Ordering};

type RegisteredFamilies = HashMap<FamilyId, (FamilyName, Vec<FontInfo>)>;

type FamilyMap = HashMap<FamilyId, Option<FamilyInfo>>;

/// Options for a [font collection](Collection).
#[derive(Copy, Clone, Debug)]
pub struct CollectionOptions {
    /// If true, the font collection will use a secondary shared store
    /// guaranteeing that any changes to the collection will be
    /// visible to all clones.
    ///
    /// If the font collection will be used by a single thread, this is
    /// pure overhead and should be disabled.
    ///
    /// The default value is `false`.
    pub shared: bool,

    /// If true, the font collection will provide access to system fonts
    /// using platform specific APIs.
    ///
    /// The default value is `true`.
    pub system_fonts: bool,
}

impl Default for CollectionOptions {
    fn default() -> Self {
        Self {
            shared: false,
            system_fonts: true,
        }
    }
}

/// Collection of fonts.
#[derive(Clone)]
pub struct Collection {
    inner: Inner,
    query_state: query::QueryState,
    /// Use browser standard-family fallback for unresolved CSS stacks.
    pub web_fallback: bool,
}

impl Collection {
    /// Creates a new collection with the given options.
    ///
    /// If `fontique` was compiled with the `"system"` feature and
    /// [`CollectionOptions::system_fonts`] was set to `true` when
    /// creating this collection, then it will register the fonts
    /// available on the system.
    ///
    /// Additional fonts can be registered via [`Collection::register_fonts`]
    /// and providing it with the data for those fonts.
    pub fn new(options: CollectionOptions) -> Self {
        Self {
            inner: Inner::new(options),
            query_state: Default::default(),
            web_fallback: false,
        }
    }

    /// Returns an iterator over all available family names in the collection.
    ///
    /// If `fontique` was compiled with the `"system"` feature, then it will
    /// include system fonts after the registered fonts.
    pub fn family_names(&mut self) -> impl Iterator<Item = &str> + '_ + Clone {
        self.inner.family_names()
    }

    /// Resolve a registered family without enumerating the host's fonts.
    /// A miss may still be resolved by the platform at query time.
    pub fn registered_family_id(&mut self, name: &str) -> Option<FamilyId> {
        self.inner.sync_shared();
        self.inner.data.family_names.get(name).map(|face| face.id())
    }

    /// Returns the family identifier for the given family name.
    pub fn family_id(&mut self, name: &str) -> Option<FamilyId> {
        self.inner.family_id(name)
    }

    /// Returns the family name for the given family identifier.
    pub fn family_name(&mut self, id: FamilyId) -> Option<&str> {
        self.inner.family_name(id)
    }

    /// Returns the family object for the given family identifier.
    pub fn family(&mut self, id: FamilyId) -> Option<FamilyInfo> {
        self.inner.family(id)
    }

    /// Returns the family object for the given name.
    pub fn family_by_name(&mut self, name: &str) -> Option<FamilyInfo> {
        self.inner.family_by_name(name)
    }

    /// Returns an iterator over the family identifiers for the given
    /// generic family.
    pub fn generic_families(
        &mut self,
        family: GenericFamily,
    ) -> impl Iterator<Item = FamilyId> + '_ + Clone {
        self.inner.generic_families(family)
    }

    /// Replaces the set of family identifiers associated with the given generic
    /// family.
    pub fn set_generic_families(
        &mut self,
        generic: GenericFamily,
        families: impl Iterator<Item = FamilyId>,
    ) {
        self.inner.set_generic_families(generic, families);
    }

    /// Appends the set of family identifiers to the given generic family.
    pub fn append_generic_families(
        &mut self,
        generic: GenericFamily,
        families: impl Iterator<Item = FamilyId>,
    ) {
        self.inner.append_generic_families(generic, families);
    }

    /// Returns an iterator over the fallback families for the given
    /// key.
    pub fn fallback_families(
        &mut self,
        key: impl Into<FallbackKey>,
    ) -> impl Iterator<Item = FamilyId> + '_ + Clone {
        self.inner.fallback_families(key)
    }

    /// Replaces the set of family identifiers associated with the fallback
    /// key.
    pub fn set_fallbacks(
        &mut self,
        key: impl Into<FallbackKey>,
        families: impl Iterator<Item = FamilyId>,
    ) -> bool {
        self.inner.set_fallbacks(key, families)
    }

    /// Appends the set of family identifiers to the given fallback key.
    pub fn append_fallbacks(
        &mut self,
        key: impl Into<FallbackKey>,
        families: impl Iterator<Item = FamilyId>,
    ) -> bool {
        self.inner.append_fallbacks(key, families)
    }

    /// Returns an object for selecting fonts from this collection.
    pub fn query<'a>(&'a mut self, source_cache: &'a mut SourceCache) -> Query<'a> {
        Query::new(self, source_cache)
    }

    /// Construct an unshared catalog in one pass. Each family is finalized
    /// only after all files have contributed their faces, in source order.
    /// Report single-face inputs separately for generic-family selection.
    pub fn from_blobs(
        system_fonts: bool,
        sources: impl IntoIterator<Item = Blob<u8>>,
        mut single: impl FnMut(FamilyId, &FontInfo, &[u8]),
    ) -> Self {
        let mut collection = Self::new(CollectionOptions { shared: false, system_fonts });
        let data = Arc::make_mut(&mut collection.inner.data);
        let mut families = RegisteredFamilies::new();
        for blob in sources {
            if let Some(id) = data.collect_faces(&blob, None, &mut families) {
                let face = families[&id].1.last().unwrap();
                single(id, face, blob.as_ref());
            }
        }
        data.families.reserve(families.len());
        for (id, (name, faces)) in families {
            data.families.insert(id, Some(FamilyInfo::new(name, faces)));
        }
        collection
    }

    /// Registers all fonts that exist in the given data.
    ///
    /// Returns a list of pairs each containing the family identifier and fonts
    /// added to that family.
    ///
    /// Optionally, you can override various aspects of the font's metadata.
    pub fn register_fonts(
        &mut self,
        data: Blob<u8>,
        info_override: Option<FontInfoOverride<'_>>,
    ) -> Vec<(FamilyId, Vec<FontInfo>)> {
        self.inner.register_fonts(data, info_override)
    }

    /// Unregisters the font with the given attributes from the given family.
    ///
    /// Returns true if a font was removed from the family, false otherwise.
    pub fn unregister_font(
        &mut self,
        family: FamilyId,
        width: FontWidth,
        style: FontStyle,
        weight: FontWeight,
    ) -> bool {
        self.inner.unregister_font(family, width, style, weight)
    }

    /// Clears this collection. Un-registers all fonts previously registered via
    /// [`Self::register_fonts`], and unsets all previously-set generic families
    /// and fallbacks. This will not remove any system fonts.
    pub fn clear(&mut self) {
        self.inner.clear();
    }
}

impl Default for Collection {
    fn default() -> Self {
        Self::new(Default::default())
    }
}

/// Collection of fonts.
#[derive(Clone)]
struct Inner {
    system: Option<System>,
    // Registered faces and their indexes are immutable until a document
    // registers its own fonts, changes fallback rules or discovers a face.
    data: Arc<CommonData>,
    #[allow(unused)]
    shared: Option<Arc<Shared>>,
    #[allow(unused)]
    shared_version: u64,
    fallback_cache: FallbackCache,
}

impl Inner {
    /// Creates a new collection with the given options.
    pub fn new(options: CollectionOptions) -> Self {
        let system = options.system_fonts.then(System::new);
        let shared = options.shared.then(|| Arc::new(Shared::default()));
        Self {
            system,
            data: Arc::default(),
            shared,
            shared_version: 0,
            fallback_cache: Default::default(),
        }
    }

    /// Returns an iterator over all available family names in the collection.
    ///
    /// This includes both system and registered fonts.
    pub fn family_names(&mut self) -> impl Iterator<Item = &str> + '_ + Clone {
        self.sync_shared();
        FamilyNames {
            ours: self.data.family_names.iter(),
            system: self.system.as_ref().map(|sys| sys.family_names.iter()),
        }
        .map(|name| name.name())
    }

    /// Returns the family identifier for the given family name.
    pub fn family_id(&mut self, name: &str) -> Option<FamilyId> {
        self.sync_shared();
        self.data
            .family_names
            .get(name)
            .or_else(|| {
                self.system
                    .as_ref()
                    .and_then(|sys| sys.family_names.get(name))
            })
            .map(|n| n.id())
    }

    /// Returns the family name for the given family identifier.
    pub fn family_name(&mut self, id: FamilyId) -> Option<&str> {
        self.sync_shared();
        self.data
            .family_names
            .get_by_id(id)
            .or_else(|| {
                self.system
                    .as_ref()
                    .and_then(|sys| sys.family_names.get_by_id(id))
            })
            .map(|name| name.name())
    }

    /// Returns the family object for the given family identifier.
    pub fn family(&mut self, id: FamilyId) -> Option<FamilyInfo> {
        self.sync_shared();
        if let Some(family) = self.data.families.get(&id) {
            family.as_ref().cloned()
        } else {
            #[cfg(feature = "system")]
            if let Some(system) = &self.system {
                #[cfg(target_os = "macos")]
                let system = system.for_id(id);
                let family = system.fonts.lock().unwrap().family(id);
                Arc::make_mut(&mut self.data).families.insert(id, family.clone());
                family
            } else {
                None
            }
            #[cfg(not(feature = "system"))]
            {
                None
            }
        }
    }

    /// Returns the family object for the given name.
    pub fn family_by_name(&mut self, name: &str) -> Option<FamilyInfo> {
        if let Some(id) = self.family_id(name) {
            self.family(id)
        } else {
            None
        }
    }

    /// Returns an iterator over the family identifiers for the given
    /// generic family.
    pub fn generic_families(
        &mut self,
        family: GenericFamily,
    ) -> impl Iterator<Item = FamilyId> + '_ + Clone {
        self.query_generics(family, false)
    }

    fn query_generics(
        &mut self,
        family: GenericFamily,
        _primary: bool,
    ) -> GenericFamilies<core::iter::Copied<core::slice::Iter<'_, FamilyId>>> {
        self.sync_shared();
        GenericFamilies {
            ours: self.data.generic_families.get(family).iter().copied(),
            system: self
                .system
                .as_ref()
                .map(|sys| {
                    #[cfg(all(target_os = "macos", feature = "system"))]
                    let sys = if _primary { sys.for_generic(family) } else { sys };
                    sys.generic_families.get(family).iter().copied()
                }),
        }
    }

    /// Replaces the set of family identifiers associated with the given generic
    /// family.
    pub fn set_generic_families(
        &mut self,
        generic: GenericFamily,
        families: impl Iterator<Item = FamilyId>,
    ) {
        self.sync_shared();
        #[cfg(feature = "std")]
        if let Some(shared) = &self.shared {
            shared
                .data
                .lock()
                .unwrap()
                .generic_families
                .set(generic, families);
            shared.bump_version();
        } else {
            Arc::make_mut(&mut self.data).generic_families.set(generic, families);
        }
        #[cfg(not(feature = "std"))]
        Arc::make_mut(&mut self.data).generic_families.set(generic, families);
    }

    /// Appends the set of family identifiers to the given generic family.
    pub fn append_generic_families(
        &mut self,
        generic: GenericFamily,
        families: impl Iterator<Item = FamilyId>,
    ) {
        self.sync_shared();
        #[cfg(feature = "std")]
        if let Some(shared) = &self.shared {
            shared
                .data
                .lock()
                .unwrap()
                .generic_families
                .append(generic, families);
            shared.bump_version();
        } else {
            Arc::make_mut(&mut self.data).generic_families.append(generic, families);
        }
        #[cfg(not(feature = "std"))]
        Arc::make_mut(&mut self.data).generic_families.append(generic, families);
    }

    /// Returns an iterator over the fallback families for the given
    /// key.
    pub fn fallback_families(
        &mut self,
        key: impl Into<FallbackKey>,
    ) -> impl Iterator<Item = FamilyId> + '_ + Clone {
        let selector = key.into();
        let script = selector.script();
        let lang_key = selector.locale();
        if self.fallback_cache.script != Some(script) || self.fallback_cache.language != lang_key {
            self.sync_shared();
            self.fallback_cache.reset();
            #[cfg(feature = "system")]
            if let Some(families) = self.data.fallbacks.get(selector) {
                self.fallback_cache.set(script, lang_key, families);
            } else if let Some(system) = self.system.as_ref() {
                // Some platforms don't need mut System
                #[allow(unused_mut)]
                let mut system = system.fonts.lock().unwrap();
                if let Some(family) = system.fallback(selector) {
                    Arc::make_mut(&mut self.data).fallbacks.set(selector, core::iter::once(family));
                    self.fallback_cache.set(script, lang_key, &[family]);
                }
            }
            #[cfg(not(feature = "system"))]
            if let Some(families) = self.data.fallbacks.get(selector) {
                self.fallback_cache.set(script, lang_key, families);
            }
        }
        self.fallback_cache.families.iter().copied()
    }

    /// Replaces the set of family identifiers associated with the fallback
    /// key.
    pub fn set_fallbacks(
        &mut self,
        key: impl Into<FallbackKey>,
        families: impl Iterator<Item = FamilyId>,
    ) -> bool {
        self.sync_shared();
        #[cfg(feature = "std")]
        if let Some(shared) = &self.shared {
            let result = shared.data.lock().unwrap().fallbacks.set(key, families);
            shared.bump_version();
            result
        } else {
            Arc::make_mut(&mut self.data).fallbacks.set(key, families)
        }
        #[cfg(not(feature = "std"))]
        Arc::make_mut(&mut self.data).fallbacks.set(key, families)
    }

    /// Appends the set of family identifiers to the given fallback key.
    pub fn append_fallbacks(
        &mut self,
        key: impl Into<FallbackKey>,
        families: impl Iterator<Item = FamilyId>,
    ) -> bool {
        self.sync_shared();
        #[cfg(feature = "std")]
        if let Some(shared) = &self.shared {
            let result = shared.data.lock().unwrap().fallbacks.append(key, families);
            shared.bump_version();
            result
        } else {
            Arc::make_mut(&mut self.data).fallbacks.append(key, families)
        }
        #[cfg(not(feature = "std"))]
        Arc::make_mut(&mut self.data).fallbacks.append(key, families)
    }

    /// Registers all fonts that exist in the given data.
    ///
    /// Returns a list of pairs each containing the family identifier and fonts
    /// added to that family.
    pub fn register_fonts(
        &mut self,
        data: Blob<u8>,
        info_override: Option<FontInfoOverride<'_>>,
    ) -> Vec<(FamilyId, Vec<FontInfo>)> {
        #[cfg(feature = "std")]
        if let Some(shared) = &self.shared {
            let result = shared
                .data
                .lock()
                .unwrap()
                .register_fonts(data, info_override);
            shared.bump_version();
            result
        } else {
            Arc::make_mut(&mut self.data).register_fonts(data, info_override)
        }
        #[cfg(not(feature = "std"))]
        Arc::make_mut(&mut self.data).register_fonts(data, info_override)
    }

    /// Unregisters the font with the given attributes from the given family.
    ///
    /// Returns true if a font was removed from the family, false otherwise.
    pub fn unregister_font(
        &mut self,
        family: FamilyId,
        width: FontWidth,
        style: FontStyle,
        weight: FontWeight,
    ) -> bool {
        #[cfg(feature = "std")]
        if let Some(shared) = &self.shared {
            let result = shared
                .data
                .lock()
                .unwrap()
                .unregister_font(family, width, style, weight);
            shared.bump_version();
            result.is_some()
        } else {
            Arc::make_mut(&mut self.data)
                .unregister_font(family, width, style, weight)
                .is_some()
        }
        #[cfg(not(feature = "std"))]
        Arc::make_mut(&mut self.data)
            .unregister_font(family, width, style, weight)
            .is_some()
    }

    /// Clears this collection. Un-registers all fonts previously registered via
    /// [`Self::register_fonts`], and unsets all previously-set generic families
    /// and fallbacks. This will not remove any system fonts.
    pub fn clear(&mut self) {
        #[cfg(feature = "std")]
        if let Some(shared) = &self.shared {
            shared.data.lock().unwrap().clear();
            shared.bump_version();
        }
        self.data = Arc::default();
    }

    fn sync_shared(&mut self) {
        #[cfg(feature = "std")]
        if let Some(shared) = &self.shared {
            let version = shared.version.load(Ordering::Acquire);
            if self.shared_version != version {
                // This is an ugly deep copy, but the assumption is that
                // modifications to font collections are fairly rare.
                // If this becomes a problem, do more fine grained tracking
                // of changes.
                self.data = Arc::new(shared.data.lock().unwrap().clone());
                self.shared_version = version;
                self.fallback_cache.reset();
            }
        }
    }
}

#[derive(Clone)]
struct FamilyNames<I> {
    ours: I,
    system: Option<I>,
}

impl<'a, I> Iterator for FamilyNames<I>
where
    I: Iterator<Item = &'a FamilyName> + 'a,
{
    type Item = &'a FamilyName;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(ours) = self.ours.next() {
            return Some(ours);
        }
        self.system.as_mut()?.next()
    }
}

#[derive(Clone)]
struct GenericFamilies<I> {
    ours: I,
    system: Option<I>,
}

impl<I> Iterator for GenericFamilies<I>
where
    I: Iterator<Item = FamilyId>,
{
    type Item = FamilyId;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(ours) = self.ours.next() {
            return Some(ours);
        }
        self.system.as_mut()?.next()
    }
}

#[derive(Clone, Default)]
struct FallbackCache {
    script: Option<Script>,
    language: Option<&'static str>,
    families: Vec<FamilyId>,
}

impl FallbackCache {
    fn reset(&mut self) {
        self.script = None;
        self.language = None;
        self.families.clear();
    }

    fn set(&mut self, script: Script, language: Option<&'static str>, families: &[FamilyId]) {
        self.script = Some(script);
        self.language = language;
        self.families.clear();
        self.families.extend_from_slice(families);
    }
}

// Registered families take precedence. Only open the host font catalog
// when a query reaches it. Clones keep the same catalog and family IDs.
#[cfg(feature = "system")]
#[derive(Clone)]
struct System(Arc<SystemCache>);

#[cfg(feature = "system")]
#[derive(Default)]
struct SystemCache {
    all: std::sync::OnceLock<SystemData>,
    #[cfg(target_os = "macos")]
    common: std::sync::OnceLock<Option<SystemData>>,
}

#[cfg(feature = "system")]
impl System {
    // The installed fonts belong to the process. Opening them again for every
    // worker thread costs more than a short document.
    fn new() -> Self {
        static INSTALLED: std::sync::OnceLock<Arc<SystemCache>> = std::sync::OnceLock::new();
        Self(INSTALLED.get_or_init(Arc::default).clone())
    }

    #[cfg(target_os = "macos")]
    fn for_generic(&self, family: GenericFamily) -> &SystemData {
        if self.0.all.get().is_none() && matches!(family,
            GenericFamily::SansSerif | GenericFamily::Serif | GenericFamily::Monospace)
        {
            if let Some(common) = self.0.common.get_or_init(|| {
                SystemFonts::common().map(SystemData::from_fonts)
            }) {
                return common;
            }
        }
        self
    }

    #[cfg(target_os = "macos")]
    fn for_id(&self, id: FamilyId) -> &SystemData {
        // After discovery expands, prefer the full face list for any ID
        // it owns. Retain support for an earlier ID from a concurrent query.
        if let Some(all) = self.0.all.get() {
            if all.family_names.get_by_id(id).is_some() {
                return all;
            }
        }
        if let Some(common) = self.0.common.get().and_then(Option::as_ref) {
            if common.family_names.get_by_id(id).is_some() {
                return common;
            }
        }
        self
    }
}

#[cfg(feature = "system")]
impl core::ops::Deref for System {
    type Target = SystemData;
    fn deref(&self) -> &Self::Target {
        self.0.all.get_or_init(|| {
            #[cfg(target_os = "macos")]
            let fonts = SystemFonts::complete(self.0.common.get()
                .and_then(Option::as_ref).map(|v| v.family_names.as_ref()));
            #[cfg(not(target_os = "macos"))]
            let fonts = SystemFonts::new();
            SystemData::from_fonts(fonts)
        })
    }
}

#[cfg(not(feature = "system"))]
type System = SystemData;

/// Data taken from the system font collection.
#[derive(Clone)]
struct SystemData {
    #[cfg(feature = "system")]
    fonts: Arc<Mutex<SystemFonts>>,
    family_names: Arc<FamilyNameMap>,
    generic_families: Arc<GenericFamilyMap>,
}

impl SystemData {
    #[cfg(not(feature = "system"))]
    fn new() -> Self { Self::from_fonts(SystemFonts::new()) }

    fn from_fonts(fonts: SystemFonts) -> Self {
        let family_names = fonts.name_map.clone();
        let generic_families = fonts.generic_families.clone();
        #[cfg(feature = "system")]
        let fonts = Arc::new(Mutex::new(fonts));
        Self {
            #[cfg(feature = "system")]
            fonts,
            family_names,
            generic_families,
        }
    }
}

/// Common data for base and shared collections.
#[derive(Clone, Default)]
struct CommonData {
    family_names: FamilyNameMap,
    families: FamilyMap,
    generic_families: GenericFamilyMap,
    fallbacks: FallbackMap,
}

impl CommonData {
    fn register_fonts(
        &mut self,
        data: Blob<u8>,
        info_override: Option<FontInfoOverride<'_>>,
    ) -> Vec<(FamilyId, Vec<FontInfo>)> {
        let mut families = RegisteredFamilies::new();
        self.collect_faces(&data, info_override, &mut families);
        for (id, (name, fonts)) in &families {
            if let Some(Some(family)) = self.families.get_mut(id) {
                let new_fonts = family.fonts().iter().chain(fonts).cloned();
                *family = FamilyInfo::new(name.clone(), new_fonts);
            } else {
                let family = FamilyInfo::new(name.clone(), fonts.iter().cloned());
                self.families.insert(*id, Some(family));
            }
        }
        families
            .into_iter()
            .map(|(id, (_, fonts))| (id, fonts))
            .collect()
    }

    fn collect_faces(
        &mut self,
        data: &Blob<u8>,
        info_override: Option<FontInfoOverride<'_>>,
        families: &mut RegisteredFamilies,
    ) -> Option<FamilyId> {
        let mut count = 0usize;
        let mut last = None;
        let mut family_name = String::default();
        let data_id = SourceId::new();
        super::scan::scan_memory(data.as_ref(), |scanned_font| {
            family_name.clear();

            let family_name =
                if let Some(override_family_name) = info_override.and_then(|o| o.family_name) {
                    override_family_name
                } else {
                    let family_chars = scanned_font
                        .english_or_first_name(NameId::TYPOGRAPHIC_FAMILY_NAME)
                        .or_else(|| scanned_font.english_or_first_name(NameId::FAMILY_NAME))
                        .map(|name| name.chars());
                    let Some(family_chars) = family_chars else {
                        return;
                    };
                    family_name.extend(family_chars);
                    &family_name
                };

            if family_name.is_empty() {
                return;
            }
            let data = SourceInfo {
                id: data_id,
                kind: SourceKind::Memory(data.clone()),
            };
            let Some(mut font) =
                FontInfo::from_font_ref(&scanned_font.font, data, scanned_font.index)
            else {
                return;
            };

            if let Some(info_override) = info_override.as_ref() {
                font.apply_override(info_override);
            }

            let name = self.family_names.get_or_insert(family_name);
            count += 1;
            last = Some(name.id());
            families
                .entry(name.id())
                .or_insert_with(|| (name, Vec::with_capacity(1)))
                .1
                .push(font);
        });
        last.filter(|_| count == 1)
    }

    fn unregister_font(
        &mut self,
        family: FamilyId,
        width: FontWidth,
        style: FontStyle,
        weight: FontWeight,
    ) -> Option<()> {
        let family_name = self.family_names.get_by_id(family)?;
        let family = self.families.get_mut(&family)?.as_mut()?;

        let new_fonts = family
            .fonts()
            .iter()
            .filter(|f| f.width() != width || f.style() != style || f.weight() != weight)
            .cloned();
        *family = FamilyInfo::new(family_name.clone(), new_fonts);

        Some(())
    }

    fn clear(&mut self) {
        *self = Default::default();
    }
}

/// Synchronized shared collection data.
#[derive(Default)]
struct Shared {
    #[allow(unused)]
    version: AtomicU64,
    #[cfg(feature = "std")]
    #[allow(unused)]
    data: Mutex<CommonData>,
}

impl Shared {
    #[cfg(feature = "std")]
    fn bump_version(&self) {
        self.version.fetch_add(1, Ordering::Release);
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn batch_preserves_duplicate_face_order_and_skips_invalid_sources() {
        let data = include_bytes!("../../../../tests/support/pairs.ttf");
        let first = Blob::new(Arc::new(data.to_vec()));
        let last = Blob::new(Arc::new(data.to_vec()));
        let bad = Blob::new(Arc::new(Vec::<u8>::new()));
        let sources = [first, bad, last];
        let mut names = Vec::new();
        let mut fonts = Collection::from_blobs(false, sources.iter().cloned(), |id, _, bytes| {
            names.push(id);
            assert_eq!(bytes, data);
        });
        assert_eq!(names.len(), 2);
        assert_eq!(names[0], names[1]);
        let got = fonts.family(names[0]).unwrap();
        assert_eq!(got.fonts().len(), 2);
        for (face, input) in got.fonts().iter().zip([&sources[0], &sources[2]]) {
            let SourceKind::Memory(blob) = face.source().kind() else { panic!() };
            assert_eq!(blob.id(), input.id());
        }
        assert_eq!(got.default_font_index(), 0);
    }

    #[test]
    fn document_clone_detaches_only_on_write() {
        let mut base = Collection::new(CollectionOptions { system_fonts: false, shared: false });
        let family = FamilyId::new();
        let mono = GenericFamily::Monospace;
        base.set_generic_families(mono, core::iter::once(family));
        let mut doc = base.clone();
        assert_eq!(doc.generic_families(mono).next(), Some(family));
        assert!(Arc::ptr_eq(&doc.inner.data, &base.inner.data));
        let local = FamilyId::new();
        doc.set_generic_families(mono, core::iter::once(local));
        assert!(!Arc::ptr_eq(&doc.inner.data, &base.inner.data));
        assert_eq!(doc.generic_families(mono).next(), Some(local));
        doc.clear();
        assert_eq!(doc.generic_families(mono).next(), None);
        assert_eq!(base.generic_families(mono).next(), Some(family));
    }

    #[cfg(feature = "std")]
    #[test]
    fn explicitly_shared_collections_still_propagate_updates() {
        let mut first = Collection::new(CollectionOptions { system_fonts: false, shared: true });
        let mut second = first.clone();
        let family = FamilyId::new();
        first.set_generic_families(GenericFamily::Serif, core::iter::once(family));
        assert_eq!(second.generic_families(GenericFamily::Serif).next(), Some(family));
        second.clear();
        assert_eq!(first.generic_families(GenericFamily::Serif).next(), None);
    }
}
