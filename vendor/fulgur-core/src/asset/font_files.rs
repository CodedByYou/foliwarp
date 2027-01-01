//! Load a set of local fonts once, preserving the caller's fallback order.
use super::{
    AssetBundle, Error, FontFormat, MAX_DECODED_FONT_BYTES, Result, decode_woff2,
    detect_font_format, read_file_capped, woff2_declared_sfnt_size,
};
use std::path::Path;

const MAX_LANES: usize = 4;
const MIN_COMPRESSED: usize = 32 * 1024;
const MAX_COMPRESSED: usize = 1024 * 1024;
const MAX_DECLARED: usize = 4 * 1024 * 1024;

impl AssetBundle {
    /// Load trusted local font files in order. Independent WOFF2 streams may
    /// decode on scoped threads. All workers finish before return.
    /// Mapped system fonts retain a read handle for the lifetime of the view.
    /// Clone the resulting bundle for subsequent documents.
    pub fn from_font_files<P: AsRef<Path>>(paths: impl IntoIterator<Item = P>) -> Result<Self> {
        let mut bundle = Self::new();
        let mut pending = Vec::new();
        let mut reserved = 0usize;
        let mut lanes = None;
        for path in paths {
            let file = path.as_ref();
            #[cfg(all(windows, target_arch = "x86_64", feature = "mapped-system-fonts"))]
            if let Some(program) = super::mapped::system_font(file) {
                bundle.flush_fonts(&mut pending, lanes.unwrap_or(1))?;
                reserved = 0;
                let charge = crate::STRING_ENTRY_OVERHEAD_BYTES + program.len();
                bundle.check_font_budget(charge)
                    .map_err(|e| Error::Asset(format!("{}: {e}", file.display())))?;
                bundle.store_program(program, charge)?;
                continue;
            }
            let data = read_file_capped(file, MAX_DECODED_FONT_BYTES, "font file")
                .map_err(|e| Error::Asset(format!("{}: {e}", file.display())))?;
            // Keep raw fonts, tiny inputs and large decodes on the normal path.
            // A header only influences scheduling. Validate actual bytes at commit.
            let charge = if detect_font_format(&data) == FontFormat::Woff2
                && (MIN_COMPRESSED..=MAX_COMPRESSED).contains(&data.len())
            {
                woff2_declared_sfnt_size(&data)
                    .ok()
                    .filter(|&size| size <= MAX_DECLARED)
                    .map(|size| size + crate::STRING_ENTRY_OVERHEAD_BYTES)
            } else {
                None
            };
            if let Some(size) = charge
                && bundle.check_font_budget(reserved + size).is_ok()
            {
                pending.push((path, data));
                reserved += size;
                if pending.len() < 2 {
                    continue;
                }
                let width = *lanes.get_or_insert_with(|| {
                    std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_LANES))
                });
                if pending.len() < width {
                    continue;
                }
            } else {
                bundle.flush_fonts(&mut pending, lanes.unwrap_or(1))?;
                bundle
                    .add_font_bytes(data)
                    .map_err(|e| Error::Asset(format!("{}: {e}", file.display())))?;
                reserved = 0;
                continue;
            }
            bundle.flush_fonts(&mut pending, lanes.unwrap_or(1))?;
            reserved = 0;
        }
        bundle.flush_fonts(&mut pending, lanes.unwrap_or(1))?;
        Ok(bundle)
    }

    /// Coalesce identical owned font programs across native renderer handles.
    /// Call after file reads, decoding and budget checks. Slots are only a
    /// hint: a matching path, file length or font name never proves identity.
    #[doc(hidden)]
    pub fn share_file_fonts(&mut self) {
        use std::sync::{Arc, Mutex, Weak};
        // Weak slots keep no program alive. Only handle construction touches
        // them, never layout, shaping or rendering. Races may miss a reuse.
        static SLOTS: [Mutex<Weak<super::RegisteredFont>>; 16] =
            [const { Mutex::new(Weak::new()) }; 16];
        for (font, slot) in self.fonts.iter_mut().zip(&SLOTS) {
            // Do not fault in a mapped system collection to compare bytes.
            #[cfg(all(windows, target_arch = "x86_64", feature = "mapped-system-fonts"))]
            if font.is_mapped() {
                continue;
            }
            if font.len() > 4 * 1024 * 1024 {
                continue;
            }
            let previous = slot.lock().ok().and_then(|weak| weak.upgrade());
            if let Some(previous) = previous
                && previous.as_slice() == font.as_slice()
            {
                *font = previous;
            } else if let Ok(mut weak) = slot.lock() {
                *weak = Arc::downgrade(font);
            }
        }
    }

    fn flush_fonts<P: AsRef<Path>>(
        &mut self,
        files: &mut Vec<(P, Vec<u8>)>,
        lanes: usize,
    ) -> Result<()> {
        if files.len() < 2 || lanes == 1 {
            for (path, data) in files.drain(..) {
                self.add_font_bytes(data)
                    .map_err(|e| Error::Asset(format!("{}: {e}", path.as_ref().display())))?;
            }
            return Ok(());
        }
        let results = std::thread::scope(|scope| {
            // Use the calling thread as one lane. Fall back to it on spawn failure.
            let mut jobs = Vec::with_capacity(files.len());
            for (_, data) in files.iter().take(files.len() - 1) {
                jobs.push(
                    std::thread::Builder::new()
                        .spawn_scoped(scope, move || decode_woff2(data))
                        .ok(),
                );
            }
            let last = decode_woff2(&files.last().unwrap().1);
            let mut decoded = Vec::with_capacity(files.len());
            for (job, (_, data)) in jobs.into_iter().zip(files.iter()) {
                decoded.push(match job {
                    Some(job) => job
                        .join()
                        .unwrap_or_else(|_| Err(Error::WoffDecode("font worker panicked".into()))),
                    None => decode_woff2(data),
                });
            }
            decoded.push(last);
            decoded
        });
        for ((path, _), result) in files.drain(..).zip(results) {
            result
                .and_then(|bytes| self.try_push_font(bytes))
                .map_err(|e| Error::Asset(format!("{}: {e}", path.as_ref().display())))?;
        }
        Ok(())
    }
}
