#define NAPI_VERSION 8
#include "buffer.h"

// The callable object holds the synchronous callback's state. A queued job
// retains the object until completion, even if close() or GC intervenes.
static const napi_type_tag renderer_tag = {0x5476a4423a1ac9f1ULL, 0xf17ef02e139e9a4bULL};

static renderer *receiver(napi_env env, napi_value self) {
    void *data = NULL;
    bool ok = false;
    if (napi_check_object_type_tag(env, self, &renderer_tag, &ok) != napi_ok || !ok ||
        napi_unwrap(env, self, &data) != napi_ok || !data) {
        napi_throw_type_error(env, NULL, "Invalid renderer");
        return NULL;
    }
    return data;
}

static void retire(renderer *r) {
    if (r->closed && !r->pending && r->handle) {
        fw_destroy(r->handle);
        r->handle = NULL;
    }
}

static napi_value close_renderer(napi_env env, napi_callback_info info) {
    napi_value self, result;
    if (napi_get_cb_info(env, info, NULL, NULL, &self, NULL) != napi_ok) return NULL;
    renderer *r = receiver(env, self);
    if (!r) return NULL;
    r->closed = true;
    retire(r);
    napi_get_undefined(env, &result);
    return result;
}

typedef struct {
    napi_env env;
    napi_value pages;
    uint32_t count;
} page_list;

static int32_t push_page(void *context, const uint8_t *bytes, size_t len) {
    page_list *list = context;
    napi_value page;
    if (napi_create_buffer_copy(list->env, len, bytes, NULL, &page) != napi_ok ||
        napi_set_element(list->env, list->pages, list->count, page) != napi_ok) return 1;
    list->count++;
    return 0;
}

static napi_value images(napi_env env, napi_callback_info info) {
    napi_value args[4], self, result;
    size_t argc = 4, len;
    bool paged, separate;
    double dpi;
    if (napi_get_cb_info(env, info, &argc, args, &self, NULL) != napi_ok || argc != 4 ||
        napi_get_value_bool(env, args[1], &paged) != napi_ok ||
        napi_get_value_double(env, args[2], &dpi) != napi_ok ||
        napi_get_value_bool(env, args[3], &separate) != napi_ok) {
        napi_throw_type_error(env, NULL, "Expected HTML, pagedJs, dpi and separatePages");
        return NULL;
    }
    renderer *r = receiver(env, self);
    if (!r) return NULL;
    if (r->closed) return napi_throw_error(env, "ERR_FOLIWARP_CLOSED", "Renderer is closed"), NULL;
    char *html = html_bytes(env, args[0], &len);
    if (!html) return NULL;
    fw_buffer out = {0};
    if (separate) {
        page_list list = {env, NULL, 0};
        if (napi_create_array(env, &list.pages) != napi_ok) { free(html); return NULL; }
        // Array setters can reenter JS. Defer disposal until painting returns.
        r->pending++;
        int status = fw_render_images(r->handle, (uint8_t *)html, len, paged,
                                      (float)dpi, push_page, &list, &out);
        r->pending--;
        retire(r);
        free(html);
        if (status) return fail(env, out);
        fw_buffer_free(out);
        return list.pages;
    }
    int status = fw_render_image(r->handle, (uint8_t *)html, len, paged, (float)dpi, &out);
    free(html);
    if (status) return fail(env, out);
    napi_status copied = napi_create_buffer_copy(env, out.len, out.data, NULL, &result);
    fw_buffer_free(out);
    if (copied != napi_ok) return napi_throw_error(env, NULL, "Cannot copy PNG"), NULL;
    return result;
}

typedef struct {
    napi_async_work work;
    napi_ref owner;
    napi_deferred promise;
    renderer *r;
    char *html;
    size_t len;
    bool paged;
    int status;
    fw_buffer error;
    destination output;
} render_job;

static void execute(napi_env env, void *data) {
    (void)env;
    render_job *job = data;
    job->status = fw_render_to(job->r->handle, (uint8_t *)job->html, job->len,
        job->paged, append, &job->output, &job->error);
    free(job->html);
    job->html = NULL;
}

