//! Dependency-free RGB8 PNG encoder: adaptive per-row filters + a real zlib/DEFLATE stream
//! (LZ77 hash chains, fixed Huffman codes), CRC-32 chunk checksums, and an Adler-32 trailer.

const LEN_BASE: [u16; 29] =
    [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LEN_EXTRA: [u32; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145,
    8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u32; 30] =
    [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];

const WINDOW: usize = 32 * 1024;
const HASH_BITS: u32 = 15;
const MAX_CHAIN: usize = 48;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const NO_POS: u32 = u32::MAX;

const CRC_TABLE: [u32; 256] = build_crc_table();

const fn build_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        table[n] = c;
        n += 1;
    }
    table
}

/// IEEE CRC-32 as used by PNG chunks.
#[must_use]
pub fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(0xFFFF_FFFF_u32, |crc, &b| CRC_TABLE[((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8))
}

/// RFC-1950 Adler-32 checksum.
#[must_use]
pub fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in bytes.chunks(5552) {
        for &x in chunk {
            a += u32::from(x);
            b += a;
        }
        a %= 65_521;
        b %= 65_521;
    }
    (b << 16) | a
}

/// Encode tightly packed RGB8 pixels as a PNG (`None` for empty or mismatched buffers).
#[must_use]
pub fn encode_rgb(width: u32, height: u32, rgb: &[u8]) -> Option<Vec<u8>> {
    let (w, h) = (usize::try_from(width).ok()?, usize::try_from(height).ok()?);
    if w == 0 || h == 0 || rgb.len() != w.checked_mul(h)?.checked_mul(3)? {
        return None;
    }
    let filtered = filter_rows(rgb, w * 3, h);
    let mut zlib = vec![0x78, 0x01];
    zlib.extend(deflate(&filtered));
    zlib.extend(adler32(&filtered).to_be_bytes());

    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend(width.to_be_bytes());
    ihdr.extend(height.to_be_bytes());
    ihdr.extend([8, 2, 0, 0, 0]); // 8-bit depth, truecolor RGB, deflate, adaptive filtering, no interlace
    push_chunk(&mut png, b"IHDR", &ihdr)?;
    push_chunk(&mut png, b"IDAT", &zlib)?;
    push_chunk(&mut png, b"IEND", &[])?;
    Some(png)
}

fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) -> Option<()> {
    out.extend(u32::try_from(data.len()).ok()?.to_be_bytes());
    let start = out.len();
    out.extend(kind);
    out.extend(data);
    let crc = crc32(out.get(start..)?);
    out.extend(crc.to_be_bytes());
    Some(())
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    let (pa, pb, pc) = ((p - i16::from(a)).abs(), (p - i16::from(b)).abs(), (p - i16::from(c)).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Apply the PNG filter (None/Sub/Up/Average/Paeth) with the smallest absolute residual sum per row.
fn filter_rows(rgb: &[u8], stride: usize, height: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity((stride + 1) * height);
    let zero = vec![0u8; stride];
    let mut bufs: [Vec<u8>; 5] = std::array::from_fn(|_| vec![0u8; stride]);
    for (y, row) in rgb.chunks_exact(stride).enumerate() {
        let prev =
            if y == 0 { zero.as_slice() } else { rgb.get((y - 1) * stride..y * stride).unwrap_or(zero.as_slice()) };
        for (i, (&x, &b)) in row.iter().zip(prev).enumerate() {
            let a = if i >= 3 { row[i - 3] } else { 0 };
            let c = if i >= 3 { prev[i - 3] } else { 0 };
            bufs[0][i] = x;
            bufs[1][i] = x.wrapping_sub(a);
            bufs[2][i] = x.wrapping_sub(b);
            bufs[3][i] = x.wrapping_sub(((u16::from(a) + u16::from(b)) / 2) as u8);
            bufs[4][i] = x.wrapping_sub(paeth(a, b, c));
        }
        let score = |buf: &Vec<u8>| buf.iter().map(|&v| u64::from((v as i8).unsigned_abs())).sum::<u64>();
        let (best, _) = bufs.iter().enumerate().min_by_key(|(_, buf)| score(buf)).unwrap_or((0, &bufs[0]));
        out.push(best as u8);
        out.extend_from_slice(&bufs[best]);
    }
    out
}

struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    nbits: u32,
}

impl BitWriter {
    fn put(&mut self, bits: u32, n: u32) {
        self.acc |= u64::from(bits) << self.nbits;
        self.nbits += n;
        while self.nbits >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.nbits -= 8;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.nbits > 0 {
            self.out.push(self.acc as u8);
        }
        self.out
    }
}

/// Huffman codes are packed MSB-first, DEFLATE bit streams LSB-first.
fn reversed(code: u32, len: u32) -> u32 {
    code.reverse_bits() >> (32 - len)
}

fn put_litlen(w: &mut BitWriter, sym: usize) {
    let s = sym as u32;
    let (code, len) = match s {
        0..=143 => (0x30 + s, 8),
        144..=255 => (0x190 + s - 144, 9),
        256..=279 => (s - 256, 7),
        _ => (0xC0 + s - 280, 8),
    };
    w.put(reversed(code, len), len);
}

fn put_match(w: &mut BitWriter, len: usize, dist: usize) {
    let li = LEN_BASE.partition_point(|&b| usize::from(b) <= len).saturating_sub(1);
    put_litlen(w, 257 + li);
    if LEN_EXTRA[li] > 0 {
        w.put((len - usize::from(LEN_BASE[li])) as u32, LEN_EXTRA[li]);
    }
    let di = DIST_BASE.partition_point(|&b| usize::from(b) <= dist).saturating_sub(1);
    w.put(reversed(di as u32, 5), 5);
    if DIST_EXTRA[di] > 0 {
        w.put((dist - usize::from(DIST_BASE[di])) as u32, DIST_EXTRA[di]);
    }
}

fn hash3(data: &[u8], i: usize) -> usize {
    let v = (u32::from(data[i]) << 16) | (u32::from(data[i + 1]) << 8) | u32::from(data[i + 2]);
    (v.wrapping_mul(0x9E37_79B1) >> (32 - HASH_BITS)) as usize
}

/// Single final fixed-Huffman DEFLATE block with greedy LZ77 matching over a 32 KiB window.
fn deflate(data: &[u8]) -> Vec<u8> {
    let mut w = BitWriter { out: Vec::with_capacity(data.len() / 4 + 64), acc: 0, nbits: 0 };
    w.put(1, 1); // BFINAL
    w.put(1, 2); // BTYPE = 01 (fixed Huffman)
    let n = data.len();
    let mut head = vec![NO_POS; 1 << HASH_BITS];
    let mut prev = vec![NO_POS; WINDOW];
    let insert = |head: &mut Vec<u32>, prev: &mut Vec<u32>, pos: usize| {
        if pos + MIN_MATCH <= n {
            let h = hash3(data, pos);
            prev[pos % WINDOW] = head[h];
            head[h] = pos as u32;
        }
    };
    let mut i = 0;
    while i < n {
        let (mut best_len, mut best_dist) = (0, 0);
        if i + MIN_MATCH <= n {
            let max_len = (n - i).min(MAX_MATCH);
            let mut cand = head[hash3(data, i)];
            let mut chain = 0;
            while cand != NO_POS && chain < MAX_CHAIN {
                let c = cand as usize;
                if c >= i || i - c > WINDOW {
                    break;
                }
                if data[c + best_len] == data[i + best_len] {
                    let len = data[c..].iter().zip(&data[i..i + max_len]).take_while(|(a, b)| a == b).count();
                    if len > best_len {
                        (best_len, best_dist) = (len, i - c);
                        if len == max_len {
                            break;
                        }
                    }
                }
                cand = prev[c % WINDOW];
                chain += 1;
            }
        }
        if best_len >= MIN_MATCH {
            put_match(&mut w, best_len, best_dist);
            for pos in i..i + best_len {
                insert(&mut head, &mut prev, pos);
            }
            i += best_len;
        } else {
            put_litlen(&mut w, usize::from(data[i]));
            insert(&mut head, &mut prev, i);
            i += 1;
        }
    }
    put_litlen(&mut w, 256);
    w.finish()
}
