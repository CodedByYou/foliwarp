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
    bytes: std::sync::Weak<alloc::vec::Vec<u8>>,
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
                if let Some(bytes) = files[i].bytes.upgrade() {
                    let blob = Blob::new(bytes);
                    files[i].mapping = blob.downgrade();
                    return Some(blob);
                }
                files.swap_remove(i);
            }
            let blob = load_blob(path)?;
            // Match the PDF face cache limit. These entries only hold weak
            // references to immutable system fonts, including TTC files.
            if blob.len() <= 4 * 1024 * 1024 {
                if files.len() >= 8 { files.remove(0); }
                files.push(SystemFile { path: path.clone(), mapping: blob.downgrade(), bytes: std::sync::Weak::new() });
            }
            Some(blob)
        })
    }

    /// Recover immutable system bytes for a PDF face, preserving file identity.
    #[cfg(all(feature = "std", target_os = "macos"))]
    pub fn system_bytes(blob: &Blob<u8>) -> Option<Arc<alloc::vec::Vec<u8>>> {
        FILES.with_borrow_mut(|files| {
            let file = files.iter_mut().find(|f| f.mapping.id() == blob.id())?;
            let mapping = file.mapping.upgrade()?;
            if !std::ptr::eq(mapping.data(), blob.data()) { return None; }
            if let Some(owned) = file.bytes.upgrade() {
                return std::ptr::eq(owned.as_slice(), blob.data()).then_some(owned);
            }
            // A new worker can map the same system font at another address.
            // Share immutable PDF bytes on this cold path only. Keep mapping
            // identities thread-local and never pin a font after its last use.
            type Bytes = alloc::vec::Vec<u8>;
            static SHARED: Mutex<alloc::vec::Vec<std::sync::Weak<Bytes>>> =
                Mutex::new(alloc::vec::Vec::new());
            let mut shared = SHARED.lock().unwrap_or_else(|err| err.into_inner());
            let owned = shared.iter().filter_map(std::sync::Weak::upgrade)
                .find(|bytes| bytes.as_slice() == blob.data())
                .unwrap_or_else(|| {
                    let bytes = Arc::new(blob.data().to_vec());
                    shared.retain(|entry| entry.strong_count() > 0);
                    if shared.len() >= 8 { shared.remove(0); }
                    shared.push(Arc::downgrade(&bytes));
                    bytes
                });
            file.bytes = Arc::downgrade(&owned);
            Some(owned)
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
