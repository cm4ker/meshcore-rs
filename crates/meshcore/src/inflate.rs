//! Compact streaming RFC 1951 (DEFLATE) and RFC 1950 (zlib) decompressor.
//!
//! Designed for small flash and heap footprint (~1.5 KiB code, ~1.1 KiB state vs ~8 KiB code and
//! ~11 KiB state for `miniz_oxide`). Uses 32-bit bit buffering, canonical Huffman decoding without
//! lookup tables, and non-mutating peek so any call can suspend on [`Status::NeedInput`] or
//! [`Status::NeedOutput`] at arbitrary byte boundaries and resume cleanly.

/// Result of one [`Inflate::decompress`] call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    /// End of stream reached (including verified Adler-32 trailer for zlib streams).
    Done,
    /// More compressed input bytes are required to continue.
    NeedInput,
    /// The caller's output room (`max_write`) is full; flush output and call again.
    NeedOutput,
    /// Corrupt, malformed, or unsupported stream.
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum State {
    ZlibHeader,
    BlockHeader,
    StoredLen,
    StoredNlen,
    StoredData,
    DynHeader,
    DynClLens,
    DynTreeLens,
    DynTreeRle,
    Decode,
    MatchLenExtra,
    MatchDist,
    MatchDistExtra,
    CopyMatch,
    ZlibTrailerHi,
    ZlibTrailerLo,
    Done,
    Failed,
}

enum Decode {
    Sym(u16, u8),
    NeedInput,
    Invalid,
}

