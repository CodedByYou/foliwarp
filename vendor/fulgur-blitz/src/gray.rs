// Encode only 8-bit luminosity masks at the print profile's JPEG quality.
// Use the existing Rust encoder's tables, transforms and bitstream writer.
// Flat shadow regions repeat blocks, so reuse their coefficients within
// each image. DC deltas still depend on every preceding block.
use libjpeg_turbo_rs::{
    encode::{
        huffman_encode::{BitWriter, HuffTable, HuffmanEncoder, build_huff_table},
        marker_writer as markers,
        pipeline::compute_reciprocal,
        tables::*,
    },
    simd::{QuantDivisors, detect_encoder},
};
use std::sync::LazyLock;

static LUMA: LazyLock<QuantDivisors> = LazyLock::new(|| {
    let divisors = STD_LUMINANCE_QUANT_TABLE.map(|v| u16::from(v) * 8);
    let parts = divisors.map(compute_reciprocal);
    let reciprocals = parts.map(|v| v.0);
    let corrections = parts.map(|v| v.1);
    let scales = parts.map(|v| v.2);
    let shifts = parts.map(|v| v.3);
    QuantDivisors {
        divisors,
        reciprocals,
        corrections,
        scales,
        shifts,
        divisors_zigzag: ZIGZAG_ORDER.map(|i| divisors[i]),
        reciprocals_zigzag: ZIGZAG_ORDER.map(|i| reciprocals[i]),
        corrections_zigzag: ZIGZAG_ORDER.map(|i| corrections[i]),
        scales_zigzag: ZIGZAG_ORDER.map(|i| scales[i]),
        shifts_zigzag: ZIGZAG_ORDER.map(|i| shifts[i]),
        // Integer DCT only.
        float_divisors: [0.; 64],
        float_divisors_zigzag: [0.; 64],
    }
});

fn blocks(
    pixels: &[u8],
    w: usize,
    h: usize,
    mut emit: impl FnMut(&[([i16; 64], u32)], bool) -> bool,
) -> bool {
    let transform = detect_encoder().fdct_quantize;
    let mut above = Vec::<([i16; 64], u32)>::with_capacity(w.div_ceil(8));
    let mut prior = [0u8; 64];
    let mut quantized = [0i16; 64];
    let mut first = true;
    for y in (0..h).step_by(8) {
        let same = y >= 8 && y + 8 <= h && pixels[(y - 8) * w..y * w] == pixels[y * w..(y + 8) * w];
        // A repeated band has exactly the same runs. Keep them grouped
        // until entropy coding, where the DC predictor crosses rows.
        if !same {
            above.clear();
            for x in (0..w).step_by(8) {
                let mut tile = [0u8; 64];
                if x + 8 <= w && y + 8 <= h {
                    for (dy, row) in tile.chunks_exact_mut(8).enumerate() {
                        let off = (y + dy) * w + x;
                        row.copy_from_slice(&pixels[off..off + 8]);
                    }
                } else {
                    for (dy, row) in tile.chunks_exact_mut(8).enumerate() {
                        let off = (y + dy).min(h - 1) * w + x;
                        let len = (w - x).min(8);
                        row[..len].copy_from_slice(&pixels[off..off + len]);
                        row[len..].fill(pixels[off + len - 1]);
                    }
                }
                if first || tile != prior {
                    let mut block = tile.map(|v| i16::from(v) - 128);
                    transform(&mut block, &LUMA, &mut quantized);
                    prior = tile;
                    first = false;
                }
                if let Some((coeff, count)) = above.last_mut()
                    && *coeff == quantized
                {
                    *count += 1;
                } else {
                    above.push((quantized, 1));
                }
            }
        }
        if !emit(&above, same) {
            return false;
        }
    }
    true
}

// The first block depends on the preceding DC. For repeated flat blocks
// only the zero-delta and end-of-block codes remain. Concatenate copies
// of that pair within the bit writer’s 32-bit operand limit.
fn write_run(
    buffer: &mut BitWriter,
    block: &[i16; 64],
    count: u32,
    last_dc: &mut i16,
    dc: &HuffTable,
    ac: &HuffTable,
) {
    HuffmanEncoder::encode_block(buffer, block, last_dc, dc, ac);
    if count == 1 {
        return;
    }
    if block[1..].iter().any(|&x| x != 0) {
        for _ in 1..count {
            HuffmanEncoder::encode_block(buffer, block, last_dc, dc, ac);
        }
        return;
    }
    let mut bits = dc.ehufsi[0] + ac.ehufsi[0];
    let mut pair = (u32::from(dc.ehufco[0]) << ac.ehufsi[0]) | u32::from(ac.ehufco[0]);
    let mut copies = count - 1;
    while copies >= 2 && bits <= 16 {
        if copies % 2 != 0 {
            buffer.put_bits(pair, bits);
        }
        pair |= pair << bits;
        bits *= 2;
        copies /= 2;
    }
    for _ in 0..copies {
        buffer.put_bits(pair, bits);
    }
}

