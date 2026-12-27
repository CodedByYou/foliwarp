# Memory Ownership and Lifecycle Specification

This document covers the standalone Foliwarp renderer and the vendored code it calls. Budgets describe admission or retention of individual resources. They exclude allocator overhead, parsed object graphs, OS font services and other references to the same allocation. A thread-local limit multiplies by the number of threads that have entered the renderer, including idle threads. There is no fixed process-wide memory ceiling.

## Renderer and request boundaries

- A native handle owns an immutable base asset bundle. A render borrows the handle and clones the bundle, sharing immutable font buffers. New documents own their DOM, style state, page layout, resource providers and output. Multiple calls may run concurrently. The caller must keep the handle alive until they return. In .NET, let the host dispose a singleton at shutdown.
- HTML is limited to 15 MiB of UTF-8 at the native boundary. File-based asset APIs cap decoded fonts at 64 MiB each, with aggregate limits of 256 MiB for fonts, 256 MiB for images and 64 MiB for CSS. Direct mutation of public Rust fields can bypass method-level checks. See `src/lib.rs` and `vendor/fulgur-core/src/asset.rs`.
- `bindings/native/src/lib.rs` returns a boxed slice for each nonempty PDF or error. Call `fw_buffer_free` exactly once per result, including errors. The .NET wrapper copies the PDF and releases the buffer in its cleanup path. An HTTP disconnect does not interrupt a synchronous native call. Its owner must still drain and release the output.
- The CLI selects mimalloc. The native library uses the Rust system allocator. Neither renderer calls a process-wide trim operation. Treat live bytes, reusable pages, reserved address space, physical footprint, managed commit and RSS as distinct measurements.

## Parsing, styles and layout

| State and source | Owner and synchronization | Bound and release |
| --- | --- | --- |
| Recoverable markup diagnostics in `blitz-html/src/html_sink.rs` | One parser. A process-local once flag reads `FOLIWARP_PARSER_DIAGNOSTICS` at first use. | Disabled by default. When enabled, group by at most 256 UTF-8 bytes of each message, using the first line seen. Eight groups per parse plus saturating totals. Report omitted occurrences and drop the collection at finish. Fragments can create multiple parsers per render. No worker queue. |
| DOM in `blitz-dom/src/document.rs` | One boxed node slab per document. Only an empty slab can return to the thread. | One spare per thread with capacity 512–8,192 slots. Reuse requires capacity between the new hint and twice that hint. Drop incompatible or oversized storage. Clear live nodes before storing. A retained slot is larger than a pointer. |
| UA sheets and `PrintStyles` in the same file | Two thread-local slots keyed by base URL. A weak lease prevents overlapping documents from sharing a live lock. | Up to 32 entries per depth, 192 KiB outer and 64 KiB nested CSS source. Recent hits move to the front. Evict from the back on count or source-byte pressure. Parsed styles can occupy more than source bytes. |
| `PrintSyntax` in `fulgur-blitz/src/blitz_adapter.rs` | Two thread-local stores for generated content and column rules. Exact CSS content keys. | Each holds up to 32 entries and 128 KiB of CSS source, with recent hits promoted. Only 512 B–16 KiB generated-content sheets and 512 B–64 KiB column sheets are admitted. |
| Parley layout and shaping in `parley/src/context.rs`, `bidi.rs`, `shape/mod.rs`, `layout/data.rs` | Each Blitz document owns its layout context. Text analysis, bidi, resolved styles, Unicode scratch, runs, lines and glyph arrays belong to the context or its layouts. | Vector clears keep capacity for reuse inside the document. Shaper data, instance and plan caches hold 16 entries each. Byte size varies. Document destruction releases layouts and scratch. No per-line shrinking. |
| Layout caches in Blitz and Taffy | Per-node cache owned by the Blitz tree. | Dropped when the node is cleared. The vendored standalone `TaffyTree` is a separate implementation. Its `clear` and `remove` methods can leave contexts in the secondary map until the tree is dropped. The document renderer does not use that tree. |
| Page margin passes in `fulgur-blitz/src/render.rs` | Renderer-local measurement and paint maps for one output. | Entries depend on the page geometry and resolved running content. No reuse of rendered pages across requests. All generated standalone measurement and paint documents include a doctype. |

The native dependency graph enables `headless-pdf` and leaves `parallel-construct` disabled. The thread-local layout and font scratch branches gated by that feature are inactive. Rayon dependencies alone do not establish that a layout worker pool is running. Recheck the feature graph and thread counts when changing dependencies.

