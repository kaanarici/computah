use crate::driver::{DriverError, clamp_screenshot_region};
use crate::protocol::{CapturedImage, OcrBox, Rect};
use base64::{Engine, engine::general_purpose::STANDARD};

pub type WindowCapture = (CapturedImage, Vec<OcrBox>, Option<Rect>);

pub fn window_capture(
    window_id: u64, bounds: Rect, backend: &str, full: (u32, u32), region: Option<Rect>,
    encoded: Option<Vec<u8>>, pixels: impl FnOnce() -> Option<Vec<u8>>,
) -> Result<WindowCapture, DriverError> {
    let applied = region.map(|rect| clamp_screenshot_region(rect, full.0, full.1)).transpose()?;
    let (scale_x, scale_y) = super::planner::compute_scale_factors(bounds, full.0, full.1);
    let (width, height) = applied.map_or(full, |rect| (rect.width as u32, rect.height as u32));
    let encode = || {
        let mut rgb = pixels()?;
        if let Some(rect) = applied {
            let stride = full.0 as usize * 3;
            let row_bytes = width as usize * 3;
            if rgb.len() != stride.checked_mul(full.1 as usize)? { return None; }
            for row in 0..height as usize {
                let start = (rect.y as usize + row) * stride + rect.x as usize * 3;
                rgb.copy_within(start..start + row_bytes, row * row_bytes);
            }
            rgb.truncate(row_bytes * height as usize);
        }
        encode_rgb(width, height, &rgb, PNG_BUDGET)
    };
    let png = encoded.filter(|_| applied.is_none()).or_else(encode).ok_or_else(|| DriverError::new("PNG encoding failed"))?;
    let image = CapturedImage {
        data_url: format!("data:image/png;base64,{}", STANDARD.encode(png)), width, height, scale_x, scale_y,
        window_id, captured_bounds: bounds, capture_backend: Some(backend.to_string()), frame_hash: None, unchanged: false,
    };
    Ok((image, Vec::new(), applied))
}

pub fn rgb_from_bgra(bgra: &[u8], source: (u32, u32), target: (u32, u32)) -> Option<Vec<u8>> {
    let (sw, sh) = (usize::try_from(source.0).ok()?, usize::try_from(source.1).ok()?);
    let (tw, th) = (usize::try_from(target.0).ok()?, usize::try_from(target.1).ok()?);
    if tw == 0 || th == 0 || tw > sw || th > sh || bgra.len() != sw.checked_mul(sh)?.checked_mul(4)? {
        return None;
    }
    let mut rgb = Vec::new();
    rgb.try_reserve_exact(tw.checked_mul(th)?.checked_mul(3)?).ok()?;
    if (sw, sh) == (tw, th) {
        for pixel in bgra.as_chunks::<4>().0 {
            rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
        }
        return Some(rgb);
    }
    // Area averaging in integer subpixel units. Each output pixel has total weight sw * sh.
    let stride = sw;
    let (sw, sh, tw, th) = (sw as u64, sh as u64, tw as u64, th as u64);
    let area = sw * sh;
    area.checked_mul(256)?;
    for y in 0..th {
        let (top, bottom) = (y * sh, (y + 1) * sh);
        for x in 0..tw {
            let (left, right) = (x * sw, (x + 1) * sw);
            let mut sum = [0u64; 3];
            for sy in top / th..bottom.div_ceil(th) {
                let wy = bottom.min((sy + 1) * th) - top.max(sy * th);
                for sx in left / tw..right.div_ceil(tw) {
                    let wx = right.min((sx + 1) * tw) - left.max(sx * tw);
                    let pixel = &bgra[(sy as usize * stride + sx as usize) * 4..][..3];
                    let weight = wx * wy;
                    for (acc, channel) in sum.iter_mut().zip(pixel.iter().rev()) {
                        *acc += u64::from(*channel) * weight;
                    }
                }
            }
            rgb.extend(sum.map(|s| ((s + area / 2) / area) as u8));
        }
    }
    Some(rgb)
}

