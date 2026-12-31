//! Object streams for already-numbered print jobs. The writing order of
//! packed dictionaries is independent of the order of page stream drains.
use super::*;
use crate::renumber::{extract_object, patch_object};
use crate::types::Predictor;

const OBJECTS: usize = 256;
// A cell normally fits in this many bytes after renumbering. Padding
// with PDF whitespace aligns repeated fields for the PNG Up predictor.
const STRIDE: usize = 80;
const BYTES: usize = 32 * 1024;
type Deflate = fn(&[u8]) -> Vec<u8>;

// PNG Up selector, entry type, 64-bit file offset or stream ID, 16-bit
// generation or zero-based index. Keep offsets absolute even across drains.
type Entry = [u8; 12];

pub(super) struct Batch {
    entries: Vec<Entry>,
    bodies: Buf,
    header: Buf,
    count: usize,
    structured: bool,
    deflate: Deflate,
}

impl Pdf {
    /// Enable compressed dictionaries and a binary cross-reference stream.
    /// Requires PDF 1.5+, contiguous object IDs and generation zero. Reserve
    /// all source IDs before passing the first unused ID as `next`.
    pub fn enable_object_streams(&mut self, next: Ref, deflate: Deflate) {
        assert!(self.packed.is_none());
        let mut entries = Vec::with_capacity(next.get() as usize + 8);
        entries.resize(next.get() as usize, [0; 12]);
        self.packed = Some(Box::new(Batch {
            entries,
            bodies: Buf::with_capacity(4096),
            header: Buf::with_capacity(1024),
            count: 0,
            structured: false,
            deflate,
        }));
    }

    /// Transfer a chunk, renumbering references once. Only small, generation
    /// zero dictionaries and arrays may enter an object stream. In particular,
    /// the stream object itself and indirect lengths always stay outside.
    pub fn append_packed(
        &mut self,
        chunk: &Chunk,
        next: &mut Ref,
        mut map: impl FnMut(Ref) -> Ref,
    ) {
        self.chunk.buf.limits.merge(chunk.limits());
        let mut batch = self.packed.take().expect("object streams not enabled");
        for (i, &(source, start)) in chunk.offsets.iter().enumerate() {
            let end = chunk.offsets.get(i + 1).map_or(chunk.len(), |v| v.1);
            let (generation, body) =
                extract_object(&chunk.as_bytes()[start..end]).expect("invalid indirect object");
            assert_eq!(generation, 0);
            let id = map(source);
            // The writer terminates streams with "endstream". Classify at the
            // outer boundary, never by searching arbitrary binary data.
            if body.len() <= 128 * 1024
                && ((body.starts_with(b"<<") && body.ends_with(b">>"))
                    || (body.starts_with(b"[") && body.ends_with(b"]")))
            {
                let structured =
                    body.starts_with(b"<<\n  /Type /StructElem\n") && body.len() <= 512;
                if batch.count == OBJECTS
                    || batch.structured != structured
                    || batch.bodies.len() + body.len() > BYTES
                {
                    batch.flush(self, next);
                }
                let e = &mut batch.entries[id.get() as usize];
                assert_eq!(e[1], 0);
                e[1] = 2;
                e[6..10].copy_from_slice(&next.get().to_be_bytes());
                e[10..].copy_from_slice(&(batch.count as u16).to_be_bytes());
                batch.structured = structured;
                let start = batch.header.len();
                batch.header.push_int(id.get());
                batch.header.push(b' ');
                batch.header.push_int(batch.bodies.len() as i32);
                batch.header.push(b' ');
                batch.count += 1;
                patch_object(body, &mut batch.bodies, &mut map);
                if structured {
                    // IDs fit in ten digits, local offsets in five. Split
                    // the header into four fixed-width pairs per row.
                    batch.header.inner.resize(start + STRIDE / 4, b' ');
                    batch
                        .bodies
                        .inner
                        .resize(batch.bodies.len().next_multiple_of(STRIDE), b' ');
                } else {
                    batch.bodies.push(b'\n');
                }
            } else {
                let buf = &mut self.chunk.buf;
                self.chunk.offsets.push((id, buf.len()));
                buf.push_int(id.get());
                buf.extend(b" 0 obj\n");
                patch_object(body, buf, &mut map);
                buf.extend(b"\nendobj\n\n");
            }
        }
        self.packed = Some(batch);
    }

