//! Self-contained ISO/IEC 18004 QR Code SVG encoder (Byte mode, ECC Level M, Versions 1..=10).
//!
//! Supports up to 213 UTF-8 bytes with zero external crates or third-party CDNs so
//! event QR posters work offline on venue LANs under strict `img-src 'self'` CSP.

use std::fmt::Write as _;

struct VersionSpec {
    version: usize,
    total_data_cw: usize,
    ec_per_block: usize,
    g1_blocks: usize,
    g1_data_cw: usize,
    g2_blocks: usize,
    g2_data_cw: usize,
    align_centers: &'static [usize],
}

/// ISO/IEC 18004 Table 9 parameters for Error Correction Level M, Versions 1..=10.
const VERSION_SPECS_M: [VersionSpec; 10] = [
    VersionSpec { version: 1,  total_data_cw: 16,  ec_per_block: 10, g1_blocks: 1, g1_data_cw: 16, g2_blocks: 0, g2_data_cw: 0,  align_centers: &[] },
    VersionSpec { version: 2,  total_data_cw: 28,  ec_per_block: 16, g1_blocks: 1, g1_data_cw: 28, g2_blocks: 0, g2_data_cw: 0,  align_centers: &[6, 18] },
    VersionSpec { version: 3,  total_data_cw: 44,  ec_per_block: 26, g1_blocks: 1, g1_data_cw: 44, g2_blocks: 0, g2_data_cw: 0,  align_centers: &[6, 22] },
    VersionSpec { version: 4,  total_data_cw: 64,  ec_per_block: 18, g1_blocks: 2, g1_data_cw: 32, g2_blocks: 0, g2_data_cw: 0,  align_centers: &[6, 26] },
    VersionSpec { version: 5,  total_data_cw: 86,  ec_per_block: 24, g1_blocks: 2, g1_data_cw: 43, g2_blocks: 0, g2_data_cw: 0,  align_centers: &[6, 30] },
    VersionSpec { version: 6,  total_data_cw: 108, ec_per_block: 16, g1_blocks: 4, g1_data_cw: 27, g2_blocks: 0, g2_data_cw: 0,  align_centers: &[6, 34] },
    VersionSpec { version: 7,  total_data_cw: 124, ec_per_block: 18, g1_blocks: 4, g1_data_cw: 31, g2_blocks: 0, g2_data_cw: 0,  align_centers: &[6, 22, 38] },
    VersionSpec { version: 8,  total_data_cw: 154, ec_per_block: 22, g1_blocks: 2, g1_data_cw: 38, g2_blocks: 2, g2_data_cw: 39, align_centers: &[6, 24, 42] },
    VersionSpec { version: 9,  total_data_cw: 182, ec_per_block: 22, g1_blocks: 3, g1_data_cw: 36, g2_blocks: 2, g2_data_cw: 37, align_centers: &[6, 26, 46] },
    VersionSpec { version: 10, total_data_cw: 216, ec_per_block: 26, g1_blocks: 4, g1_data_cw: 43, g2_blocks: 1, g2_data_cw: 44, align_centers: &[6, 28, 50] },
];

pub struct QrMatrix {
    #[allow(dead_code)]
    pub version: usize,
    pub size: usize,
    modules: Vec<bool>,
}

impl QrMatrix {
    pub fn get(&self, row: usize, col: usize) -> bool {
        self.modules[row * self.size + col]
    }
}

/// Encode `data` as an ISO/IEC 18004 QR code (Byte mode, ECC Level M) and render a crisp SVG.
pub fn encode_qr_svg(data: &str) -> Result<String, String> {
    let qr = encode_qr_matrix(data.as_bytes())?;
    Ok(render_svg(&qr, 4))
}

