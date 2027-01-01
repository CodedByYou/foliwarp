// Optional Node-API example. Each returned function owns one renderer.
// render(html[, pagedJs]) returns an independent Buffer.
// render(html, storage[, pagedJs]) returns the size written into storage.
#include "../../node/buffer.h"

static napi_value create(napi_env env, napi_callback_info info) {
    size_t argc = 1, len;
    napi_value arg, fn;
    if (napi_get_cb_info(env, info, &argc, &arg, NULL, NULL) != napi_ok || !argc) {
        napi_throw_type_error(env, NULL, "Expected a JSON array of font paths");
        return NULL;
    }
    char *paths = utf8(env, arg, &len);
    if (!paths) return NULL;
    fw_renderer *handle = NULL;
    fw_buffer error = {0};
    int status = fw_create((uint8_t *)paths, len, &handle, &error);
    free(paths);
    if (status) return fail(env, error);
    fw_buffer_free(error);
    renderer *r = calloc(1, sizeof(*r));
    if (r) r->handle = handle;
    if (!r || napi_create_function(env, "renderInto", NAPI_AUTO_LENGTH, render_into, r, &fn) != napi_ok ||
        napi_add_finalizer(env, fn, r, release, NULL, NULL) != napi_ok) {
        fw_destroy(handle);
        free(r);
        napi_throw_error(env, NULL, "Failed to initialize renderer");
        return NULL;
    }
    return fn;
}

NAPI_MODULE_INIT() {
    (void)exports;
    napi_value fn;
    if (napi_create_function(env, "create", NAPI_AUTO_LENGTH, create, NULL, &fn) != napi_ok)
        return NULL;
    return fn;
}
