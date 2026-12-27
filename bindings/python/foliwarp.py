"""In-process HTML-to-PDF binding for the Foliwarp C ABI."""
import ctypes as c
import json
from pathlib import Path
from threading import Condition
import weakref


class RenderError(RuntimeError):
    """The native renderer rejected the input or failed to render it."""


class _Buffer(c.Structure):
    _fields_ = [("data", c.c_void_p), ("length", c.c_size_t)]


def _load(path):
    lib = c.CDLL(str(Path(path).resolve(strict=True)))
    lib.fw_abi_version.argtypes = []
    lib.fw_abi_version.restype = c.c_uint32
    if lib.fw_abi_version() != 1:
        raise RuntimeError("Expected Foliwarp ABI version 1")
    payload = [c.c_char_p, c.c_size_t]
    output = c.POINTER(_Buffer)
    lib.fw_create.argtypes = [*payload, c.POINTER(c.c_void_p), output]
    lib.fw_create.restype = c.c_int32
    for fn in (lib.fw_render, lib.fw_render_paged_js):
        fn.argtypes = [c.c_void_p, *payload, output]
        fn.restype = c.c_int32
    lib.fw_buffer_free.argtypes = [_Buffer]
    lib.fw_buffer_free.restype = None
    lib.fw_destroy.argtypes = [c.c_void_p]
    lib.fw_destroy.restype = None
    return lib


def _call(lib, function, *args):
    out = _Buffer()
    try:
        code = function(*args, c.byref(out))
        result = c.string_at(out.data, out.length) if out.length else b""
        if code:
            raise RenderError(result.decode("utf-8", errors="replace"))
        return result
    finally:
        lib.fw_buffer_free(out)


class Renderer:
    """Reuse one renderer per font set. Pass a trusted native library path."""

    def __init__(self, *fonts, library):
        self._lib = _load(library)
        paths = json.dumps([str(Path(f)) for f in fonts]).encode()
        self._condition = Condition()
        self._active = 0
        self._closed = False
        self._handle = c.c_void_p()
        _call(self._lib, self._lib.fw_create, paths, len(paths), c.byref(self._handle))
        self._release = weakref.finalize(self, self._lib.fw_destroy, self._handle)
        # Do not free a handle during interpreter teardown with live daemon threads.
        self._release.atexit = False

    def __copy__(self):
        raise TypeError("Share the renderer directly instead of copying it")

    def render(self, html: str, *, paged_js: bool = False) -> bytes:
        """Return a PDF. The optional CSS compatibility mode runs no scripts."""
        if not isinstance(html, str):
            raise TypeError("html must be a string")
        data = html.encode("utf-8")
        if len(data) > 15 * 1024 * 1024:
            raise ValueError("HTML exceeds 15 MiB")
        fn = self._lib.fw_render_paged_js if paged_js else self._lib.fw_render
        with self._condition:
            if self._closed:
                raise RuntimeError("Renderer is closed")
            self._active += 1
        # ctypes releases the GIL here. Keep the lifetime lock out of rendering.
        try:
            return _call(self._lib, fn, self._handle, data, len(data))
        finally:
            with self._condition:
                self._active -= 1
                if not self._active:
                    self._condition.notify_all()

    def close(self):
        """Reject new work and wait for outstanding calls before freeing fonts."""
        with self._condition:
            self._closed = True
            self._condition.wait_for(lambda: self._active == 0)
            self._release()

    def __enter__(self):
        with self._condition:
            if self._closed:
                raise RuntimeError("Renderer is closed")
        return self

    def __exit__(self, *exc):
        self.close()