/// Encode raw bytes into an ECC-M QR matrix (Versions 1..=10, up to 213 bytes).
pub fn encode_qr_matrix(data: &[u8]) -> Result<QrMatrix, String> {
    let spec = select_version(data.len())
        .ok_or_else(|| format!("QR payload too long ({} bytes; max 213 bytes)", data.len()))?;

    let data_codewords = encode_byte_data(data, spec);
    let interleaved = add_ec_and_interleave(&data_codewords, spec);

    let size = spec.version * 4 + 17;
    let mut is_func = vec![false; size * size];
    let mut base = vec![false; size * size];

    place_function_patterns(spec, size, &mut base, &mut is_func);
    place_data_bits(size, &interleaved, &mut base, &is_func);

    let mut best_mask = 0u8;
    let mut best_penalty = u32::MAX;
    let mut best_modules = Vec::new();

    for mask in 0u8..8 {
        let mut candidate = base.clone();
        apply_mask(size, mask, &mut candidate, &is_func);
        place_format_info(size, mask, &mut candidate);
        if spec.version >= 7 {
            place_version_info(size, spec.version, &mut candidate);
        }
        let penalty = evaluate_penalty(size, &candidate);
        if penalty < best_penalty {
            best_penalty = penalty;
            best_mask = mask;
            best_modules = candidate;
        }
    }
    let _ = best_mask;

    Ok(QrMatrix {
        version: spec.version,
        size,
        modules: best_modules,
    })
}

fn select_version(byte_len: usize) -> Option<&'static VersionSpec> {
    for spec in &VERSION_SPECS_M {
        let count_bits = if spec.version <= 9 { 8 } else { 16 };
        let needed_bits = 4 + count_bits + byte_len * 8;
        if needed_bits <= spec.total_data_cw * 8 {
            return Some(spec);
        }
    }
    None
}

fn push_bits(bits: &mut Vec<bool>, val: u32, len: usize) {
    for shift in (0..len).rev() {
        bits.push(((val >> shift) & 1) != 0);
    }
}

fn encode_byte_data(data: &[u8], spec: &VersionSpec) -> Vec<u8> {
    let capacity_bits = spec.total_data_cw * 8;
    let mut bits = Vec::with_capacity(capacity_bits);

    // Byte mode indicator (0100)
    push_bits(&mut bits, 0b0100, 4);
    let count_bits = if spec.version <= 9 { 8 } else { 16 };
    push_bits(&mut bits, data.len() as u32, count_bits);

    for &b in data {
        push_bits(&mut bits, b as u32, 8);
    }

    // Terminator (up to 4 zero bits)
    let term_len = (capacity_bits - bits.len()).min(4);
    push_bits(&mut bits, 0, term_len);

    // Pad to byte boundary
    while bits.len() % 8 != 0 {
        bits.push(false);
    }

    let mut codewords = Vec::with_capacity(spec.total_data_cw);
    for chunk in bits.as_chunks::<8>().0 {
        let mut byte = 0u8;
        for &bit in chunk {
            byte = (byte << 1) | u8::from(bit);
        }
        codewords.push(byte);
    }

    // Alternating pad bytes 0xEC, 0x11
    let pad_bytes = [0xECu8, 0x11u8];
    let mut pad_idx = 0usize;
    while codewords.len() < spec.total_data_cw {
        codewords.push(pad_bytes[pad_idx & 1]);
        pad_idx += 1;
    }

    codewords
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut res = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            res ^= a;
        }
        let carry = (a & 0x80) != 0;
        a <<= 1;
        if carry {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    res
}

fn rs_generator_poly(ec_len: usize) -> Vec<u8> {
    let mut poly = vec![1u8];
    let mut root = 1u8;
    for _ in 0..ec_len {
        let mut next = vec![0u8; poly.len() + 1];
        for (i, &coef) in poly.iter().enumerate() {
            next[i] ^= coef;
            next[i + 1] ^= gf_mul(coef, root);
        }
        poly = next;
        root = gf_mul(root, 2);
    }
    poly
}

fn rs_compute_ec(data: &[u8], ec_len: usize) -> Vec<u8> {
    let gen = rs_generator_poly(ec_len);
    let mut rem = vec![0u8; ec_len];
    for &byte in data {
        let factor = byte ^ rem[0];
        rem.rotate_left(1);
        rem[ec_len - 1] = 0;
        if factor != 0 {
            for i in 0..ec_len {
                rem[i] ^= gf_mul(gen[i + 1], factor);
            }
        }
    }
    rem
}

