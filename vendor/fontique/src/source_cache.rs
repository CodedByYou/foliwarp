// Copyright 2024 the Parley Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Cache for font data.

#[cfg(feature = "std")]
use super::source::SourceId;
use super::source::{SourceInfo, SourceKind};
#[cfg(feature = "std")]
use hashbrown::HashMap;
use linebender_resource_handle::Blob;
#[cfg(feature = "std")]
use linebender_resource_handle::WeakBlob;
#[cfg(feature = "std")]
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

/// Options for a [source cache].
///
/// [source cache]: SourceCache
#[derive(Copy, Clone, Default, Debug)]
pub struct SourceCacheOptions {
    #[cfg(feature = "std")]
    /// If true, the source cache will use a secondary shared cache
    /// guaranteeing that all clones will use the same backing store.
    ///
    /// This is useful for ensuring that only one copy of font data is
    /// loaded into memory in multi-threaded scenarios.
    ///
    /// The default value is `false`.
    pub shared: bool,
}

/// Cache for font data loaded from the file system.
#[derive(Clone, Default)]
pub struct SourceCache {
    #[cfg(feature = "std")]
    cache: HashMap<SourceId, Entry<Blob<u8>>>,
    #[cfg(feature = "std")]
    serial: u64,
    #[cfg(feature = "std")]
    shared: Option<Arc<Mutex<Shared>>>,
}

// The macOS system font directory is read-only. Hand a live PDF face's
// immutable storage back to the shaper instead of remapping it on each
// document. Never keep an extra strong reference, or alias a user path.
#[cfg(all(feature = "std", target_os = "macos"))]
struct SystemFile {
    path: Arc<Path>,
    mapping: WeakBlob<u8>,
    bytes: std::sync::Weak<Blob<u8>>,
}
#[cfg(all(feature = "std", target_os = "macos"))]
std::thread_local! {
    static FILES: std::cell::RefCell<alloc::vec::Vec<SystemFile>> = const { std::cell::RefCell::new(alloc::vec::Vec::new()) };
}

impl SourceCache {
    #[cfg(all(feature = "std", target_os = "macos"))]
    fn mapped_source(path: &Arc<Path>) -> Option<Blob<u8>> {
        let system = Path::new("/System/Library/Fonts");
        if path.parent() != Some(system) && path.parent() != Some(Path::new("/System/Library/Fonts/Supplemental")) {
            return load_blob(path);
        }
        FILES.with_borrow_mut(|files| {
            if let Some(i) = files.iter().position(|file| file.path == *path) {
                if let Some(blob) = files[i].mapping.upgrade() {
                    return Some(blob);
                }
                files.swap_remove(i);
            }
            let mut blob = load_blob(path)?;
            // The PDF face cache has its own size limit. The weak mapping
            // index must also identify large system collections, otherwise
            // using one glyph copies every strike into an owned buffer.
            // On a worker's first use, share the mapping itself. Creating
            // an independent view on every thread inflates process RSS.
            // The file is opened before locking. Only immutable system
            // paths qualify and no entry keeps an unused font alive.
            type Mapping = (Arc<Path>, WeakBlob<u8>);
            static LIVE: Mutex<alloc::vec::Vec<Mapping>> = Mutex::new(alloc::vec::Vec::new());
            {
                let mut live = LIVE.lock().unwrap_or_else(|err| err.into_inner());
                if let Some(saved) = live.iter().find(|(p, _)| p == path)
                    .and_then(|(_, weak)| weak.upgrade())
                {
                    blob = saved;
                } else {
                    live.retain(|(_, weak)| weak.upgrade().is_some());
                    if live.len() >= 8 { live.remove(0); }
                    live.push((path.clone(), blob.downgrade()));
                }
            }
            if files.len() >= 8 { files.remove(0); }
            files.push(SystemFile { path: path.clone(), mapping: blob.downgrade(), bytes: std::sync::Weak::new() });
            Some(blob)
        })
    }

    /// Recover immutable system bytes for a PDF face, preserving file identity.
    #[cfg(all(feature = "std", target_os = "macos"))]
    pub fn system_bytes(blob: &Blob<u8>) -> Option<Arc<Blob<u8>>> {
        FILES.with_borrow_mut(|files| {
            let file = files.iter_mut().find(|file| file.mapping.id() == blob.id())?;
            let mapping = file.mapping.upgrade()?;
            if !std::ptr::eq(mapping.data(), blob.data()) { return None; }
            if let Some(bytes) = file.bytes.upgrade() { return Some(bytes); }
            // Keep the existing read-only mapping live for the face lifetime.
            // On disk only system fonts qualify. Other fonts still get an owned copy.
            let bytes = Arc::new(mapping);
            file.bytes = Arc::downgrade(&bytes);
            Some(bytes)
        })
    }

    /// Creates an empty cache with the given [options].
    ///
    /// [options]: SourceCacheOptions
    #[cfg_attr(not(feature = "std"), allow(unused))]
    pub fn new(options: SourceCacheOptions) -> Self {
        #[cfg(feature = "std")]
        if options.shared {
            return Self {
                cache: Default::default(),
                serial: 0,
                shared: Some(Arc::new(Mutex::new(Shared::default()))),
            };
        }
        Self::default()
    }

    /// Creates an empty cache that is suitable for multi-threaded use.
    ///
    /// A cache created with this function maintains a synchronized internal
    /// store that is shared among all clones.
    ///
    /// This is the same as calling [`SourceCache::new`] with an options
    /// struct where `shared = true`.
    #[cfg(feature = "std")]
    pub fn new_shared() -> Self {
        Self {
            cache: Default::default(),
            serial: 0,
            shared: Some(Arc::new(Mutex::new(Shared::default()))),
        }
    }

