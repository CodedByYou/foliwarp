#ifndef FOLIWARP_H
#define FOLIWARP_H
#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct fw_renderer fw_renderer;
typedef struct {
    uint8_t *data;
    size_t len;
} fw_buffer;

uint32_t fw_abi_version(void);

/* Inputs are borrowed UTF-8 bytes, without a trailing NUL. Pass a JSON array
 * of local font paths to create. Multiple threads may render on a live handle.
 * All outputs must point to writable, disjoint storage. Status 0 means success,
 * 1 means invalid input or render error, 2 means caught panic. Free each output
 * buffer once on success (PDF or empty) and on error (UTF-8 diagnostic). */
int32_t fw_create(const uint8_t *paths, size_t len, fw_renderer **handle, fw_buffer *out);
int32_t fw_render(const fw_renderer *handle, const uint8_t *html, size_t len, fw_buffer *out);
int32_t fw_render_paged_js(const fw_renderer *handle, const uint8_t *html, size_t len, fw_buffer *out);
/* Consume the complete borrowed slice before returning 0. A nonzero return
 * stops output. Never throw across this boundary. The callback runs on the
 * calling thread. Discard incomplete output on failure. Free out as usual. */
typedef int32_t (*fw_write_fn)(void *context, const uint8_t *data, size_t len);
int32_t fw_render_to(const fw_renderer *handle, const uint8_t *html, size_t len,
                     int32_t paged_js, fw_write_fn write, void *context, fw_buffer *out);
/* Same sink contract. Supply a trusted UTF-8 path, stable until return. */
int32_t fw_render_file_to(const fw_renderer *handle, const uint8_t *path, size_t len,
                     int32_t paged_js, fw_write_fn write, void *context, fw_buffer *out);
/* Optional early output. Same ownership and callback contract as above.
 * A late layout failure after publication returns an error, without retry.
 * Discard every byte on failure. A complete PDF still needs the trailer. */
int32_t fw_render_progressive_to(const fw_renderer *handle, const uint8_t *html, size_t len,
                     int32_t paged_js, fw_write_fn write, void *context, fw_buffer *out);
int32_t fw_render_file_progressive_to(const fw_renderer *handle, const uint8_t *path, size_t len,
                     int32_t paged_js, fw_write_fn write, void *context, fw_buffer *out);
/* Draw pages with Skia at dpi pixels to the inch. 96 gives CSS pixels.
 * fw_render_images calls write once for each page, in order, with one whole
 * PNG file. fw_render_image returns one PNG file with all pages, each below
 * the one before. A page may have up to 2^28 pixels. */
int32_t fw_render_images(const fw_renderer *handle, const uint8_t *html, size_t len, int32_t paged_js,
                         float dpi, fw_write_fn write, void *context, fw_buffer *out);
int32_t fw_render_image(const fw_renderer *handle, const uint8_t *html, size_t len, int32_t paged_js,
                        float dpi, fw_buffer *out);
void fw_buffer_free(fw_buffer buffer);
/* Call exactly once after all renders complete. */
void fw_destroy(fw_renderer *handle);

#ifdef __cplusplus
}
#endif
#endif
