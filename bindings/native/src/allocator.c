#include <mimalloc.h>

// Use the linked version's option IDs. Honor explicit user settings.
// Allow reuse within a burst without retaining pages for the default second.
void fw_allocator_defaults(void) {
    mi_option_set_default(mi_option_purge_delay, 1);
    mi_option_set_default(mi_option_page_commit_on_demand, 1);
}
