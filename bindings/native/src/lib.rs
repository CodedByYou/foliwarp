//! Native interop with an immutable, reusable font bundle.
//! Callers supply valid, non-aliasing pointers for the duration of each call.
//! Each owned handle and returned byte buffer must be released exactly once.
use foliwarp::AssetBundle;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
};

// Use the CLI allocator for Rust-owned buffers on macOS and Windows x64. This leaves the
// caller's allocator alone, including allocation of managed PDF copies.
#[cfg(any(target_os = "macos", all(target_os = "windows", target_arch = "x86_64")))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

// Shared handles are immutable. Fail the build if that guarantee changes.
const _: () = {
    const fn assert_thread_safe<T: Send + Sync>() {}
    assert_thread_safe::<AssetBundle>();
};

#[unsafe(no_mangle)]
pub extern "C" fn fw_abi_version() -> u32 {
    1
}

#[repr(C)]
pub struct Buffer {
    data: *mut u8,
    len: usize,
}

impl Buffer {
    fn from_bytes(bytes: Vec<u8>) -> Self {
        let len = bytes.len();
        if len == 0 {
            return Self {
                data: ptr::null_mut(),
                len,
            };
        }
        Self {
            data: Box::into_raw(bytes.into_boxed_slice()).cast(),
            len,
        }
    }
}

// A successful call returns 0, errors return 1 and caught panics return 2.
// The buffer carries either PDF or PNG bytes, an error message, or nothing.
unsafe fn boundary(out: *mut Buffer, f: impl FnOnce() -> Result<Vec<u8>, String>) -> i32 {
    if out.is_null() {
        return 1;
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        // Configure the DLL's statically linked allocator once, before the
        // first render handle or error message can allocate. No render lock.
        static INIT: std::sync::Once = std::sync::Once::new();
        unsafe extern "C" {
            fn fw_allocator_defaults();
        }
        INIT.call_once(|| unsafe { fw_allocator_defaults() });
    }
    let (status, bytes) = match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(pdf)) => (0, pdf),
        Ok(Err(msg)) => (1, msg.into_bytes()),
        Err(_) => (2, b"Native renderer panicked".to_vec()),
    };
    unsafe {
        out.write(Buffer::from_bytes(bytes));
    }
    status
}

unsafe fn utf8<'a>(data: *const u8, len: usize) -> Result<&'a str, String> {
    if len == 0 {
        return Ok("");
    }
    if data.is_null() || len > isize::MAX as usize {
        return Err("Invalid buffer".into());
    }
    std::str::from_utf8(unsafe { std::slice::from_raw_parts(data, len) }).map_err(|e| e.to_string())
}

/// # Safety
/// Provide a readable UTF-8 JSON array of paths and two writable outputs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fw_create(
    data: *const u8,
    len: usize,
    handle: *mut *mut AssetBundle,
    out: *mut Buffer,
) -> i32 {
    unsafe {
        boundary(out, || {
            if handle.is_null() {
                return Err("Missing handle output".into());
            }
            handle.write(ptr::null_mut());
            let paths: Vec<String> =
                serde_json::from_str(utf8(data, len)?).map_err(|e| e.to_string())?;
            let mut assets = AssetBundle::from_font_files(paths).map_err(|e| e.to_string())?;
            if cfg!(feature = "shared-file-fonts") {
                assets.share_file_fonts();
            }
            handle.write(Box::into_raw(Box::new(assets)));
            Ok(Vec::new())
        })
    }
}

/// # Safety
/// The handle must remain live for the call. Provide readable input and writable output.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fw_render(
    handle: *const AssetBundle,
    data: *const u8,
    len: usize,
    out: *mut Buffer,
) -> i32 {
    unsafe { render_mode(handle, data, len, out, false) }
}

/// Render one document using Paged.js markup conventions without scripting.
/// # Safety
/// The pointer and lifetime requirements are the same as for fw_render.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fw_render_paged_js(
    handle: *const AssetBundle, data: *const u8, len: usize, out: *mut Buffer,
) -> i32 {
    unsafe { render_mode(handle, data, len, out, true) }
}

unsafe fn render_mode(
    handle: *const AssetBundle, data: *const u8, len: usize, out: *mut Buffer, paged_js: bool,
) -> i32 {
    unsafe {
        boundary(out, || {
            let assets = handle.as_ref().ok_or("Missing renderer")?;
            if len > foliwarp::MAX_HTML_BYTES {
                return Err("HTML exceeds 15 MiB".into());
            }
            foliwarp::render_with_options(utf8(data, len)?, assets.clone(), foliwarp::RenderOptions { paged_js }).map_err(|e| e.to_string())
        })
    }
}