/// Code-length alphabet order (RFC 1951 §3.2.7).
const CL_ORDER: [u8; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

/// Streaming DEFLATE / zlib decompressor (~1.1 KiB).
pub(crate) struct Inflate {
    bitbuf: u32,
    bitcnt: u8,
    zlib: bool,
    bfinal: bool,
    state: State,
    extra: u8,
    rle_val: u8,
    hclen: u8,
    lit_max: u8,
    dist_max: u8,
    /// Number of valid dictionary bytes currently available in the output window (saturates at 32 KiB).
    window_filled: u16,
    hlit: u16,
    hdist: u16,
    idx: u16,
    rem: u16,
    dist: u16,
    adler_s1: u32,
    adler_s2: u32,
    lit_counts: [u16; 16],
    lit_syms: [u16; 288],
    dist_counts: [u16; 16],
    dist_syms: [u16; 32],
    /// Scratch buffer for dynamic Huffman code lengths (max 286 + 30 = 316) and fixed-tree setup (288).
    code_lengths: [u8; 320],
}

impl Inflate {
    pub(crate) fn new(zlib: bool) -> Self {
        Self {
            bitbuf: 0,
            bitcnt: 0,
            zlib,
            bfinal: false,
            state: if zlib { State::ZlibHeader } else { State::BlockHeader },
            extra: 0,
            rle_val: 0,
            hclen: 0,
            lit_max: 0,
            dist_max: 0,
            window_filled: 0,
            hlit: 0,
            hdist: 0,
            idx: 0,
            rem: 0,
            dist: 0,
            adler_s1: 1,
            adler_s2: 0,
            lit_counts: [0; 16],
            lit_syms: [0; 288],
            dist_counts: [0; 16],
            dist_syms: [0; 32],
            code_lengths: [0; 320],
        }
    }

    #[inline(never)]
    fn take(&mut self, n: u8) -> Option<u32> {
        if self.bitcnt < n {
            return None;
        }
        let v = self.bitbuf & ((1u32 << n) - 1);
        self.bitbuf >>= n;
        self.bitcnt -= n;
        Some(v)
    }

    #[inline(always)]
    fn drop_bits(&mut self, n: u8) {
        self.bitbuf >>= n;
        self.bitcnt -= n;
    }

    fn finish_block(&mut self) {
        if self.bfinal {
            if self.zlib {
                let skip = self.bitcnt & 7;
                self.drop_bits(skip);
                self.state = State::ZlibTrailerHi;
            } else {
                self.state = State::Done;
            }
        } else {
            self.state = State::BlockHeader;
        }
    }

    fn fail(&mut self) -> Status {
        self.state = State::Failed;
        Status::Failed
    }

    /// Decompress from `input` into `out` starting at `out_pos`, writing at most `max_write` bytes.
    ///
    /// When `wrap` is `true`, `out` is a ring buffer (must be at least 32 KiB for arbitrary streams)
    /// and writes wrap modulo `out.len()`. When `wrap` is `false`, `out` is a linear buffer.
    ///
    /// Returns `(status, bytes_consumed_from_input, bytes_written_to_out)`.
    #[inline(never)]
    pub(crate) fn decompress(
        &mut self, input: &[u8], out: &mut [u8], out_pos: usize, max_write: usize, wrap: bool,
    ) -> (Status, usize, usize) {
        let mut in_pos = 0usize;
        let mut pos = out_pos;
        let mut written = 0usize;
        let max_write = if out.is_empty() {
            0
        } else if wrap {
            max_write
        } else {
            max_write.min(out.len().saturating_sub(out_pos))
        };

        let status = loop {
            match self.state {
                State::Done => break Status::Done,
                State::Failed => break Status::Failed,
                _ => {}
            }

            // Single refill point guarantees 25..=32 bits whenever input bytes remain; every
            // atomic bit consumption below needs at most 16 bits.
            while self.bitcnt <= 24 && in_pos < input.len() {
                self.bitbuf |= (input[in_pos] as u32) << self.bitcnt;
                self.bitcnt += 8;
                in_pos += 1;
            }

            let mut emit: Option<u8> = None;

            match self.state {
                State::Done | State::Failed => unreachable!(),

                State::ZlibHeader => {
                    let Some(v) = self.take(16) else { break Status::NeedInput };
                    let cmf = (v & 0xFF) as u16;
                    let flg = (v >> 8) as u16;
                    if (cmf & 0x0F) != 8 || (cmf >> 4) > 7 || (flg & 0x20) != 0 || ((cmf << 8) | flg) % 31 != 0 {
                        break self.fail();
                    }
                    self.state = State::BlockHeader;
                }

                State::BlockHeader => {
                    let Some(hdr) = self.take(3) else { break Status::NeedInput };
                    self.bfinal = (hdr & 1) != 0;
                    match hdr >> 1 {
                        0 => {
                            let skip = self.bitcnt & 7;
                            self.drop_bits(skip);
                            self.state = State::StoredLen;
                        }
                        1 => {
                            // Fixed Huffman tables (RFC 1951 §3.2.6).
                            for (i, l) in self.code_lengths[..288].iter_mut().enumerate() {
                                *l = if i < 144 { 8 } else if i < 256 { 9 } else if i < 280 { 7 } else { 8 };
                            }
                            let Ok(lmax) = build_tree(&self.code_lengths[..288], &mut self.lit_counts, &mut self.lit_syms, 0)
                            else {
                                break self.fail();
                            };
                            self.lit_max = lmax;
                            for l in &mut self.code_lengths[..32] {
                                *l = 5;
                            }
                            let Ok(dmax) = build_tree(&self.code_lengths[..32], &mut self.dist_counts, &mut self.dist_syms, 0)
                            else {
                                break self.fail();
                            };
                            self.dist_max = dmax;
                            self.state = State::Decode;
                        }
                        2 => self.state = State::DynHeader,
                        _ => break self.fail(),
                    }
                }

                State::StoredLen => {
                    let Some(len) = self.take(16) else { break Status::NeedInput };
                    self.rem = len as u16;
                    self.state = State::StoredNlen;
                }

                State::StoredNlen => {
                    let Some(nlen) = self.take(16) else { break Status::NeedInput };
                    if self.rem != !(nlen as u16) {
                        break self.fail();
                    }
                    if self.rem == 0 {
                        self.finish_block();
                    } else {
                        self.state = State::StoredData;
                    }
                }

                State::StoredData => {
                    if written == max_write {
                        break Status::NeedOutput;
                    }
                    let Some(b) = self.take(8) else { break Status::NeedInput };
                    emit = Some(b as u8);
                    self.rem -= 1;
                    if self.rem == 0 {
                        self.finish_block();
                    }
                }

                State::DynHeader => {
                    let Some(v) = self.take(14) else { break Status::NeedInput };
                    let hlit = (v & 0x1F) as u16 + 257;
                    let hdist = ((v >> 5) & 0x1F) as u16 + 1;
                    let hclen = ((v >> 10) & 0x0F) as u8 + 4;
                    if hlit > 286 || hdist > 30 {
                        break self.fail();
                    }
                    self.hlit = hlit;
                    self.hdist = hdist;
                    self.hclen = hclen;
                    self.idx = 0;
                    for l in &mut self.code_lengths[..19] {
                        *l = 0;
                    }
                    self.state = State::DynClLens;
                }

                State::DynClLens => {
                    if self.idx < self.hclen as u16 {
                        let Some(v) = self.take(3) else { break Status::NeedInput };
                        self.code_lengths[CL_ORDER[self.idx as usize] as usize] = v as u8;
                        self.idx += 1;
                    } else {
                        // Reuse `lit_counts`/`lit_syms` temporarily to hold the code-length tree.
                        let Ok(cl_max) = build_tree(&self.code_lengths[..19], &mut self.lit_counts, &mut self.lit_syms[..19], 0)
                        else {
                            break self.fail();
                        };
                        self.lit_max = cl_max;
                        self.idx = 0;
                        self.state = State::DynTreeLens;
                    }
                }

                State::DynTreeLens => {
                    let total = self.hlit + self.hdist;
                    if self.idx == total {
                        // End-of-block symbol (256) must have a non-zero code length.
                        if self.code_lengths[256] == 0 {
                            break self.fail();
                        }
                        let hlit = self.hlit as usize;
                        let Ok(lmax) = build_tree(&self.code_lengths[..hlit], &mut self.lit_counts, &mut self.lit_syms, 1)
                        else {
                            break self.fail();
                        };
                        self.lit_max = lmax;
                        let Ok(dmax) =
                            build_tree(&self.code_lengths[hlit..total as usize], &mut self.dist_counts, &mut self.dist_syms, 2)
                        else {
                            break self.fail();
                        };
                        self.dist_max = dmax;
                        self.state = State::Decode;
                    } else {
                        match decode_sym(self.bitbuf, self.bitcnt, &self.lit_counts, &self.lit_syms[..19], self.lit_max) {
                            Decode::NeedInput => break Status::NeedInput,
                            Decode::Invalid => break self.fail(),
                            Decode::Sym(sym, n) => {
                                self.drop_bits(n);
                                if sym < 16 {
                                    self.code_lengths[self.idx as usize] = sym as u8;
                                    self.idx += 1;
                                } else {
                                    let (extra, base, val) = match sym {
                                        16 => {
                                            if self.idx == 0 {
                                                break self.fail();
                                            }
                                            (2u8, 3u16, self.code_lengths[self.idx as usize - 1])
                                        }
                                        17 => (3, 3, 0),
                                        18 => (7, 11, 0),
                                        _ => break self.fail(),
                                    };
                                    self.extra = extra;
                                    self.dist = base;
                                    self.rle_val = val;
                                    self.state = State::DynTreeRle;
                                }
                            }
                        }
                    }
                }

                State::DynTreeRle => {
                    let Some(e) = self.take(self.extra) else { break Status::NeedInput };
                    let count = self.dist + e as u16;
                    if self.idx + count > self.hlit + self.hdist {
                        break self.fail();
                    }
                    for l in &mut self.code_lengths[self.idx as usize..(self.idx + count) as usize] {
                        *l = self.rle_val;
                    }
                    self.idx += count;
                    self.state = State::DynTreeLens;
                }

                State::Decode => {
                    match decode_sym(self.bitbuf, self.bitcnt, &self.lit_counts, &self.lit_syms, self.lit_max) {
                        Decode::NeedInput => break Status::NeedInput,
                        Decode::Invalid => break self.fail(),
                        Decode::Sym(sym, n) => {
                            if sym < 256 {
                                if written == max_write {
                                    break Status::NeedOutput;
                                }
                                self.drop_bits(n);
                                emit = Some(sym as u8);
                            } else if sym == 256 {
                                self.drop_bits(n);
                                self.finish_block();
                            } else if sym <= 285 {
                                let (base, extra) = len_info(sym - 257);
                                self.drop_bits(n);
                                self.dist = base;
                                self.extra = extra;
                                self.state = State::MatchLenExtra;
                            } else {
                                break self.fail();
                            }
                        }
                    }
                }

                State::MatchLenExtra => {
                    let Some(e) = self.take(self.extra) else { break Status::NeedInput };
                    self.rem = self.dist + e as u16;
                    self.state = State::MatchDist;
                }

                State::MatchDist => {
                    match decode_sym(self.bitbuf, self.bitcnt, &self.dist_counts, &self.dist_syms, self.dist_max) {
                        Decode::NeedInput => break Status::NeedInput,
                        Decode::Invalid => break self.fail(),
                        Decode::Sym(dsym, n) => {
                            if dsym >= 30 {
                                break self.fail();
                            }
                            let (base, extra) = dist_info(dsym);
                            self.drop_bits(n);
                            self.dist = base;
                            self.extra = extra;
                            self.state = State::MatchDistExtra;
                        }
                    }
                }

                State::MatchDistExtra => {
                    let Some(e) = self.take(self.extra) else { break Status::NeedInput };
                    let dist = self.dist + e as u16;
                    if dist == 0 || dist > self.window_filled || dist as usize > out.len() {
                        break self.fail();
                    }
                    self.dist = dist;
                    self.state = State::CopyMatch;
                }

                State::CopyMatch => {
                    if written == max_write {
                        break Status::NeedOutput;
                    }
                    let d = self.dist as usize;
                    let src = if pos >= d { pos - d } else { out.len() + pos - d };
                    emit = Some(out[src]);
                    self.rem -= 1;
                    if self.rem == 0 {
                        self.state = State::Decode;
                    }
                }

                State::ZlibTrailerHi => {
                    let Some(v) = self.take(16) else { break Status::NeedInput };
                    if (v as u16).swap_bytes() as u32 != self.adler_s2 {
                        break self.fail();
                    }
                    self.state = State::ZlibTrailerLo;
                }

                State::ZlibTrailerLo => {
                    let Some(v) = self.take(16) else { break Status::NeedInput };
                    if (v as u16).swap_bytes() as u32 != self.adler_s1 {
                        break self.fail();
                    }
                    self.state = State::Done;
                }
            }

            // Single byte-emission path shared by literals, stored blocks, and back-references.
            if let Some(b) = emit {
                out[pos] = b;
                pos += 1;
                if wrap && pos == out.len() {
                    pos = 0;
                }
                written += 1;
                if self.window_filled < 32768 {
                    self.window_filled += 1;
                }
                if self.zlib {
                    self.adler_s1 += b as u32;
                    if self.adler_s1 >= 65521 {
                        self.adler_s1 -= 65521;
                    }
                    self.adler_s2 += self.adler_s1;
                    if self.adler_s2 >= 65521 {
                        self.adler_s2 -= 65521;
                    }
                }
            }
        };

        (status, in_pos, written)
    }
}

/// Build canonical Huffman tables (`counts` and `symbols`) from `lengths`.
/// `mode`: `0` = complete only, `1` = allow single 1-bit code, `2` = allow empty or single 1-bit code.
/// Returns the maximum bit length present (0 if empty).
#[inline(never)]
fn build_tree(lengths: &[u8], counts: &mut [u16; 16], symbols: &mut [u16], mode: u8) -> Result<u8, ()> {
    *counts = [0; 16];
    let mut max_len = 0u8;
    let mut total = 0u16;
    for &len in lengths {
        if len > 15 {
            return Err(());
        }
        if len > 0 {
            counts[len as usize] += 1;
            total += 1;
            if len > max_len {
                max_len = len;
            }
        }
    }
    if total == 0 {
        return if mode >= 2 { Ok(0) } else { Err(()) };
    }
    let mut left = 1i32;
    for &c in &counts[1..=max_len as usize] {
        left <<= 1;
        left -= c as i32;
        if left < 0 {
            return Err(());
        }
    }
    if left > 0 && !(mode >= 1 && total == 1 && counts[1] == 1) {
        return Err(());
    }
    let mut offsets = [0u16; 16];
    let mut sum = 0u16;
    for len in 1..=max_len as usize {
        offsets[len] = sum;
        sum += counts[len];
    }
    for (sym, &len) in lengths.iter().enumerate() {
        if len > 0 {
            let slot = &mut offsets[len as usize];
            symbols[*slot as usize] = sym as u16;
            *slot += 1;
        }
    }
    Ok(max_len)
}

/// Non-mutating canonical Huffman decode against `bitbuf` (LSB-first).
#[inline(never)]
fn decode_sym(bitbuf: u32, bitcnt: u8, counts: &[u16; 16], symbols: &[u16], max_len: u8) -> Decode {
    if max_len == 0 {
        return Decode::Invalid;
    }
    let mut code = 0u32;
    let mut first = 0u32;
    let mut index = 0usize;
    let mut bits = bitbuf;
    for len in 1..=max_len {
        if bitcnt < len {
            return Decode::NeedInput;
        }
        code |= bits & 1;
        bits >>= 1;
        let count = counts[len as usize] as u32;
        if code < first + count {
            return Decode::Sym(symbols[index + (code - first) as usize], len);
        }
        index += count as usize;
        first = (first + count) << 1;
        code <<= 1;
    }
    Decode::Invalid
}

/// RFC 1951 §3.2.5 length base and extra bits for `index = sym - 257` (`0..29`).
#[inline(always)]
fn len_info(index: u16) -> (u16, u8) {
    if index == 28 {
        (258, 0)
    } else if index < 8 {
        (index + 3, 0)
    } else {
        let extra = ((index - 4) >> 2) as u8;
        (((4 | (index & 3)) << extra) + 3, extra)
    }
}

/// RFC 1951 §3.2.5 distance base and extra bits for `dsym` (`0..30`).
#[inline(always)]
fn dist_info(dsym: u16) -> (u16, u8) {
    if dsym < 4 {
        (dsym + 1, 0)
    } else {
        let extra = ((dsym - 2) >> 1) as u8;
        (((2 | (dsym & 1)) << extra) + 1, extra)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;

    use super::*;

    fn decompress_stream(data: &[u8], zlib: bool, chunk_size: usize, max_out_step: usize) -> Result<Vec<u8>, ()> {
        let mut inf = Inflate::new(zlib);
        let mut win = vec![0u8; 32 * 1024];
        let mut out = Vec::new();
        let mut produced = 0usize;
        let mut flushed = 0usize;
        let mut offset = 0usize;
        let mut done = false;

        while !done {
            let end = (offset + chunk_size).min(data.len());
            let mut slice = &data[offset..end];
            offset = end;
            let more = offset < data.len();

            while !done {
                let room = (win.len() - (produced - flushed)).min(max_out_step);
                let at = produced % win.len();
                let (status, consumed, written) = inf.decompress(slice, &mut win, at, room, true);
                slice = &slice[consumed..];
                produced += written;
                done = status == Status::Done;
                while produced - flushed >= max_out_step || (done && produced > flushed) {
                    let start = flushed % win.len();
                    let n = (produced - flushed).min(max_out_step).min(win.len() - start);
                    out.extend_from_slice(&win[start..start + n]);
                    flushed += n;
                }
                match status {
                    Status::Done => {}
                    Status::NeedInput if slice.is_empty() && more => break,
                    Status::NeedInput | Status::NeedOutput if consumed + written > 0 => {}
                    _ => return Err(()),
                }
            }
        }
        Ok(out)
    }

    #[test]
    fn rfc1951_length_and_distance_tables_exact() {
        const LEN_BASE: [u16; 29] = [
            3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258,
        ];
        const LEN_EXTRA: [u8; 29] =
            [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
        const DIST_BASE: [u16; 30] = [
            1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145,
            8193, 12289, 16385, 24577,
        ];
        const DIST_EXTRA: [u8; 30] =
            [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];
        for i in 0..29 {
            assert_eq!(len_info(i as u16), (LEN_BASE[i], LEN_EXTRA[i]), "len {i}");
        }
        for i in 0..30 {
            assert_eq!(dist_info(i as u16), (DIST_BASE[i], DIST_EXTRA[i]), "dist {i}");
        }
    }

    #[test]
    fn roundtrip_miniz_levels_and_chunk_sizes() {
        // Exercises stored (level 0), fixed, dynamic, RLE (dist=1), long wraparound (>64 KiB),
        // and incompressible pseudo-random bytes.
        let mut x = 0x9E37_79B9u32;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        };
        let mut mixed = Vec::with_capacity(96 * 1024);
        mixed.extend(core::iter::repeat_n(0x42u8, 40_000)); // pure RLE across 32 KiB boundary
        mixed.extend((0..16_384).map(|i| ((i * 73) ^ (i >> 3)) as u8)); // structured firmware-like
        mixed.extend((0..20_000).map(|_| next())); // incompressible
        mixed.extend((0..20_000).map(|i| b"meshcore-ota-delta-window-wrap-"[i % 31])); // repeating phrase

        let corpora: &[&[u8]] = &[b"", b"A", b"hello world", &[0u8; 70_000], &mixed];
        for &src in corpora {
            for level in [0u8, 1, 6, 9, 10] {
                let z = miniz_oxide::deflate::compress_to_vec_zlib(src, level);
                for &(chunk, step) in &[(1, 4096), (7, 4096), (140, 4096), (z.len().max(1), 512)] {
                    let got = decompress_stream(&z, true, chunk, step).expect("zlib stream");
                    assert_eq!(got, src, "zlib len={} level={} chunk={} step={}", src.len(), level, chunk, step);
                }

                let raw = miniz_oxide::deflate::compress_to_vec(src, level);
                let got = decompress_stream(&raw, false, 13, 4096).expect("raw stream");
                assert_eq!(got, src, "raw len={} level={}", src.len(), level);
            }
        }
    }

    #[test]
    fn roundtrip_zopfli_and_bsdiff_patch() {
        // zopfli emits optimal dynamic Huffman trees, including single-symbol and empty distance trees.
        let mut old = vec![0u8; 64 * 1024];
        for (i, b) in old.iter_mut().enumerate() {
            *b = ((i * 31) ^ (i >> 5)) as u8;
        }
        let mut new = old.clone();
        for b in &mut new[1000..1500] {
            *b ^= 0x5A;
        }
        new.extend_from_slice(&[0xAA; 12_000]);
        let mut patch = Vec::new();
        bsdiff::diff(&old, &new, &mut patch).unwrap();

        let cases: &[&[u8]] = &[b"", b"X", &[0x55; 10_000], &patch];
        for &src in cases {
            let mut z = Vec::new();
            zopfli::compress(zopfli::Options::default(), zopfli::Format::Zlib, src, &mut z).unwrap();
            // 1-byte chunks stress every suspension boundary in dynamic Huffman & Adler-32.
            let got = decompress_stream(&z, true, 1, 4096).expect("zopfli 1-byte");
            assert_eq!(got, src, "zopfli len={}", src.len());
            // Trailing bytes after zlib stream must be ignored cleanly.
            let mut with_tail = z.clone();
            with_tail.extend_from_slice(&[0xFF; 64]);
            let got = decompress_stream(&with_tail, true, 140, 4096).expect("zopfli tail");
            assert_eq!(got, src);
        }
    }

    #[test]
    fn multi_block_stored_fixed_dynamic_mix() {
        let mut raw = Vec::new();
        raw.push(0x00);
        raw.extend_from_slice(&5u16.to_le_bytes());
        raw.extend_from_slice(&(!5u16).to_le_bytes());
        raw.extend_from_slice(b"hello");
        raw.push(0x00);
        raw.extend_from_slice(&0u16.to_le_bytes());
        raw.extend_from_slice(&(!0u16).to_le_bytes());
        raw.extend_from_slice(&[0x53, 0x04, 0x00]);
        for chunk in [1, 2, 3, raw.len()] {
            assert_eq!(decompress_stream(&raw, false, chunk, 4096).unwrap(), b"hello!");
        }
    }

    #[test]
    fn exact_max_distance_32768_across_window_wrap() {
        assert!(core::mem::size_of::<Inflate>() <= 1200, "Inflate grew: {}", core::mem::size_of::<Inflate>());
        let mut s = 0xCAFE_BABEu32;
        let mut next = || {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            (s >> 24) as u8
        };
        let pattern: Vec<u8> = (0..128).map(|i| (i * 5 + 17) as u8).collect();
        let mut src = Vec::with_capacity(80_000);
        src.extend((0..10_000).map(|_| next()));
        src.extend_from_slice(&pattern);
        src.extend((0..(32_768 - pattern.len())).map(|_| next()));
        src.extend_from_slice(&pattern); // exact distance 32768
        src.extend((0..(32_768 - pattern.len() - 1)).map(|_| next()));
        src.extend_from_slice(&pattern); // distance 32767

        let z = miniz_oxide::deflate::compress_to_vec_zlib(&src, 10);
        assert_eq!(decompress_stream(&z, true, 140, 4096).unwrap(), src);
        let mut zz = Vec::new();
        zopfli::compress(zopfli::Options::default(), zopfli::Format::Zlib, src.as_slice(), &mut zz).unwrap();
        assert_eq!(decompress_stream(&zz, true, 7, 4096).unwrap(), src);
    }

    #[test]
    fn rejects_corrupt_and_malformed_streams_without_panicking() {
        let src = b"The quick brown fox jumps over the lazy dog. ".repeat(200);
        let valid_zlib = miniz_oxide::deflate::compress_to_vec_zlib(&src, 9);

        // Bad zlib header fields: CM != 8, CINFO > 7, FDICT set, bad FCHECK
        for &(cmf, flg) in &[(0x79, 0x01), (0x88, 0x1F), (0x78, 0xBB), (0x78, 0x9D)] {
            let mut bad = valid_zlib.clone();
            bad[0] = cmf;
            bad[1] = flg;
            assert!(decompress_stream(&bad, true, 16, 4096).is_err(), "header {cmf:#x} {flg:#x}");
        }

        // Corrupted Adler-32 trailer (each of the 4 bytes)
        for i in 1..=4 {
            let mut bad = valid_zlib.clone();
            let n = bad.len();
            bad[n - i] ^= 0x01;
            assert!(decompress_stream(&bad, true, 16, 4096).is_err(), "adler byte -{i}");
        }

        // Truncated at every possible prefix length
        for cut in 0..valid_zlib.len() {
            assert!(decompress_stream(&valid_zlib[..cut], true, 16, 4096).is_err(), "trunc {cut}");
        }

        // Invalid BTYPE = 3
        assert!(decompress_stream(&[0b0000_0111], false, 1, 4096).is_err());

        // Stored block with bad NLEN
        assert!(decompress_stream(&[0x01, 0x05, 0x00, 0x00, 0x00, 1, 2, 3, 4, 5], false, 1, 4096).is_err());

        // Back-reference past start of output
        assert!(decompress_stream(&[0x03, 0x02, 0x00], false, 1, 4096).is_err());

        // Single-bit flips across the entire valid stream must never silently produce wrong output.
        for byte_idx in 0..valid_zlib.len() {
            let mut mutated = valid_zlib.clone();
            mutated[byte_idx] ^= 0x80;
            let res = decompress_stream(&mutated, true, 32, 4096);
            assert!(res.is_err() || res.unwrap() == src, "corrupt byte {byte_idx} silently produced wrong data");
        }

        // Deterministic pseudo-random garbage fuzzing: must never panic.
        let mut s = 0x1234_5678u32;
        for _ in 0..500 {
            let len = (s % 64) as usize;
            let mut buf = vec![0u8; len];
            for b in &mut buf {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                *b = (s >> 24) as u8;
            }
            let _ = decompress_stream(&buf, false, 7, 4096);
            let _ = decompress_stream(&buf, true, 7, 4096);
        }
    }
}