    /// Returns the [blob] for the given font data, attempting to load
    /// it from the file system if not already present.
    ///
    /// Returns `None` if loading failed.
    ///
    /// [blob]: Blob
    pub fn get(&mut self, source: &SourceInfo) -> Option<Blob<u8>> {
        match &source.kind {
            SourceKind::Memory(memory) => Some(memory.clone()),
            #[cfg(feature = "std")]
            SourceKind::Path(path) => {
                use hashbrown::hash_map::Entry as HashEntry;
                match self.cache.entry(source.id()) {
                    HashEntry::Vacant(vacant) => {
                        if let Some(mut shared) =
                            self.shared.as_ref().and_then(|shared| shared.lock().ok())
                        {
                            // If we have a backing cache, try to load it there first
                            // and then propagate the result here.
                            if let Some(blob) = shared.get(source.id(), path) {
                                vacant.insert(Entry::Loaded(EntryData {
                                    font_data: blob.clone(),
                                    serial: self.serial,
                                }));
                                Some(blob)
                            } else {
                                vacant.insert(Entry::Failed);
                                None
                            }
                        } else {
                            // Otherwise, load it ourselves.
                            #[cfg(target_os = "macos")]
                            let loaded = Self::mapped_source(path);
                            #[cfg(not(target_os = "macos"))]
                            let loaded = load_blob(path);
                            if let Some(blob) = loaded {
                                vacant.insert(Entry::Loaded(EntryData {
                                    font_data: blob.clone(),
                                    serial: self.serial,
                                }));
                                Some(blob)
                            } else {
                                vacant.insert(Entry::Failed);
                                None
                            }
                        }
                    }
                    HashEntry::Occupied(mut occupied) => {
                        let entry = occupied.get_mut();
                        match entry {
                            Entry::Loaded(data) => {
                                data.serial = self.serial;
                                Some(data.font_data.clone())
                            }
                            Entry::Failed => None,
                        }
                    }
                }
            }
        }
    }

    /// Removes all cached blobs that have not been accessed in the last
    /// `max_age` times `prune` has been called.
    #[cfg_attr(not(feature = "std"), allow(unused))]
    pub fn prune(&mut self, max_age: u64, prune_failed: bool) {
        #[cfg(feature = "std")]
        {
            self.cache.retain(|_, entry| match entry {
                Entry::Failed => !prune_failed,
                Entry::Loaded(data) => self.serial.saturating_sub(data.serial) < max_age,
            });
            self.serial = self.serial.saturating_add(1);
        }
    }
}

/// Shared backing store for a font data cache.
#[cfg(feature = "std")]
#[derive(Default)]
struct Shared {
    cache: HashMap<SourceId, Entry<WeakBlob<u8>>>,
}

#[cfg(feature = "std")]
impl Shared {
    pub fn get(&mut self, id: SourceId, path: &Path) -> Option<Blob<u8>> {
        use hashbrown::hash_map::Entry as HashEntry;
        match self.cache.entry(id) {
            HashEntry::Vacant(vacant) => {
                if let Some(blob) = load_blob(path) {
                    vacant.insert(Entry::Loaded(EntryData {
                        font_data: blob.clone().downgrade(),
                        serial: 0,
                    }));
                    Some(blob)
                } else {
                    vacant.insert(Entry::Failed);
                    None
                }
            }
            HashEntry::Occupied(mut occupied) => {
                let entry = occupied.get_mut();
                match entry {
                    Entry::Loaded(data) => {
                        if let Some(blob) = data.font_data.upgrade() {
                            // The weak ref is still valid.
                            Some(blob)
                        } else if let Some(blob) = load_blob(path) {
                            // Otherwise, try to reload it.
                            data.font_data = blob.downgrade();
                            Some(blob)
                        } else {
                            // We failed for some reason.. don't try again.
                            *entry = Entry::Failed;
                            None
                        }
                    }
                    Entry::Failed => None,
                }
            }
        }
    }
}

#[cfg(feature = "std")]
#[derive(Clone, Default)]
enum Entry<T> {
    Loaded(EntryData<T>),
    #[default]
    Failed,
}

#[cfg(feature = "std")]
#[derive(Clone)]
struct EntryData<T> {
    font_data: T,
    serial: u64,
}

#[cfg(feature = "std")]
pub(crate) fn load_blob(path: &Path) -> Option<Blob<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mapped = unsafe { memmap2::Mmap::map(&file).ok()? };
    Some(Blob::new(Arc::new(mapped)))
}

#[cfg(all(test, feature = "std", target_os = "macos"))]
#[test]
fn large_system_collection_reuses_the_original_mapping() {
    // Do not require a particular macOS font set or bundle a large fixture.
    let Some(path) = std::fs::read_dir("/System/Library/Fonts")
        .into_iter()
        .flatten()
        .flatten()
        .map(|file| file.path())
        .find(|p| {
            p.extension().is_some_and(|ext| ext == "ttc")
                && p.metadata().is_ok_and(|m| m.len() > 4 * 1024 * 1024)
        })
    else {
        return;
    };
    let blob = SourceCache::mapped_source(&Arc::from(path)).unwrap();
    let first = SourceCache::system_bytes(&blob).unwrap();
    let second = SourceCache::system_bytes(&blob).unwrap();
    assert!(std::ptr::eq(blob.data(), first.data()));
    assert!(Arc::ptr_eq(&first, &second));
    let weak = Arc::downgrade(&first);
    drop((first, second));
    assert!(weak.upgrade().is_none());
}