const fn crc_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut i = 0;
    while i < table.len() {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = (c >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(c & 1));
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

pub fn crc32(data: &[u8]) -> u32 {
    const CRC: [u32; 256] = crc_table();
    !data.iter().fold(u32::MAX, |c, &b| CRC[((c as u8) ^ b) as usize] ^ (c >> 8))
}

pub fn adler32(raw: &[u8]) -> u32 {
    let (a, b) = raw.chunks(5552).fold((1u32, 0u32), |(a, b), chunk| {
        let (a, b) = chunk.iter().fold((a, b), |(a, b), &byte| {
            let a = a + u32::from(byte);
            (a, b + a)
        });
        (a % 65521, b % 65521)
    });
    (b << 16) | a
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) -> Option<()> {
    const CRC: [u32; 256] = crc_table();
    out.extend(u32::try_from(data.len()).ok()?.to_be_bytes());
    out.extend(kind);
    out.extend(data);
    let crc = kind.iter().chain(data).fold(u32::MAX, |c, &b| CRC[((c as u8) ^ b) as usize] ^ (c >> 8));
    out.extend((!crc).to_be_bytes());
    Some(())
}

const LENGTH_BASE: [u16; 29] =
    [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const DISTANCE_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145,
    8193, 12289, 16385, 24577,
];
const WINDOW: usize = 32768;

struct Bits {
    bytes: Vec<u8>,
    pending: u32,
    count: u8,
}

impl Bits {
    fn write(&mut self, bits: u16, n: u8) {
        self.pending |= u32::from(bits) << self.count;
        self.count += n;
        while self.count >= 8 {
            self.bytes.push(self.pending as u8);
            self.pending >>= 8;
            self.count -= 8;
        }
    }

    fn huffman(&mut self, code: u16, n: u8) {
        self.write(code.reverse_bits() >> (16 - n), n);
    }

    fn symbol(&mut self, symbol: u16) {
        match symbol {
            0..=143 => self.huffman(symbol + 0x30, 8),
            144..=255 => self.huffman(symbol - 144 + 0x190, 9),
            256..=279 => self.huffman(symbol - 256, 7),
            _ => self.huffman(symbol - 280 + 0xc0, 8),
        }
    }

    fn repeat(&mut self, length: usize, distance: usize) {
        let length = length as u16;
        let distance = distance as u16;
        let l = LENGTH_BASE.partition_point(|&base| base <= length) - 1;
        let d = DISTANCE_BASE.partition_point(|&base| base <= distance) - 1;
        self.symbol(257 + l as u16);
        if (8..28).contains(&l) {
            self.write(length - LENGTH_BASE[l], (l / 4 - 1) as u8);
        }
        self.huffman(d as u16, 5);
        if d >= 4 {
            self.write(distance - DISTANCE_BASE[d], (d / 2 - 1) as u8);
        }
    }
}

fn hash(raw: &[u8], at: usize) -> usize {
    let word = (u32::from(raw[at]) << 16) | (u32::from(raw[at + 1]) << 8) | u32::from(raw[at + 2]);
    (word.wrapping_mul(0x9e37_79b1) >> 16) as usize
}

fn deflate(raw: &[u8], budget: usize) -> Option<Vec<u8>> {
    let mut bits = Bits { bytes: vec![0x78, 0x01], pending: 0, count: 0 };
    bits.write(0b011, 3); // BFINAL and fixed Huffman block.
    let absent = u32::MAX;
    let mut head = vec![absent; 1 << 16];
    let mut previous = vec![absent; WINDOW];
    let mut at = 0;
    u32::try_from(raw.len()).ok()?;
    while at < raw.len() {
        if bits.bytes.len() > budget {
            return None;
        }
        let max = (raw.len() - at).min(258);
        let (mut longest, mut distance) = (2, 0);
        if max >= 3 {
            let mut candidate = head[hash(raw, at)] as usize;
            for _ in 0..6 {
                if candidate >= at || at - candidate > WINDOW {
                    break;
                }
                if raw[candidate..candidate + 3] == raw[at..at + 3] && raw[candidate + longest] == raw[at + longest] {
                    let len = 3 + raw[candidate + 3..candidate + max]
                        .iter()
                        .zip(&raw[at + 3..at + max])
                        .take_while(|(a, b)| a == b)
                        .count();
                    if len > longest {
                        longest = len;
                        distance = at - candidate;
                        if len == max {
                            break;
                        }
                    }
                }
                candidate = previous[candidate % WINDOW] as usize;
            }
        }
        let advance = if distance == 0 {
            bits.symbol(u16::from(raw[at]));
            1
        } else {
            bits.repeat(longest, distance);
            longest
        };
        for pos in at..(at + advance).min(raw.len().saturating_sub(2)) {
            let bucket = hash(raw, pos);
            previous[pos % WINDOW] = head[bucket];
            head[bucket] = pos as u32;
        }
        at += advance;
    }
    bits.symbol(256);
    if bits.count != 0 {
        bits.bytes.push(bits.pending as u8);
    }
    bits.bytes.extend(adler32(raw).to_be_bytes());
    (bits.bytes.len() <= budget).then_some(bits.bytes)
}

fn paeth(left: u8, up: u8, upper_left: u8) -> u8 {
    let (a, b, c) = (i16::from(left), i16::from(up), i16::from(upper_left));
    let p = a + b - c;
    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
    if pa <= pb && pa <= pc {
        left
    } else if pb <= pc {
        up
    } else {
        upper_left
    }
}

fn filtered_rgb(row: usize, rgb: &[u8]) -> Option<Vec<u8>> {
    let mut raw = Vec::new();
    raw.try_reserve_exact(rgb.len().checked_add(rgb.len() / row)?).ok()?;
    let mut sub = vec![0u8; row];
    let mut paeth_row = vec![0u8; row];
    for (y, line) in rgb.chunks_exact(row).enumerate() {
        let mut sub_cost = 0u64;
        let mut paeth_cost = 0u64;
        let prev = (y > 0).then(|| &rgb[(y - 1) * row..y * row]);
        for (x, &pixel) in line.iter().enumerate() {
            let left = if x >= 3 { line[x - 3] } else { 0 };
            let up = prev.map_or(0, |p| p[x]);
            let upper_left = if x >= 3 { prev.map_or(0, |p| p[x - 3]) } else { 0 };
            sub[x] = pixel.wrapping_sub(left);
            paeth_row[x] = pixel.wrapping_sub(paeth(left, up, upper_left));
            sub_cost += u64::from((sub[x] as i8).unsigned_abs());
            paeth_cost += u64::from((paeth_row[x] as i8).unsigned_abs());
        }
        let (filter, bytes) = if paeth_cost < sub_cost { (4, &paeth_row) } else { (1, &sub) };
        raw.push(filter);
        raw.extend(bytes);
    }
    Some(raw)
}

pub fn encode_rgb(width: u32, height: u32, rgb: &[u8], budget: usize) -> Option<Vec<u8>> {
    let row = usize::try_from(width).ok()?.checked_mul(3)?;
    if row == 0 || height == 0 || rgb.len() != row.checked_mul(height as usize)? {
        return None;
    }
    let zlib = deflate(&filtered_rgb(row, rgb)?, budget.checked_sub(57)?)?;
    let mut out = Vec::new();
    out.try_reserve_exact(zlib.len().checked_add(57)?).ok()?;
    out.extend(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = [0u8; 13];
    ihdr[..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8..10].copy_from_slice(&[8, 2]);
    chunk(&mut out, b"IHDR", &ihdr)?;
    chunk(&mut out, b"IDAT", &zlib)?;
    chunk(&mut out, b"IEND", &[])?;
    Some(out)
}

pub const PNG_BUDGET: usize = (crate::MAX_NDJSON_LINE_BYTES - 256 * 1024) / 4 * 3;

pub fn fit_bgra(
    bgra: &[u8],
    source: (u32, u32),
    mut target: (u32, u32),
    budget: usize,
) -> Option<(Vec<u8>, u32, u32)> {
    loop {
        let rgb = rgb_from_bgra(bgra, source, target)?;
        if let Some(encoded) = encode_rgb(target.0, target.1, &rgb, budget) {
            return Some((encoded, target.0, target.1));
        }
        if target == (1, 1) {
            return None;
        }
        // Lossless compression cannot fit arbitrary pixels into the wire budget at full size.
        target = (
            target.0.saturating_mul(3).div_ceil(4).min(target.0 - 1).max(1),
            target.1.saturating_mul(3).div_ceil(4).min(target.1 - 1).max(1),
        );
    }
}
