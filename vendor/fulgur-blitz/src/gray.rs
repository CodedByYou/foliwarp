// Encode only 8-bit luminosity masks at the print profile's JPEG quality.
// Use the existing Rust encoder's tables, transforms and bitstream writer.
// Flat shadow regions repeat blocks, so reuse their coefficients within
// each image. DC deltas still depend on every preceding block.
use libjpeg_turbo_rs::{
    encode::{
        huffman_encode::{BitWriter, HuffmanEncoder, build_huff_table},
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

fn blocks(pixels: &[u8], w: usize, h: usize, mut emit: impl FnMut(&[i16; 64]) -> bool) -> bool {
    let transform = detect_encoder().fdct_quantize;
    let mut above = vec![[0i16; 64]; w.div_ceil(8)];
    let mut prior = [0u8; 64];
    let mut quantized = [0i16; 64];
    let mut first = true;
    for y in (0..h).step_by(8) {
        let same = y >= 8 && y + 8 <= h && pixels[(y - 8) * w..y * w] == pixels[y * w..(y + 8) * w];
        for (i, coeff) in above.iter_mut().enumerate() {
            if !same {
                let x = i * 8;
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
                *coeff = quantized;
            }
            if !emit(coeff) {
                return false;
            }
        }
    }
    true
}

// Store equal adjacent tiles once. The cap keeps a noisy or unusually
// narrow mask from allocating a second full image in DCT coefficients.
#[cfg(feature = "compact-streams")]
fn optimized(pixels: &[u8], w: usize, h: usize) -> Option<Vec<u8>> {
    use libjpeg_turbo_rs::encode::huff_opt::{
        gather_ac_symbols, gather_dc_symbol, gen_optimal_table,
    };
    const MAX_RUNS: usize = 2048;
    let mut runs = Vec::<([i16; 64], u32)>::new();
    let complete = blocks(pixels, w, h, |block| {
        if let Some((prev, count)) = runs.last_mut()
            && prev == block
        {
            *count += 1;
        } else if runs.len() == MAX_RUNS {
            return false;
        } else {
            runs.push((*block, 1));
        }
        true
    });
    if !complete {
        return None;
    }
    let (mut df, mut af) = ([0; 257], [0; 257]);
    let mut last_dc = 0;
    for (block, count) in &runs {
        gather_dc_symbol(block[0] - last_dc, &mut df);
        df[0] += count - 1;
        last_dc = block[0];
        if block[1..].iter().all(|&x| x == 0) {
            af[0] += count;
        } else {
            for _ in 0..*count {
                gather_ac_symbols(block, &mut af);
            }
        }
    }
    let (db, dv) = gen_optimal_table(&df);
    let (ab, av) = gen_optimal_table(&af);
    let dc = build_huff_table(&db, &dv);
    let ac = build_huff_table(&ab, &av);
    let mut buffer = BitWriter::new(pixels.len() / 48 + 512);
    last_dc = 0;
    for (block, count) in runs {
        HuffmanEncoder::encode_block(&mut buffer, &block, &mut last_dc, &dc, &ac);
        if count > 1 && block[1..].iter().all(|&x| x == 0) {
            // A repeated flat block is just a zero DC delta and EOB.
            let bits = dc.ehufsi[0] + ac.ehufsi[0];
            let pair = (u32::from(dc.ehufco[0]) << ac.ehufsi[0]) | u32::from(ac.ehufco[0]);
            for _ in 1..count {
                buffer.put_bits(pair, bits);
            }
        } else {
            for _ in 1..count {
                HuffmanEncoder::encode_block(&mut buffer, &block, &mut last_dc, &dc, &ac);
            }
        }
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
    blocks(pixels, w, h, |coeff| {
        HuffmanEncoder::encode_block(&mut buffer, coeff, &mut last_dc, &dc, &ac);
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