type WriteCallback = unsafe extern "C" fn(*mut std::ffi::c_void, *const u8, usize) -> i32;

struct CallbackSink {
    callback: WriteCallback,
    context: *mut std::ffi::c_void,
}

impl std::io::Write for CallbackSink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let status = unsafe { (self.callback)(self.context, bytes.as_ptr(), bytes.len()) };
        if status == 0 {
            Ok(bytes.len())
        } else {
            Err(std::io::Error::other("PDF writer rejected a chunk"))
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Render to a synchronous, forward-only callback. No buffer is returned on success.
/// # Safety
/// As for fw_render. The callback and context must remain live until return.
/// Consume all bytes synchronously and never unwind across the ABI boundary.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fw_render_to(
    handle: *const AssetBundle,
    data: *const u8,
    len: usize,
    paged_js: i32,
    callback: Option<WriteCallback>,
    context: *mut std::ffi::c_void,
    out: *mut Buffer,
) -> i32 {
    unsafe { fw_render_to_mode(handle, data, len, paged_js, callback, context, out, false) }
}

/// Report completed streams early. Discard all output on any failure.
/// # Safety
/// Same inputs, callback lifetime and safety requirements as [fw_render_to].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fw_render_progressive_to(
    handle: *const AssetBundle,
    data: *const u8,
    len: usize,
    paged_js: i32,
    callback: Option<WriteCallback>,
    context: *mut std::ffi::c_void,
    out: *mut Buffer,
) -> i32 {
    unsafe { fw_render_to_mode(handle, data, len, paged_js, callback, context, out, true) }
}

#[allow(clippy::too_many_arguments)]
unsafe fn fw_render_to_mode(
    handle: *const AssetBundle,
    data: *const u8,
    len: usize,
    paged_js: i32,
    callback: Option<WriteCallback>,
    context: *mut std::ffi::c_void,
    out: *mut Buffer,
    early: bool,
) -> i32 {
    unsafe {
        boundary(out, || {
            let assets = handle.as_ref().ok_or("Missing renderer")?;
            if len > foliwarp::MAX_HTML_BYTES {
                return Err("HTML exceeds 15 MiB".into());
            }
            let mut sink = CallbackSink {
                callback: callback.ok_or("Missing output callback")?,
                context,
            };
            let render = if early { foliwarp::render_progressive_to } else { foliwarp::render_to_with_options };
            render(
                utf8(data, len)?,
                assets.clone(),
                foliwarp::RenderOptions { paged_js: paged_js != 0 },
                &mut sink,
            ).map_err(|e| e.to_string())?;
            Ok(Vec::new())
        })
    }
}

/// Render a trusted, stable file named by a UTF-8 path to a synchronous callback.
/// # Safety
/// As for fw_render. The callback and context must remain live until return.
/// Consume all bytes synchronously and never unwind across the ABI boundary.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fw_render_file_to(
    handle: *const AssetBundle,
    data: *const u8,
    len: usize,
    paged_js: i32,
    callback: Option<WriteCallback>,
    context: *mut std::ffi::c_void,
    out: *mut Buffer,
) -> i32 {
    unsafe { fw_render_file_to_mode(handle, data, len, paged_js, callback, context, out, false) }
}

/// Report completed streams early. Discard all output on any failure.
/// # Safety
/// Same inputs, callback lifetime and safety requirements as [fw_render_file_to].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fw_render_file_progressive_to(
    handle: *const AssetBundle,
    data: *const u8,
    len: usize,
    paged_js: i32,
    callback: Option<WriteCallback>,
    context: *mut std::ffi::c_void,
    out: *mut Buffer,
) -> i32 {
    unsafe { fw_render_file_to_mode(handle, data, len, paged_js, callback, context, out, true) }
}

