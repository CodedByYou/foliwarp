use pdf_writer::{Chunk, Finish, Name, Pdf, Ref, Str, TextStr};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::hash::Hasher;
use base64::Engine;
use siphasher::sip128::{Hasher128, SipHasher13};
use xmp_writer::{RenditionClass, XmpWriter};

use crate::configure::{PdfVersion, ValidationError};
use crate::error::KrillaResult;
use crate::interchange::metadata::Metadata;
use crate::metadata::PageLayout;
use crate::serialize::SerializeContext;
use crate::util::{stable_hash_base64, Deferred};

type DChunk = Deferred<Chunk>;

pub(crate) type ChunkContainerFn = fn(&mut ChunkContainer) -> &mut Vec<DChunk>;

/// Collects all chunks that we create while building
/// the PDF and then writes them out in an orderly manner.
#[derive(Default)]
pub(crate) struct ChunkContainer {
    pub(crate) page_tree: Option<(Ref, Chunk)>,
    pub(crate) outline: Option<(Ref, Chunk)>,
    pub(crate) page_label_tree: Option<(Ref, Chunk)>,
    pub(crate) destination_profiles: Option<(Ref, Chunk)>,
    pub(crate) struct_tree_root: Option<(Ref, Chunk)>,

    pub(crate) struct_elements: Vec<Chunk>,
    pub(crate) page_labels: Vec<Chunk>,
    pub(crate) annotations: Vec<Chunk>,
    pub(crate) fonts: Vec<Chunk>,
    pub(crate) color_spaces: Vec<DChunk>,
    pub(crate) icc_profiles: Vec<DChunk>,
    pub(crate) destinations: Vec<Chunk>,
    pub(crate) ext_g_states: Vec<DChunk>,
    pub(crate) masks: Vec<DChunk>,
    pub(crate) x_objects: Vec<DChunk>,
    pub(crate) shading_functions: Vec<DChunk>,
    pub(crate) patterns: Vec<DChunk>,
    pub(crate) pages: Vec<Option<crate::page::PageChunks>>,
    pub(crate) progressive: Option<Box<Progressive>>,
    pub(crate) images: Vec<Deferred<KrillaResult<Chunk>>>,
    pub(crate) embedded_files: Vec<DChunk>,
    pub(crate) embedded_pdfs: Vec<Deferred<KrillaResult<EmbeddedPdfChunk>>>,

    pub(crate) metadata: Option<Metadata>,
}

// Page content can be written before we know the number of fonts, links
// or page dictionaries. Reserve a final ID on first reference, including
// forward references from forms. Keep the same Pdf across drains so that
// cross-reference offsets include every byte already sent to the caller.
pub(crate) struct Progressive {
    pdf: Pdf,
    hash: SipHasher13,
    next: Ref,
    ids: Vec<Option<Ref>>,
    cursor: usize,
    sent: bool,
}

impl Progressive {
    fn append(&mut self, chunk: &Chunk) {
        let Self { pdf, ids, next, .. } = self;
        chunk.renumber_into(pdf, |old| {
            let i = old.get() as usize;
            if i >= ids.len() {
                ids.resize(i + 1, None);
            }
            *ids[i].get_or_insert_with(|| next.bump())
        });
    }
}

fn packable(settings: &crate::SerializeSettings) -> bool {
    cfg!(feature = "chrome-print")
        && settings.pdf_version() >= PdfVersion::Pdf15
        && settings.compress_content_streams && !settings.ascii_compatible
        && matches!(settings.validator(), crate::configure::Validator::None)
}

