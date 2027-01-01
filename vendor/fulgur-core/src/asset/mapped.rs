//! Borrow read-only system font pages. Arbitrary user paths and compressed
//! fonts still use the bounded, owned read in font_files.
use super::MAX_DECODED_FONT_BYTES;
use std::fs::{File, OpenOptions};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemWindowsDirectoryW(buffer: *mut u16, size: u32) -> u32;
}

fn system_directory() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let mut buf = [0u16; 260];
        // SAFETY: the API accepts the buffer length in UTF-16 units.
        let n = unsafe { GetSystemWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if n == 0 || n >= buf.len() {
            return None;
        }
        Some(PathBuf::from(String::from_utf16(&buf[..n]).ok()?).join("Fonts"))
    })
    .as_deref()
}

/// Keep a single thin Arc in each glyph run. Only the shared backing
/// object needs to know which storage owns the font.
#[derive(Debug)]
pub struct RegisteredFont(Storage);

#[derive(Debug)]
enum Storage {
    Owned(Vec<u8>),
    Installed(SystemFace),
}

impl From<Vec<u8>> for RegisteredFont {
    fn from(bytes: Vec<u8>) -> Self {
        Self(Storage::Owned(bytes))
    }
}

impl RegisteredFont {
    pub(super) fn is_mapped(&self) -> bool {
        matches!(self.0, Storage::Installed(_))
    }

    pub fn as_slice(&self) -> &[u8] {
        match &self.0 {
            Storage::Owned(bytes) => bytes,
            Storage::Installed(face) => &face.data,
        }
    }
}

impl AsRef<[u8]> for RegisteredFont {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl std::ops::Deref for RegisteredFont {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

const _: () = assert!(size_of::<Arc<RegisteredFont>>() == size_of::<usize>());

#[derive(Debug)]
struct SystemFace {
    data: memmap2::Mmap,
    // Drop the view before releasing the deny-write file handle.
    _guard: File,
}

pub(super) fn system_font(path: &Path) -> Option<Arc<RegisteredFont>> {
    // Windows commonly spells the same path as both "Windows" and
    // "WINDOWS". Compare components so both separator styles work.
    if !path.is_absolute() {
        return None;
    }
    let system = system_directory()?;
    let mut requested = path.parent()?.iter();
    for part in system.iter() {
        if !requested.next()?.eq_ignore_ascii_case(part) {
            return None;
        }
    }
    if requested.next().is_some() {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    if name.contains(':') {
        return None;
    }
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_DELETE: u32 = 4;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(system.join(name))
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !(1..=MAX_DECODED_FONT_BYTES as u64).contains(&meta.len())
    {
        return None;
    }
    // SAFETY: only installed files in the system font directory qualify.
    // The read-only view owns a guard which excludes writers. A replaced
    // filename cannot retarget this open handle or any existing view.
    let data = unsafe { memmap2::Mmap::map(&file).ok()? };
    if !matches!(data.get(..4)?, b"\x00\x01\x00\x00" | b"OTTO" | b"ttcf") {
        return None;
    }
    Some(Arc::new(RegisteredFont(Storage::Installed(SystemFace {
        data,
        _guard: file,
    }))))
}