#[allow(clippy::too_many_arguments)]
unsafe fn fw_render_file_to_mode(
    handle: *const AssetBundle,
    data: *const u8,
    len: usize,
    paged_js: i32,
    callback: Option<WriteCallback>,
    context: *mut std::ffi::c_void,
    out: *mut Buffer,
    early: bool,
) -> i32 {
    unsafe {
        boundary(out, || {
            let assets = handle.as_ref().ok_or("Missing renderer")?;
            let mut sink = CallbackSink {
                callback: callback.ok_or("Missing output callback")?,
                context,
            };
            let path = utf8(data, len)?;
            let options = foliwarp::RenderOptions { paged_js: paged_js != 0 };
            if early {
                foliwarp::render_file_progressive_to(path, assets.clone(), options, &mut sink)
            } else {
                foliwarp::render_file_to(path, assets.clone(), options, &mut sink)
            }.map_err(|e| e.to_string())?;
            Ok(Vec::new())
        })
    }
}

unsafe fn image_input<'a>(
    handle: *const AssetBundle, data: *const u8, len: usize, paged_js: i32, dpi: f32,
) -> Result<(&'a str, AssetBundle, foliwarp::RenderOptions, foliwarp::raster::Options), String> {
    unsafe {
        let assets = handle.as_ref().ok_or("Missing renderer")?;
        if len > foliwarp::MAX_HTML_BYTES {
            return Err("HTML exceeds 15 MiB".into());
        }
        let options = foliwarp::RenderOptions { paged_js: paged_js != 0 };
        Ok((utf8(data, len)?, assets.clone(), options, foliwarp::raster::Options { dpi }))
    }
}

/// Draw every page as a PNG file. The callback gets one whole file per page, in order.
/// # Safety
/// As for fw_render_to.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fw_render_images(
    handle: *const AssetBundle,
    data: *const u8,
    len: usize,
    paged_js: i32,
    dpi: f32,
    callback: Option<WriteCallback>,
    context: *mut std::ffi::c_void,
    out: *mut Buffer,
) -> i32 {
    unsafe {
        boundary(out, || {
            let (html, assets, options, image) = image_input(handle, data, len, paged_js, dpi)?;
            let callback = callback.ok_or("Missing output callback")?;
            foliwarp::render_images(html, assets, options, &image, |_, page| {
                let file = page.png()?;
                if callback(context, file.as_ptr(), file.len()) == 0 { Ok(()) } else { Err("Page image rejected".into()) }
            }).map_err(|e| e.to_string())?;
            Ok(Vec::new())
        })
    }
}

/// Draw all pages into one PNG file, each below the one before.
/// # Safety
/// As for fw_render.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fw_render_image(
    handle: *const AssetBundle, data: *const u8, len: usize, paged_js: i32, dpi: f32, out: *mut Buffer,
) -> i32 {
    unsafe {
        boundary(out, || {
            let (html, assets, options, image) = image_input(handle, data, len, paged_js, dpi)?;
            foliwarp::render_image(html, assets, options, &image).map_err(|e| e.to_string())
        })
    }
}

/// # Safety
/// Release a buffer returned by this library, once, without altering its fields.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fw_buffer_free(buf: Buffer) {
    if !buf.data.is_null() {
        unsafe {
            drop(Box::from_raw(ptr::slice_from_raw_parts_mut(
                buf.data, buf.len,
            )));
        }
    }
}

/// # Safety
/// Release a live handle once after its final use.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fw_destroy(handle: *mut AssetBundle) {
    if !handle.is_null() {
        unsafe {
            drop(Box::from_raw(handle));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn native_fonts_share_only_identical_programs_and_expire() {
        let font = |file: &str| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/support")
                .join(file)
        };
        let load = move |paths: [&str; 2]| {
            let mut bundle = AssetBundle::from_font_files(paths.map(font)).unwrap();
            bundle.share_file_fonts();
            bundle
        };
        // Same length, different glyph programs. A length match cannot
        // substitute one for the other or change the fallback order.
        let a = "binary-pairs.ttf";
        let b = "templates.ttf";
        let original = load([a, b]);
        assert_eq!(original.fonts[0].len(), original.fonts[1].len());
        assert_ne!(original.fonts[0].as_slice(), original.fonts[1].as_slice());
        let other = std::thread::spawn(move || load([a, b])).join().unwrap();
        for i in 0..2 {
            assert!(Arc::ptr_eq(&original.fonts[i], &other.fonts[i]));
        }
        let different = load([b, a]);
        assert_eq!(original.fonts[0].as_slice(), different.fonts[1].as_slice());
        assert_eq!(original.fonts[1].as_slice(), different.fonts[0].as_slice());
        let weak = Arc::downgrade(&different.fonts[0]);
        drop(different);
        assert!(weak.upgrade().is_none());
    }
}