fn add_ec_and_interleave(data: &[u8], spec: &VersionSpec) -> Vec<u8> {
    let mut data_blocks: Vec<&[u8]> = Vec::new();
    let mut ec_blocks: Vec<Vec<u8>> = Vec::new();
    let mut offset = 0usize;

    for _ in 0..spec.g1_blocks {
        let block = &data[offset..offset + spec.g1_data_cw];
        offset += spec.g1_data_cw;
        ec_blocks.push(rs_compute_ec(block, spec.ec_per_block));
        data_blocks.push(block);
    }
    for _ in 0..spec.g2_blocks {
        let block = &data[offset..offset + spec.g2_data_cw];
        offset += spec.g2_data_cw;
        ec_blocks.push(rs_compute_ec(block, spec.ec_per_block));
        data_blocks.push(block);
    }

    let max_data_len = spec.g1_data_cw.max(spec.g2_data_cw);
    let mut out = Vec::with_capacity(
        spec.total_data_cw + (spec.g1_blocks + spec.g2_blocks) * spec.ec_per_block,
    );

    for i in 0..max_data_len {
        for block in &data_blocks {
            if i < block.len() {
                out.push(block[i]);
            }
        }
    }
    for i in 0..spec.ec_per_block {
        for ec in &ec_blocks {
            out.push(ec[i]);
        }
    }

    out
}

fn set_func(size: usize, row: usize, col: usize, dark: bool, grid: &mut [bool], is_func: &mut [bool]) {
    let idx = row * size + col;
    grid[idx] = dark;
    is_func[idx] = true;
}

fn place_finder(size: usize, top: usize, left: usize, grid: &mut [bool], is_func: &mut [bool]) {
    for dr in -1i32..=7 {
        for dc in -1i32..=7 {
            let r = top as i32 + dr;
            let c = left as i32 + dc;
            if r < 0 || c < 0 || r >= size as i32 || c >= size as i32 {
                continue;
            }
            let dark = (0..=6).contains(&dr)
                && (0..=6).contains(&dc)
                && (dr == 0 || dr == 6 || dc == 0 || dc == 6 || ((2..=4).contains(&dr) && (2..=4).contains(&dc)));
            set_func(size, r as usize, c as usize, dark, grid, is_func);
        }
    }
}

fn place_alignment(size: usize, center_r: usize, center_c: usize, grid: &mut [bool], is_func: &mut [bool]) {
    for dr in -2i32..=2 {
        for dc in -2i32..=2 {
            let r = (center_r as i32 + dr) as usize;
            let c = (center_c as i32 + dc) as usize;
            let dist = dr.abs().max(dc.abs());
            let dark = dist == 0 || dist == 2;
            set_func(size, r, c, dark, grid, is_func);
        }
    }
}

fn place_function_patterns(spec: &VersionSpec, size: usize, grid: &mut [bool], is_func: &mut [bool]) {
    // Timing patterns
    for i in 0..size {
        set_func(size, 6, i, i % 2 == 0, grid, is_func);
        set_func(size, i, 6, i % 2 == 0, grid, is_func);
    }

    // Three 7x7 finder patterns + 1-module separators
    place_finder(size, 0, 0, grid, is_func);
    place_finder(size, 0, size - 7, grid, is_func);
    place_finder(size, size - 7, 0, grid, is_func);

    // Alignment patterns (skip corners overlapping the 3 finder patterns)
    let centers = spec.align_centers;
    let last = centers.len().saturating_sub(1);
    for (ri, &r) in centers.iter().enumerate() {
        for (ci, &c) in centers.iter().enumerate() {
            let overlaps_finder = (ri == 0 && ci == 0)
                || (ri == 0 && ci == last)
                || (ri == last && ci == 0);
            if !overlaps_finder {
                place_alignment(size, r, c, grid, is_func);
            }
        }
    }

    // Reserve format information strips + fixed dark module at (size - 8, 8)
    for i in 0..=8 {
        if i != 6 {
            set_func(size, 8, i, false, grid, is_func);
            set_func(size, i, 8, false, grid, is_func);
        }
    }
    for i in 0..8 {
        set_func(size, 8, size - 1 - i, false, grid, is_func);
    }
    for i in 0..7 {
        set_func(size, size - 1 - i, 8, false, grid, is_func);
    }
    set_func(size, size - 8, 8, true, grid, is_func);

    // Reserve version info blocks for V7..=V10
    if spec.version >= 7 {
        for i in 0..18 {
            let a = i / 3;
            let b = size - 11 + (i % 3);
            set_func(size, b, a, false, grid, is_func);
            set_func(size, a, b, false, grid, is_func);
        }
    }
}

