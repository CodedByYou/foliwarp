// Both short and long jobs can put page dictionaries in object streams. Count decoded
// page objects so that skipped, repeated and truncated pages still fail.
pub fn visit_packed(pdf: &[u8], mut visit: impl FnMut(&[u8])) {
    use std::io::Read;
    let mut rest = pdf;
    let marker = b"/Type /ObjStm";
    while let Some(pos) = rest.windows(marker.len()).position(|w| w == marker) {
        rest = &rest[pos..];
        let at = rest.windows(7).position(|w| w == b"stream\n").unwrap();
        let header = std::str::from_utf8(&rest[..at]).unwrap();
        let number = |field| -> usize {
            header
                .split_once(field)
                .unwrap()
                .1
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap()
        };
        let mut input = flate2::read::ZlibDecoder::new(&rest[at + 7..]);
        let mut decoded = Vec::new();
        input.read_to_end(&mut decoded).unwrap();
        if header.contains("/Predictor 12") {
            let width = number("/Columns ");
            let mut prev = vec![0u8; width];
            let mut data = Vec::new();
            assert_eq!(decoded.len() % (width + 1), 0);
            for row in decoded.chunks_exact(width + 1) {
                assert_eq!(row[0], 2);
                for (a, &b) in prev.iter_mut().zip(&row[1..]) {
                    *a = a.wrapping_add(b);
                }
                data.extend_from_slice(&prev);
            }
            decoded = data;
        }
        let (index, bodies) = decoded.split_at(number("/First "));
        let mut offsets: Vec<usize> = std::str::from_utf8(index)
            .unwrap()
            .split_whitespace()
            .skip(1)
            .step_by(2)
            .map(|s| s.parse().unwrap())
            .collect();
        assert_eq!(offsets.len(), number("/N "));
        assert_eq!(offsets[0], 0);
        offsets.push(bodies.len());
        for pair in offsets.windows(2) {
            visit(&bodies[pair[0]..pair[1]]);
        }
        rest = &rest[at + 7 + input.total_in() as usize..];
    }
    assert!(pdf.windows(11).any(|w| w == b"/Type /XRef"));
}

/// Expose packed objects to the same dictionary assertions as direct objects.
pub fn objects(pdf: &[u8]) -> Vec<u8> {
    let mut bytes = pdf.to_vec();
    if pdf.windows(13).any(|w| w == b"/Type /ObjStm") {
        visit_packed(pdf, |object| {
            bytes.extend_from_slice(object);
            bytes.extend_from_slice(b"\nendobj\n");
        });
    }
    bytes
}
