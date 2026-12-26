// Package foliwarp renders trusted, static HTML in-process with the Foliwarp native library.
package foliwarp

/*
#cgo CFLAGS: -I${SRCDIR}/../native/include
#cgo LDFLAGS: -lfoliwarp_native
#include "foliwarp.h"
*/
import "C"

import (
	"encoding/json"
	"errors"
	"runtime"
	"sync"
	"unsafe"
)

// ErrClosed indicates that the renderer has been closed or was never initialized.
var ErrClosed = errors.New("foliwarp: renderer closed")

// Renderer shares an immutable font set. Render can run concurrently with
// other renders. Close waits for in-flight calls. Copies share the same state.
type Renderer struct{ state *state }
type state struct {
	mu     sync.RWMutex
	handle *C.fw_renderer
}

// New reads the supplied local font files once. Close the renderer after use.
func New(fontPaths ...string) (*Renderer, error) {
	if C.fw_abi_version() != 1 {
		return nil, errors.New("foliwarp: unsupported native ABI")
	}
	if fontPaths == nil {
		fontPaths = []string{}
	}
	paths, err := json.Marshal(fontPaths)
	if err != nil {
		return nil, err
	}
	var handle *C.fw_renderer
	var out C.fw_buffer
	status := C.fw_create((*C.uint8_t)(unsafe.Pointer(&paths[0])), C.size_t(len(paths)), &handle, &out)
	if _, err = take(status, out); err != nil {
		return nil, err
	}
	return &Renderer{state: &state{handle: handle}}, nil
}

// Render returns PDF bytes owned by Go. The native call only borrows html.
func (r *Renderer) Render(html string) ([]byte, error) {
	if r == nil || r.state == nil {
		return nil, ErrClosed
	}
	s := r.state
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.handle == nil {
		return nil, ErrClosed
	}
	var out C.fw_buffer
	status := C.fw_render(s.handle, (*C.uint8_t)(unsafe.Pointer(unsafe.StringData(html))), C.size_t(len(html)), &out)
	runtime.KeepAlive(html)
	return take(status, out)
}

func take(status C.int32_t, out C.fw_buffer) ([]byte, error) {
	defer C.fw_buffer_free(out)
	if out.len > 1<<31-1 {
		return nil, errors.New("foliwarp: output exceeds Go copy limit")
	}
	bytes := C.GoBytes(unsafe.Pointer(out.data), C.int(out.len))
	if status != 0 {
		return nil, errors.New("foliwarp: " + string(bytes))
	}
	return bytes, nil
}

// Close releases the native handle. Repeated calls are safe.
func (r *Renderer) Close() error {
	if r == nil || r.state == nil {
		return nil
	}
	s := r.state
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.handle != nil {
		C.fw_destroy(s.handle)
		s.handle = nil
	}
	return nil
}