impl ChunkContainer {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn publish(
        &mut self,
        settings: &crate::SerializeSettings,
        mut lane: Option<&mut crate::page::Compressor>,
        pending: &mut [(usize, Ref, crate::page::InternalPage)],
        sink: &mut dyn std::io::Write,
    ) -> std::io::Result<()> {
        if !packable(settings) || settings.record {
            return Ok(());
        }
        let state = self.progressive.get_or_insert_with(|| {
            let mut pdf = Pdf::with_capacity(128 * 1024);
            settings.pdf_version().set_version(&mut pdf);
            Box::new(Progressive {
                pdf, next: Ref::new(1), ids: Vec::new(), cursor: 0,
                hash: SipHasher13::new(), sent: false,
            })
        });
        // Stay one page behind even when a worker is unavailable. Which
        // objects receive IDs first must not depend on thread scheduling.
        let end = self.pages.len().saturating_sub(1);
        while state.cursor < end {
            let index = state.cursor;
            state.cursor += 1;
            // Links defer the page dictionary until destinations resolve.
            // Their content streams are already independent of that work.
            let stream = match &mut self.pages[index] {
                Some(page) => page.stream.take(),
                None => {
                    let slot = pending.binary_search_by_key(&index, |p| p.0)
                        .expect("missing deferred page");
                    pending[slot].2.stream_chunk.take()
                }
            };
            let Some(stream) = stream else { continue };
            state.append(stream.wait());
            if let Some(worker) = lane.as_deref_mut() {
                worker.recycle_stream(stream);
            }
            // First publication includes a real object, never just the header.
            if !state.sent || state.pdf.len() >= 64 * 1024 {
                state.hash.write(state.pdf.as_bytes());
                state.pdf.drain_to(sink)?;
                state.sent = true;
            }
        }
        Ok(())
    }