    /// Finish the last object batch before using `next` for metadata.
    pub fn flush_object_stream(&mut self, next: &mut Ref) {
        if let Some(mut batch) = self.packed.take() {
            batch.flush(self, next);
            self.packed = Some(batch);
        }
    }
}

impl Batch {
    fn flush(&mut self, pdf: &mut Pdf, next: &mut Ref) {
        if self.count == 0 {
            return;
        }
        if self.structured {
            self.header
                .inner
                .resize(self.header.len().next_multiple_of(STRIDE), b' ');
        }
        let first = self.header.len();
        self.header.extend(self.bodies.as_slice());
        let data = if self.structured {
            let mut prior = [0; STRIDE];
            self.bodies.inner.clear();
            self.bodies
                .inner
                .reserve(self.header.len() / STRIDE * (STRIDE + 1));
            for row in self.header.as_slice().chunks_exact(STRIDE) {
                self.bodies.push(2);
                let mut delta = [0; STRIDE];
                for i in 0..STRIDE {
                    delta[i] = row[i].wrapping_sub(prior[i]);
                }
                self.bodies.extend(delta);
                prior.copy_from_slice(row);
            }
            (self.deflate)(self.bodies.as_slice())
        } else {
            (self.deflate)(self.header.as_slice())
        };
        let mut stream = pdf.stream(next.bump(), &data);
        stream.pair(Name(b"Type"), Name(b"ObjStm"));
        stream.pair(Name(b"N"), self.count as i32);
        stream.pair(Name(b"First"), first as i32);
        stream.filter(Filter::FlateDecode);
        if self.structured {
            stream
                .decode_parms()
                .predictor(Predictor::PngUp)
                .columns(STRIDE as i32);
        }
        self.header.inner.clear();
        self.bodies.inner.clear();
        self.count = 0;
    }

    pub(super) fn finish_packed(mut self, mut pdf: Pdf) -> Vec<u8> {
        assert_eq!(self.count, 0, "unflushed object stream");
        let start = pdf.emitted + pdf.len();
        let refs = &mut self.entries;
        let last = pdf
            .chunk
            .offsets
            .iter()
            .map(|(r, _)| r.get())
            .max()
            .unwrap_or(0);
        let id = Ref::new((refs.len() as i32).max(last + 1));
        let size = id.get() + 1;
        refs.resize(size as usize, [0; 12]);
        refs[0][10..].copy_from_slice(&u16::MAX.to_be_bytes());
        for (r, offset) in pdf.chunk.offsets.drain(..).chain([(id, start)]) {
            let e = &mut refs[r.get() as usize];
            assert_eq!(e[1], 0, "duplicate indirect reference");
            e[1] = 1;
            e[2..10].copy_from_slice(&(offset as u64).to_be_bytes());
        }
        let mut previous = [0; 12];
        for (i, e) in refs.iter_mut().enumerate() {
            assert!(i == 0 || e[1] != 0, "missing indirect reference");
            let original = *e;
            e[0] = 2;
            for j in 1..12 {
                e[j] = e[j].wrapping_sub(previous[j]);
            }
            previous = original;
        }
        let data = (self.deflate)(refs.as_flattened());
        let mut stream = pdf.chunk.stream(id, &data);
        stream.pair(Name(b"Type"), Name(b"XRef"));
        stream.pair(Name(b"Size"), size);
        stream.insert(Name(b"W")).array().items([1, 8, 2]);
        stream.filter(Filter::FlateDecode);
        stream
            .decode_parms()
            .predictor(Predictor::PngUp)
            .columns(11);
        if let Some(root) = pdf.catalog_id {
            stream.pair(Name(b"Root"), root);
        }
        if let Some(info) = pdf.info_id {
            stream.pair(Name(b"Info"), info);
        }
        if let Some((a, b)) = pdf.file_id {
            stream.insert(Name(b"ID")).array().items([Str(&a), Str(&b)]);
        }
        stream.finish();
        write!(pdf.chunk.buf.inner, "\nstartxref\n{start}\n%%EOF").unwrap();
        pdf.chunk.buf.into_vec()
    }
}