fn place_data_bits(size: usize, codewords: &[u8], grid: &mut [bool], is_func: &[bool]) {
    let mut bit_idx = 0usize;
    let total_bits = codewords.len() * 8;
    let mut upward = true;
    let mut right = size as i32 - 1;

    while right >= 1 {
        if right == 6 {
            right -= 1; // Skip vertical timing pattern column
        }
        for step in 0..size {
            let row = if upward { size - 1 - step } else { step };
            for offset in 0..2 {
                let col = (right - offset) as usize;
                let idx = row * size + col;
                if !is_func[idx] {
                    let dark = if bit_idx < total_bits {
                        let cw = codewords[bit_idx / 8];
                        let shift = 7 - (bit_idx % 8);
                        ((cw >> shift) & 1) != 0
                    } else {
                        false
                    };
                    grid[idx] = dark;
                    bit_idx += 1;
                }
            }
        }
        upward = !upward;
        right -= 2;
    }
}

fn mask_condition(mask: u8, r: usize, c: usize) -> bool {
    match mask {
        0 => (r + c).is_multiple_of(2),
        1 => r.is_multiple_of(2),
        2 => c.is_multiple_of(3),
        3 => (r + c).is_multiple_of(3),
        4 => ((r / 2) + (c / 3)).is_multiple_of(2),
        5 => ((r * c) % 2) + ((r * c) % 3) == 0,
        6 => (((r * c) % 2) + ((r * c) % 3)).is_multiple_of(2),
        7 => (((r + c) % 2) + ((r * c) % 3)).is_multiple_of(2),
        _ => false,
    }
}

fn apply_mask(size: usize, mask: u8, grid: &mut [bool], is_func: &[bool]) {
    for r in 0..size {
        for c in 0..size {
            let idx = r * size + c;
            if !is_func[idx] && mask_condition(mask, r, c) {
                grid[idx] = !grid[idx];
            }
        }
    }
}

/// Compute 15-bit BCH(15, 5) format bits for ECC Level M (`0b00`) and mask `0..=7`.
fn compute_format_bits_m(mask: u8) -> u16 {
    let data = (mask as u16) & 0x7; // ECC M indicator = 0b00 in upper 2 bits
    let mut rem = data;
    for _ in 0..10 {
        rem = (rem << 1) ^ ((rem >> 9) * 0x537);
    }
    ((data << 10) | rem) ^ 0x5412
}

fn place_format_info(size: usize, mask: u8, grid: &mut [bool]) {
    let bits = compute_format_bits_m(mask);
    let bit = |i: usize| -> bool { ((bits >> i) & 1) != 0 };

    // Copy 1: top-left around finder (MSB=14 at (8,0), LSB=0 at (0,8))
    let copy1: [(usize, usize); 15] = [
        (0, 8), (1, 8), (2, 8), (3, 8), (4, 8), (5, 8), (7, 8),
        (8, 8), (8, 7), (8, 5), (8, 4), (8, 3), (8, 2), (8, 1), (8, 0),
    ];
    for (i, &(r, c)) in copy1.iter().enumerate() {
        grid[r * size + c] = bit(i);
    }

    // Copy 2: top-right horizontal (LSB=0 at (8, size-1) .. bit 7 at (8, size-8))
    //         and bottom-left vertical (bit 8 at (size-7, 8) .. MSB=14 at (size-1, 8))
    for i in 0..8 {
        grid[8 * size + (size - 1 - i)] = bit(i);
    }
    for i in 0..7 {
        grid[(size - 7 + i) * size + 8] = bit(8 + i);
    }
    grid[(size - 8) * size + 8] = true;
}

/// Compute 18-bit BCH(18, 6) version info bits for versions 7..=40.
fn compute_version_bits(version: usize) -> u32 {
    let mut rem = version as u32;
    for _ in 0..12 {
        rem = (rem << 1) ^ ((rem >> 11) * 0x1F25);
    }
    ((version as u32) << 12) | rem
}

fn place_version_info(size: usize, version: usize, grid: &mut [bool]) {
    let bits = compute_version_bits(version);
    for i in 0..18 {
        let dark = ((bits >> i) & 1) != 0;
        let a = i / 3;
        let b = size - 11 + (i % 3);
        grid[b * size + a] = dark;
        grid[a * size + b] = dark;
    }
}