    pub(crate) fn finish(mut self, sc: &mut SerializeContext, sink: Option<&mut dyn std::io::Write>) -> KrillaResult<Pdf> {
        let progressive = self.progressive.take();
        if progressive.is_some() && sink.is_none() {
            return Err(crate::error::KrillaError::Output(
                std::io::ErrorKind::InvalidInput, "progressive documents require finish_into".into(),
            ));
        }
        let (mut remapped_ref, mut ids, prefix) = match progressive {
            Some(state) => {
                let Progressive { next, ids, pdf, hash, .. } = *state;
                (next, ids, Some((pdf, hash)))
            }
            None => (Ref::new(1), Vec::new(), None),
        };
        // Our source IDs are allocated consecutively. A missing slot still
        // detects a dangling reference, without hashing every link in a tag tree.
        ids.resize(sc.cur_ref.get() as usize, None);

        // Allows us to estimate the capacity we will need for the new PDF.
        let mut chunks_byte_len = 0;

        // Resolve the remaining objects in serialization order. Forward
        // references issued while painting retain their original numbers.
        self.visit_chunks(sc, false, &mut |chunk| {
            for object_ref in chunk.refs() {
                let index = object_ref.get() as usize;
                // Importing an embedded PDF can allocate IDs during this pass.
                if index >= ids.len() {
                    ids.resize(index + 1, None);
                }
                debug_assert!(prefix.is_some() || ids[index].is_none());
                ids[index].get_or_insert_with(|| remapped_ref.bump());
            }
            chunks_byte_len += chunk.len();
        })?;

        let remap = |old: Ref| ids[old.get() as usize].expect("dangling object reference");
        // Chunk length is not an exact number because the length might change as we renumber,
        // so we add a bit of a padding by multiplying with 1.1. The 200 is additional padding
        // for the document catalog. This hopefully allows us to avoid re-alloactions in the general
        // case, and thus give us better performance.
        // Pack only fully resolved, binary print jobs. Small files benefit too,
        // especially when they include multiple font descriptors.
        let settings = sc.serialize_settings();
        let pack = packable(&settings);
        let capacity = (chunks_byte_len as f32 * 1.1 + 200.0) as usize;
        const BATCH: usize = 64 * 1024;
        // The streaming workspace needs room for the next object across a
        // batch boundary. When the whole estimate fits, write it once and
        // hash it directly without a sizing pass or a larger workspace.
        const WORKSPACE: usize = 2 * BATCH;
        let mut sink = sink.filter(|_| prefix.is_some() || capacity > WORKSPACE);
        let (mut pdf, mut hash) = prefix.unwrap_or_else(|| {
            let mut pdf = Pdf::with_capacity(if sink.is_some() { WORKSPACE } else { capacity });
            settings.pdf_version().set_version(&mut pdf);
            if settings.ascii_compatible && !settings.validator().requires_binary_header() {
                pdf.set_binary_marker(b"AAAA")
            }
            (pdf, SipHasher13::new())
        });
        if pack {
            // The packed byte length depends on compression. Hash exactly
            // the bytes emitted in either mode, without compressing twice.
            // Even tiny cross-reference streams can use the existing worker
            // compressor instead of allocating a second DEFLATE workspace.
            pdf.enable_object_streams(remapped_ref, |data| crate::stream::deflate_member(data, 0));
        } else if sink.is_some() {
            let mut len = pdf.len();
            self.visit_chunks(sc, false, &mut |chunk| {
                len += chunk.renumbered_len(remap);
            })?;
            if let Some(metadata) = &self.metadata {
                let mut next = remapped_ref;
                let mut measure = Pdf::with_capacity(512);
                let header = measure.len();
                metadata.serialize_document_info(&mut next, &mut measure, sc.serialize_settings().configuration);
                len += measure.len() - header;
            }
            hash.write_u64(len as u64);
        }

        let mut failure = None;
        self.visit_chunks(sc, true, &mut |chunk| {
            if failure.is_some() { return; }
            if pack {
                pdf.append_packed(chunk, &mut remapped_ref, remap);
            } else {
                chunk.renumber_into(&mut pdf, remap);
            }
            if let Some(writer) = sink.as_deref_mut() {
                if pdf.len() >= BATCH {
                    hash.write(pdf.as_bytes());
                    failure = pdf.drain_to(writer).err();
                }
            }
        })?;
        if let Some(e) = failure {
            return Err(crate::error::KrillaError::Output(e.kind(), e.to_string()));
        }

        if pack {
            pdf.flush_object_stream(&mut remapped_ref);
        }

        let missing_title = self.metadata.as_ref().is_none_or(|m| m.title.is_none());

        if missing_title {
            sc.register_validation_error(ValidationError::NoDocumentTitle);
        }

        // Write the PDF document info metadata.
        if let Some(metadata) = &self.metadata {
            metadata.serialize_document_info(
                &mut remapped_ref,
                &mut pdf,
                sc.serialize_settings().configuration,
            );
        }

        let instance_id = if pack || sink.is_some() {
            hash.write(pdf.as_bytes());
            base64::engine::general_purpose::STANDARD.encode(hash.finish128().as_u128().to_be_bytes())
        } else {
            stable_hash_base64(pdf.as_bytes())
        };

        let document_id = if let Some(metadata) = &self.metadata {
            if let Some(document_id) = &metadata.document_id {
                stable_hash_base64(&(sc.serialize_settings().pdf_version().as_str(), document_id))
            } else if metadata.title.is_some() && metadata.authors.is_some() {
                stable_hash_base64(&(
                    sc.serialize_settings().pdf_version().as_str(),
                    &metadata.title,
                    &metadata.authors,
                ))
            } else {
                instance_id.clone()
            }
        } else {
            instance_id.clone()
        };

        let mut xmp = XmpWriter::new();
        if let Some(metadata) = &self.metadata {
            metadata.serialize_xmp_metadata(&mut xmp, sc, &instance_id);
        }

        sc.serialize_settings().validator().write_xmp(&mut xmp);

        xmp.num_pages(self.pages.len() as u32);
        xmp.format("application/pdf");
        xmp.instance_id(&instance_id);
        xmp.document_id(&document_id);
        pdf.set_file_id((
            document_id.as_bytes().to_vec(),
            instance_id.as_bytes().to_vec(),
        ));

        xmp.rendition_class(RenditionClass::Proof);
        sc.serialize_settings().pdf_version().write_xmp(&mut xmp);

        let named_destinations = sc.global_objects.named_destinations.take();
        let embedded_files = sc.global_objects.embedded_files.take();

        // We only write a catalog if a page tree exists. Every valid PDF must have one
        // and krilla ensures that there always is one, but for snapshot tests, it can be
        // useful to not write a document catalog if we don't actually need it for the test.
        if self.page_tree.is_some()
            || self.outline.is_some()
            || self.page_label_tree.is_some()
            || self.destination_profiles.is_some()
            || self.struct_tree_root.is_some()
        {
            let meta_ref = if sc.serialize_settings().xmp_metadata {
                let meta_ref = remapped_ref.bump();
                let xmp_buf = xmp.finish(None);
                pdf.stream(meta_ref, xmp_buf.as_bytes())
                    .pair(Name(b"Type"), Name(b"Metadata"))
                    .pair(Name(b"Subtype"), Name(b"XML"));
                Some(meta_ref)
            } else {
                None
            };

            let catalog_ref = remapped_ref.bump();

            let mut catalog = pdf.catalog(catalog_ref);

            if let Some(pt) = &self.page_tree {
                catalog.pages(remap(pt.0));
            }

            if let Some(meta_ref) = meta_ref {
                catalog.metadata(meta_ref);
            }

            if let Some(pl) = &self.page_label_tree {
                catalog.pair(Name(b"PageLabels"), remap(pl.0));
            }

            if let Some(oi) = &self.destination_profiles {
                catalog.pair(Name(b"OutputIntents"), remap(oi.0));
            }

            if let Some(lang) = self.metadata.as_ref().and_then(|m| m.language.as_ref()) {
                catalog.lang(TextStr(lang));
            } else {
                sc.register_validation_error(ValidationError::NoDocumentLanguage);
            }

            if let Some(st) = &self.struct_tree_root {
                catalog.pair(Name(b"StructTreeRoot"), remap(st.0));
                let mut mark_info = catalog.mark_info();
                mark_info.marked(true);
                if sc.serialize_settings().pdf_version() >= PdfVersion::Pdf16
                    && sc.serialize_settings().pdf_version() < PdfVersion::Pdf20
                {
                    // We always set suspects to false because it's required by PDF/UA.
                    mark_info.suspects(false);
                }
                mark_info.finish();
            }

            let write_doc_title = sc
                .serialize_settings()
                .validator()
                .requires_display_doc_title();
            let text_direction = self.metadata.as_ref().and_then(|m| m.text_direction);

            if write_doc_title || text_direction.is_some() {
                let mut vp = catalog.viewer_preferences();

                if write_doc_title {
                    vp.display_doc_title(true);
                }

                if let Some(dir) = text_direction {
                    vp.direction(dir.to_pdf());
                }
            }

            let page_layout = self.metadata.as_ref().and_then(|m| m.page_layout);
            if let Some(layout) = page_layout {
                // TwoPageLeft and TwoPageRight are only available PDF 1.5+
                if sc.serialize_settings().pdf_version() >= PdfVersion::Pdf15
                    || !matches!(layout, PageLayout::TwoPageLeft | PageLayout::TwoPageRight)
                {
                    catalog.page_layout(layout.to_pdf());
                }
            }

            if let Some(ol) = &self.outline {
                catalog.outlines(remap(ol.0));
            }

            let write_embedded_files = sc
                .serialize_settings()
                .validator()
                .write_embedded_files(self.embedded_files.is_empty());

            if !named_destinations.is_empty() || write_embedded_files {
                // Cannot use pdf-writer API here because it requires Ref's, while
                // we write our destinations directly into the array.
                let mut names = catalog.names();

                if !named_destinations.is_empty() {
                    let mut dest_name_tree = names.destinations();
                    let mut dest_name_entries = dest_name_tree.names();

                    // "The Names entries in the leaf (or root) nodes shall
                    // contain the tree’s keys and their associated values,
                    // arranged in key-value pairs and shall be sorted lexically
                    // in ascending order by key. Shorter keys shall appear
                    // before longer ones beginning with the same byte sequence.
                    // Any encoding of the keys may be used as long as it is
                    // self-consistent; keys shall be compared for equality on
                    // a simple byte-by-byte basis."
                    let mut sorted = named_destinations.into_iter().collect::<Vec<_>>();
                    sorted.sort_by(|a, b| a.0.name.as_bytes().cmp(b.0.name.as_bytes()));

                    for (name, dest_ref) in sorted {
                        dest_name_entries.insert(Str(name.name.as_bytes()), remap(dest_ref));
                    }

                    dest_name_entries.finish();
                    dest_name_tree.finish();
                }

                if write_embedded_files {
                    let mut embedded_files_name_tree = names.embedded_files();
                    let mut embedded_name_entries = embedded_files_name_tree.names();

                    for (name, _ref) in &embedded_files {
                        embedded_name_entries.insert(Str(name.as_bytes()), remap(*_ref));
                    }
                }
            }

            if !embedded_files.is_empty()
                && sc
                    .serialize_settings()
                    .validator()
                    .allows_associated_files()
            {
                let mut associated_files = catalog.insert(Name(b"AF")).array().typed();
                for _ref in embedded_files.values() {
                    associated_files.item(remap(*_ref)).finish();
                }
            }

            catalog.finish();
        }

        Ok(pdf)
    }
}