static void finish(napi_env env, napi_status status, void *data) {
    render_job *job = data;
    napi_value result = NULL;
    if (status != napi_ok || job->status) {
        free(job->output.data);
        if (status == napi_ok) fail(env, job->error);
        else napi_throw_error(env, NULL, "PDF render cancelled");
    } else {
        fw_buffer_free(job->error);
        result = publish(env, &job->output);
    }
    if (result) napi_resolve_deferred(env, job->promise, result);
    else if (napi_get_and_clear_last_exception(env, &result) == napi_ok)
        napi_reject_deferred(env, job->promise, result);
    job->r->pending--;
    retire(job->r);
    napi_delete_async_work(env, job->work);
    napi_delete_reference(env, job->owner);
    free(job->html);
    free(job);
}

static napi_value render_async(napi_env env, napi_callback_info info) {
    napi_value self, args[2], promise, name;
    size_t argc = 2;
    bool paged;
    if (napi_get_cb_info(env, info, &argc, args, &self, NULL) != napi_ok || argc != 2 ||
        napi_get_value_bool(env, args[1], &paged) != napi_ok)
        return napi_throw_type_error(env, NULL, "Expected HTML and pagedJs"), NULL;
    renderer *r = receiver(env, self);
    if (!r) return NULL;
    if (r->closed) return napi_throw_error(env, "ERR_FOLIWARP_CLOSED", "Renderer is closed"), NULL;
    render_job *job = calloc(1, sizeof(*job));
    if (!job) return napi_throw_error(env, NULL, "Cannot allocate render job"), NULL;
    job->html = html_bytes(env, args[0], &job->len);
    if (!job->html) { free(job); return NULL; }
    job->paged = paged;
    job->r = r;
    job->output.owned = true;
    if (napi_create_string_utf8(env, "Foliwarp.renderAsync", NAPI_AUTO_LENGTH, &name) != napi_ok ||
        napi_create_reference(env, self, 1, &job->owner) != napi_ok ||
        napi_create_async_work(env, NULL, name, execute, finish, job, &job->work) != napi_ok ||
        napi_create_promise(env, &job->promise, &promise) != napi_ok ||
        napi_queue_async_work(env, job->work) != napi_ok) {
        if (job->owner) napi_delete_reference(env, job->owner);
        if (job->work) napi_delete_async_work(env, job->work);
        free(job->html);
        free(job);
        return napi_throw_error(env, NULL, "Cannot queue render"), NULL;
    }
    r->pending++;
    return promise;
}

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
        napi_wrap(env, fn, r, release, NULL, NULL) != napi_ok) {
        fw_destroy(handle);
        free(r);
        napi_throw_error(env, NULL, "Failed to initialize renderer");
        return NULL;
    }
    const napi_property_descriptor methods[] = {
        {"close", NULL, close_renderer, NULL, NULL, NULL, napi_default, NULL},
        {"images", NULL, images, NULL, NULL, NULL, napi_default, NULL},
        {"renderAsync", NULL, render_async, NULL, NULL, NULL, napi_default, NULL},
    };
    if (napi_type_tag_object(env, fn, &renderer_tag) != napi_ok ||
        napi_define_properties(env, fn, 3, methods) != napi_ok)
        return napi_throw_error(env, NULL, "Cannot initialize renderer methods"), NULL;
    return fn;
}

NAPI_MODULE_INIT() {
    (void)exports;
    if (fw_abi_version() != 1)
        return napi_throw_error(env, NULL, "Expected Foliwarp ABI 1"), NULL;
    napi_value fn;
    if (napi_create_function(env, "create", NAPI_AUTO_LENGTH, create, NULL, &fn) != napi_ok)
        return NULL;
    napi_value version;
    if (napi_create_string_utf8(env, FW_NPM_VERSION, NAPI_AUTO_LENGTH, &version) != napi_ok ||
        napi_set_named_property(env, fn, "version", version) != napi_ok)
        return napi_throw_error(env, NULL, "Cannot read package version"), NULL;
    return fn;
}