## Fonts

| State and source | Owner and synchronization | Bound and release |
| --- | --- | --- |
| Registered base faces in `fulgur-blitz/src/blitz_adapter.rs` | One pristine registration per calling thread. Keys include system-font policy and ordered Arc identities. The mutable collection and source cache are cloned for the document. | Replace on a changed bundle. The last bundle may outlive handle disposal until replacement or thread exit. Bytes can be shared across threads. |
| Embedded faces in `blitz-dom/src/document.rs` | Per-document collection. Registration creates source IDs. A face descriptor can select different behavior for identical bytes. | Up to 16 MiB per embedded source and 32 MiB accepted per document. Drop with the document. Do not deduplicate face descriptors solely by font contents. |
| Fontique sources in `fontique/src/source_cache.rs` and `collection/mod.rs` | The renderer uses unshared collections and source caches. Blob-backed memory sources bypass the file lookup map. | Parley prunes loaded local entries at an age of 128 prune calls. Failed entries survive pruning until document drop. Optional shared mode retains failed metadata and expired weak entries without equivalent pruning. It is disabled here. Do not enable persistent shared collections without a negative-cache budget and expiration tests. |
| macOS system files in `fontique/src/source_cache.rs` | Eight thread-local weak mappings for supported immutable system paths, up to 1 MiB per file. Eight additional weak entries shared across workers. | Oldest removed at capacity. Shared lookup occurs only after a local miss during PDF byte recovery. Compare full contents and expire dead entries on insertion. The mutex never covers shaping, line layout, font registration or rendering. No additional strong owner survives the last consumer. |
| PDF faces in `fulgur-blitz/src/paragraph.rs` | Per-thread face and immutable source, indexed by font index and identity or byte equality. A secondary alias is weak. | Up to 12 entries, each source at most 4 MiB. Oldest evicted first. |
| Subset programs in `krilla/src/text/cid.rs` | Per-thread immutable compressed programs keyed by source, face, variations and ordered glyph mapping. PDF widths and Unicode maps remain document-specific. | Up to 32 programs for six source buffers of at most 1 MiB each. At most 512 mapped glyphs and 128 KiB per source subset and compressed program, with 768 KiB total compressed bytes. Retain the newest entries that fit. |
| Type 3 programs in `krilla/src/text/type3.rs` | Each thread owns its glyph program map. Entries hold strong font references. | Clear at 2,048 entries. Admit programs up to 16 KiB. This excludes retained backing fonts. The optional prepared-source directory is initialized once. Its per-thread face map uses source ID and weight with no explicit byte bound. Leave this lab-only directory unset on servers. |

## Images and other resources

| State and source | Owner and synchronization | Bound and release |
| --- | --- | --- |
| Inline images in `src/lib.rs` and Blitz resource nodes | The input string is borrowed. Rewriting recognized data URLs and registering images use the request bundle. | Encoded and decoded representations can coexist during a render. The URL lookup, resource references and nodes are dropped with the document. No document pool. |
| PNG cache in `fulgur-blitz/src/render.rs` | Per-thread immutable image and encoded bytes, compared by identity or complete bytes. | FIFO of four entries. Input at most 1 MiB and area at most 3,000,000 pixels each. The encoded limit does not cap decoded memory. No cross-request HTML or URL key. |
| Shadow masks in `fulgur-blitz/src/print_shadow.rs` | Thread-local shape and image entries. | At most 16 recent masks, up to 65,536 bytes each. Evict the oldest when full. |
| Compression in `krilla/src/stream.rs` | One thread-local level-one compressor for eligible streams. | Reuse encoder workspace across independent streams. Compressed buffers belong to the operation. No shared stream dictionary. Workspace size depends on the compressor implementation. |
| Other lazy state | Immutable process-wide SVG system font database, sRGB profile, grayscale lookup data, Type 3 correction and 33 quarter-circle points. | Initialized once as needed. Database size depends on installed fonts. The generated-content page-keyword warning set uses a mutex and retains at most 256 keys with queue eviction. |

## Validation before promotion

Check byte identity before interpreting performance. Run identical and mixed workloads for at least 250,000 renders each. Exercise new assets, a large-to-small transition, cancellations, malformed requests, a concurrency sweep and an isolated Windows IIS host. Record sample intervals, thread and collector state, live and reserved native bytes, capacity high-water marks and outstanding buffers after all calls have returned. A bounded corpus or a low final RSS alone cannot prove an unlimited workload safe.