pub(crate) struct EmbeddedPdfChunk {
    pub(crate) original_chunk: Chunk,
    pub(crate) root_ref_mappings: HashMap<Ref, Ref>,
    pub(crate) new_chunk: OnceLock<Chunk>,
}

/// Visits all chunks in a type.
trait Visit {
    fn visit(&self, sc: &mut SerializeContext, f: &mut impl FnMut(&Chunk)) -> KrillaResult<()>;
}

impl Visit for EmbeddedPdfChunk {
    fn visit(&self, sc: &mut SerializeContext, f: &mut impl FnMut(&Chunk)) -> KrillaResult<()> {
        // Now, we have a chunk that contains everything we need to fully embed the PDF, including
        // the pages we wanted to extract into, as well as all their dependencies. The
        // problem is: during the document creation, we already assigned references to the
        // pages (stored in `SerializerContex::page_infos`), but `hayro_write` created new references
        // for those (stored in `result.root_refs`).

        // Because of this, embedded PDF chunks will be renumbered twice: First, we preprocess the
        // chunk such that page/XObjects are reassigned their original references from the serialize
        // context, and all other objects are assigned new, unique references provided by the
        // serialize context. Then, we renumber them once again by treating them like any other chunk.

        // Since we are calling `visit` twice, we also cache the renumbered chunk.

        let renumbered = self.new_chunk.get_or_init(|| {
            let mut remapper = self.root_ref_mappings.clone();

            self.original_chunk
                .renumber(|old| *remapper.entry(old).or_insert_with(|| sc.new_ref()))
        });

        renumbered.visit(sc, f)
    }
}