// Store equal adjacent tiles once. The cap keeps a noisy or unusually
// narrow mask from allocating a second full image in DCT coefficients.
#[cfg(feature = "compact-streams")]
fn optimized(pixels: &[u8], w: usize, h: usize) -> Option<Vec<u8>> {
    use libjpeg_turbo_rs::encode::huff_opt::{
        gather_ac_symbols, gather_dc_symbol, gen_optimal_table,
    };
    const MAX_RUNS: usize = 2048;
    // Store repeated 8-row bands once. Retain the original limit on
    // logical runs so that the choice of Huffman tables stays identical.
    let mut runs = Vec::<([i16; 64], u32)>::new();
    let mut bands = Vec::<(usize, u32)>::new();
    let mut logical_runs = 0;
    let complete = blocks(pixels, w, h, |row, same| {
        let merged = runs.last().is_some_and(|(prev, _)| prev == &row[0].0);
        logical_runs += row.len() - usize::from(merged);
        if logical_runs > MAX_RUNS {
            return false;
        }
        if same {
            bands.last_mut().unwrap().1 += 1;
        } else {
            runs.extend_from_slice(row);
            bands.push((runs.len(), 1));
        }
        true
    });
    if !complete {
        return None;
    }
    let (mut df, mut af) = ([0; 257], [0; 257]);
    let mut last_dc = 0;
    let mut start = 0;
    for &(end, copies) in &bands {
        // Only the first DC difference can change when the band repeats.
        // Subsequent copies start with the final DC of this same band.
        let mut repeated_dc = runs[end - 1].0[0];
        for (block, count) in &runs[start..end] {
            gather_dc_symbol(block[0] - last_dc, &mut df);
            if copies > 1 {
                let delta = (block[0] - repeated_dc).unsigned_abs();
                df[(u16::BITS - delta.leading_zeros()) as usize] += copies - 1;
                repeated_dc = block[0];
            }
            df[0] += (count - 1) * copies;
            last_dc = block[0];
            let total = count * copies;
            if block[1..].iter().all(|&x| x == 0) {
                af[0] += total;
            } else if total == 1 {
                gather_ac_symbols(block, &mut af);
            } else {
                let mut frequency = [0; 257];
                gather_ac_symbols(block, &mut frequency);
                for (v, n) in af.iter_mut().zip(frequency) {
                    *v += n * total;
                }
            }
        }
        start = end;
    }
    let (db, dv) = gen_optimal_table(&df);
    let (ab, av) = gen_optimal_table(&af);
    let dc = build_huff_table(&db, &dv);
    let ac = build_huff_table(&ab, &av);
    let mut buffer = BitWriter::new(pixels.len() / 48 + 512);
    last_dc = 0;
    start = 0;
    for (end, copies) in bands {
        for _ in 0..copies {
            for (block, count) in &runs[start..end] {
                write_run(&mut buffer, block, *count, &mut last_dc, &dc, &ac);
            }
        }
        start = end;
    }
    Some(finish(buffer, w, h, (&db, &dv), (&ab, &av)))
}

pub(super) fn encode(pixels: &[u8], w: usize, h: usize) -> Vec<u8> {
    #[cfg(feature = "compact-streams")]
    if let Some(bytes) = optimized(pixels, w, h) {
        return bytes;
    }
    let dc = build_huff_table(&DC_LUMINANCE_BITS, &DC_LUMINANCE_VALUES);
    let ac = build_huff_table(&AC_LUMINANCE_BITS, &AC_LUMINANCE_VALUES);
    let mut buffer = BitWriter::new(pixels.len() / 12 + 512);
    let mut last_dc = 0;
    blocks(pixels, w, h, |row, _| {
        for (coeff, count) in row {
            write_run(&mut buffer, coeff, *count, &mut last_dc, &dc, &ac);
        }
        true
    });
    finish(
        buffer,
        w,
        h,
        (&DC_LUMINANCE_BITS, &DC_LUMINANCE_VALUES),
        (&AC_LUMINANCE_BITS, &AC_LUMINANCE_VALUES),
    )
}

