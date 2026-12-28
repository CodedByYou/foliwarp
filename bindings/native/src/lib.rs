//! Native interop with an immutable, reusable font bundle.
//! Callers supply valid, non-aliasing pointers for the duration of each call.
//! Each owned handle and returned byte buffer must be released exactly once.
use foliwarp::AssetBundle;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
};

// Use the CLI allocator for Rust-owned buffers on macOS. This leaves the
// caller's allocator alone, including allocation of managed PDF copies.
#[cfg(target_os = "macos")]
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
// The buffer carries either PDF bytes, an error message, or nothing.
unsafe fn boundary(out: *mut Buffer, f: impl FnOnce() -> Result<Vec<u8>, String>) -> i32 {
    if out.is_null() {
        return 1;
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
            let assets = AssetBundle::from_font_files(paths).map_err(|e| e.to_string())?;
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