fn evaluate_penalty(size: usize, grid: &[bool]) -> u32 {
    let mut penalty = 0u32;

    // Rule 1: adjacent modules in row/column with same color (>= 5)
    for r in 0..size {
        let mut run_color = grid[r * size];
        let mut run_len = 1u32;
        for c in 1..size {
            let v = grid[r * size + c];
            if v == run_color {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    penalty += 3 + (run_len - 5);
                }
                run_color = v;
                run_len = 1;
            }
        }
        if run_len >= 5 {
            penalty += 3 + (run_len - 5);
        }
    }
    for c in 0..size {
        let mut run_color = grid[c];
        let mut run_len = 1u32;
        for r in 1..size {
            let v = grid[r * size + c];
            if v == run_color {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    penalty += 3 + (run_len - 5);
                }
                run_color = v;
                run_len = 1;
            }
        }
        if run_len >= 5 {
            penalty += 3 + (run_len - 5);
        }
    }

    // Rule 2: 2x2 blocks of same color
    for r in 0..(size - 1) {
        for c in 0..(size - 1) {
            let v = grid[r * size + c];
            if v == grid[r * size + c + 1]
                && v == grid[(r + 1) * size + c]
                && v == grid[(r + 1) * size + c + 1]
            {
                penalty += 3;
            }
        }
    }

    // Rule 4: balance of dark vs light modules
    let dark_count = grid.iter().filter(|&&b| b).count() as i32;
    let total = (size * size) as i32;
    let deviation = ((dark_count * 20 - total * 10).abs() + total - 1) / total - 1;
    penalty += (deviation.max(0) as u32) * 10;

    penalty
}

fn render_svg(qr: &QrMatrix, quiet_zone: usize) -> String {
    let dim = qr.size + quiet_zone * 2;
    let mut svg = String::with_capacity(qr.size * qr.size * 4);
    let _ = write!(
        svg,
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {dim} {dim}" shape-rendering="crispEdges" role="img" aria-label="QR Code"><rect width="100%" height="100%" fill="#ffffff"/><path fill="#000000" d=""##
    );
    for r in 0..qr.size {
        for c in 0..qr.size {
            if qr.get(r, c) {
                let x = c + quiet_zone;
                let y = r + quiet_zone;
                let _ = write!(svg, "M{x},{y}h1v1h-1z");
            }
        }
    }
    svg.push_str(r#""/></svg>"#);
    svg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_version_and_reed_solomon_match_iso_18004_spec() {
        // ISO/IEC 18004 Table C.1: ECC M (00) + mask 0 == 0x5412
        assert_eq!(compute_format_bits_m(0), 0x5412);
        // ISO/IEC 18004 Annex D: Version 7 == 0x07C94
        assert_eq!(compute_version_bits(7), 0x07C94);

        // Verify Reed-Solomon codeword polynomial evaluates to 0 at every generator root α^0..α^{ec-1}
        let sample_data = b"https://klangdeck.example/login?token=abc123";
        let ec_len = 18;
        let ec = rs_compute_ec(sample_data, ec_len);
        let mut codeword = sample_data.to_vec();
        codeword.extend_from_slice(&ec);

        let mut root = 1u8;
        for power in 0..ec_len {
            let mut acc = 0u8;
            for &b in &codeword {
                acc = gf_mul(acc, root) ^ b;
            }
            assert_eq!(acc, 0, "RS syndrome failed at root α^{power}");
            root = gf_mul(root, 2);
        }
    }

    #[test]
    fn encodes_urls_into_valid_svg_with_intact_finder_patterns() {
        let url = "https://party.klangdeck.example/login?token=AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_";
        let qr = encode_qr_matrix(url.as_bytes()).unwrap();
        assert_eq!(qr.size, qr.version * 4 + 17);
        assert!(qr.version >= 4 && qr.version <= 10);

        // Top-left, top-right, and bottom-left finder corners must be dark
        for &(r, c) in &[
            (0, 0),
            (0, 6),
            (6, 0),
            (3, 3),
            (0, qr.size - 7),
            (3, qr.size - 4),
            (qr.size - 7, 0),
            (qr.size - 4, 3),
        ] {
            assert!(qr.get(r, c), "expected dark finder module at ({r}, {c})");
        }
        // Dark module at (size - 8, 8)
        assert!(qr.get(qr.size - 8, 8));

        let svg = encode_qr_svg(url).unwrap();
        assert!(svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""));
        assert!(svg.ends_with("</svg>"));
        assert!(svg.contains("<path fill=\"#000000\""));

        // Over-capacity payload returns a clean error instead of panicking
        let huge = "a".repeat(300);
        assert!(encode_qr_svg(&huge).is_err());
    }
}