fn finish(
    mut buffer: BitWriter,
    w: usize,
    h: usize,
    dc: (&[u8; 17], &[u8]),
    ac: (&[u8; 17], &[u8]),
) -> Vec<u8> {
    buffer.flush();
    let mut out = Vec::with_capacity(buffer.data().len() + 340);
    markers::write_soi(&mut out);
    markers::write_app0_jfif(&mut out);
    markers::write_dqt(&mut out, 0, &STD_LUMINANCE_QUANT_TABLE.map(u16::from));
    markers::write_sof0(&mut out, w as u16, h as u16, &[(1, 1, 1, 0)]);
    markers::write_dht(&mut out, 0, 0, dc.0, dc.1);
    markers::write_dht(&mut out, 1, 0, ac.0, ac.1);
    markers::write_sos(&mut out, &[(1, 0, 0)]);
    out.extend_from_slice(buffer.data());
    markers::write_eoi(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use libjpeg_turbo_rs::{PixelFormat, Subsampling, compress};

    #[cfg(feature = "compact-streams")]
    #[test]
    fn repeated_bands_keep_dc_history_and_table_fallback() {
        // Identical horizontal stripes must retain the first DC jump at
        // every band boundary. Test a partial final tile as well.
        for w in [17, 64, 255] {
            let row = (0..w)
                .map(|x| ((x * 23 + 7) % 256) as u8)
                .collect::<Vec<_>>();
            let pixels = row.repeat(73);
            let jpeg = optimized(&pixels, w, 73).unwrap();
            let decoded = libjpeg_turbo_rs::decompress(&jpeg).unwrap();
            assert_eq!(decoded.width, w);
            assert_eq!(decoded.height, 73);
            for scan in decoded.data.chunks_exact(w * 8).skip(1) {
                assert_eq!(scan, &decoded.data[..w * 8]);
            }
        }
        let stripes = [0u8, 255].map(|v| [v; 8]).concat().repeat(32);
        assert!(optimized(&stripes.repeat(256), 512, 256).is_some());
        assert!(optimized(&stripes.repeat(264), 512, 264).is_none());
    }

    #[test]
    fn flat_runs_match_individual_blocks_across_bit_and_dc_boundaries() {
        let dc = build_huff_table(&DC_LUMINANCE_BITS, &DC_LUMINANCE_VALUES);
        let ac = build_huff_table(&AC_LUMINANCE_BITS, &AC_LUMINANCE_VALUES);
        let mut expected = BitWriter::new(16);
        let mut actual = BitWriter::new(16);
        let (mut prev, mut last) = (0, 0);
        for count in 1..=257 {
            let mut block = [0; 64];
            block[0] = (count % 31) as i16 - 15;
            if count % 13 == 0 {
                block[17] = 2;
            }
            for _ in 0..count {
                HuffmanEncoder::encode_block(&mut expected, &block, &mut prev, &dc, &ac);
            }
            write_run(&mut actual, &block, count, &mut last, &dc, &ac);
            assert_eq!(prev, last);
        }
        expected.flush();
        actual.flush();
        assert_eq!(expected.data(), actual.data());
    }

    #[test]
    fn grayscale_parity_on_edges_and_repeated_tiles() {
        for (w, h) in [
            (1, 1),
            (1, 22),
            (33, 3),
            (8, 8),
            (9, 17),
            (48, 49),
            (435, 310),
            (127, 126),
            (1025, 143),
        ] {
            for kind in 0..4 {
                let pixels: Vec<_> = (0..w * h)
                    .map(|i| match kind {
                        0 => 255,
                        1 => (i % w) as u8,
                        2 => (i / w) as u8,
                        _ => ((i as u64 * 2654435761) >> 21) as u8,
                    })
                    .collect();
                let reference =
                    compress(&pixels, w, h, PixelFormat::Grayscale, 50, Subsampling::S444).unwrap();
                let actual = encode(&pixels, w, h);
                #[cfg(not(feature = "compact-streams"))]
                assert_eq!(actual, reference, "{w}x{h}, pattern {kind}");
                #[cfg(feature = "compact-streams")]
                {
                    use libjpeg_turbo_rs::decompress;
                    assert_eq!(
                        decompress(&actual).unwrap().data,
                        decompress(&reference).unwrap().data,
                        "{w}x{h}, pattern {kind}"
                    );
                }
            }
        }
    }
}