impl ChunkContainer {
    fn visit_chunks(
        &mut self,
        sc: &mut SerializeContext,
        consume: bool,
        f: &mut impl FnMut(&Chunk),
    ) -> KrillaResult<()> {
        self.page_tree.visit(sc, f)?;
        self.outline.visit(sc, f)?;
        self.page_label_tree.visit(sc, f)?;
        self.destination_profiles.visit(sc, f)?;
        self.struct_tree_root.visit(sc, f)?;
        self.struct_elements.visit(sc, f)?;
        self.page_labels.visit(sc, f)?;
        self.annotations.visit(sc, f)?;
        self.fonts.visit(sc, f)?;
        self.color_spaces.visit(sc, f)?;
        self.icc_profiles.visit(sc, f)?;
        self.destinations.visit(sc, f)?;
        self.ext_g_states.visit(sc, f)?;
        self.masks.visit(sc, f)?;
        self.x_objects.visit(sc, f)?;
        self.shading_functions.visit(sc, f)?;
        self.patterns.visit(sc, f)?;
        for slot in &mut self.pages {
            let page = slot.as_ref().expect("page dictionaries resolved before remapping");
            f(&page.dictionary);
            if let Some(stream) = &page.stream { f(stream.wait()); }
            if consume {
                // Release each input after writing it. Keep the count for XMP.
                *slot = None;
            }
        }
        // The sizing and reference passes must see every object. Once the
        // final writer has consumed an image, its encoded bytes can go.
        if consume {
            for image in self.images.drain(..) {
                image.visit(sc, f)?;
            }
        } else {
            self.images.visit(sc, f)?;
        }
        self.embedded_files.visit(sc, f)?;
        self.embedded_pdfs.visit(sc, f)?;
        Ok(())
    }
}

impl Visit for Chunk {
    fn visit(&self, _: &mut SerializeContext, f: &mut impl FnMut(&Chunk)) -> KrillaResult<()> {
        f(self);
        Ok(())
    }
}

impl Visit for Option<(Ref, Chunk)> {
    fn visit(&self, sc: &mut SerializeContext, f: &mut impl FnMut(&Chunk)) -> KrillaResult<()> {
        if let Some((_, chunk)) = self {
            chunk.visit(sc, f)?;
        }
        Ok(())
    }
}

impl<T: Visit + Send + Sync + 'static> Visit for Deferred<T> {
    fn visit(&self, sc: &mut SerializeContext, f: &mut impl FnMut(&Chunk)) -> KrillaResult<()> {
        self.wait().visit(sc, f)
    }
}

impl<T: Visit> Visit for KrillaResult<T> {
    fn visit(&self, sc: &mut SerializeContext, f: &mut impl FnMut(&Chunk)) -> KrillaResult<()> {
        self.as_ref().map_err(|e| e.clone())?.visit(sc, f)
    }
}

impl<T: Visit> Visit for Vec<T> {
    fn visit(&self, sc: &mut SerializeContext, f: &mut impl FnMut(&Chunk)) -> KrillaResult<()> {
        for field in self {
            field.visit(sc, f)?;
        }
        Ok(())
    }
}
