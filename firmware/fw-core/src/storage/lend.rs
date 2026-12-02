//! Lending the companion partition to firmware updates, for a platform whose flash has no room
//! for both (the nRF52840 Pro Micro): an update comes into the partition, and the data moves
//! aside for that time.
//!
//! Aside is a small area of its own (two pieces of flash, read as one), where the data goes as
//! records one after the other, `[magic u32][tag u8][key u8][length u16][crc32 u32][data]`,
//! behind a header written last. While the header is there the data lives in the area: the store
//! reads the newest record of each kind and appends what changes (a contact list or an advert
//! only while room is left for the small blobs). Giving the partition back ([`Store::take_back`])
//! writes it anew from the records, then clears the header's magic: a power loss on the way repeats it.
//!
//! With lending the partition keeps its adverts in a short ring (only the newest are worth
//! moving) and marks its layout (`CompBlob::Layout`). Data laid out before ([`Before`]: with the
//! advert table, or where the partition began elsewhere) moves to it by way of the area at the
//! first start ([`Store::mount`]).

use alloc::vec::Vec;

use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};
use log::{info, warn};

use super::{CompBlob, SLOT_USED, Store, bytemuck_bytes, crc32, crc32_update};

const HEADER_MAGIC: &[u8; 8] = b"MCRS-LNT";
const HEADER_LEN: u32 = 16;
const REC_MAGIC: u32 = 0x5252_434D; // "MCRR"
const REC_HEAD: u32 = 12;

pub(super) const TAG_BLOB: u8 = 1;
pub(super) const TAG_CONTACTS: u8 = 2;
/// An advert: its key, then the advert.
pub(super) const TAG_ADVERT: u8 = 3;
/// An advert deleted: its key.
pub(super) const TAG_ADVERT_GONE: u8 = 4;

/// The adverts that move with the data, the newest (upstream keeps 20 in all).
const ADVERTS_MOVED: usize = 20;
/// Room kept for the small blobs: contact lists and adverts stop short of it.
const RESERVE: u32 = 4096;
/// `CompBlob::Layout`: the adverts in a ring.
const LAYOUT_RING: &[u8] = b"ring";
const ALL_BLOBS: [CompBlob; 6] =
    [CompBlob::Identity, CompBlob::Prefs, CompBlob::Channels, CompBlob::Clock, CompBlob::Bonds, CompBlob::Layout];

/// Where a layout before kept the companion's data, moved from at the first start: the partition's
/// start, its size with the adverts in the ring, and its size before that, with the advert table.
#[derive(Clone, Copy, Debug)]
pub struct Before {
    pub base: u32,
    pub ring: u32,
    pub table: u32,
}

pub(super) struct Lending {
    /// The area: two pieces `(address, length)`, sector-aligned, read as one.
    area: [(u32, u32); 2],
    /// The layout before, to move the data from.
    before: Option<Before>,
    /// While the partition is lent: where the next record goes, from the area's start.
    head: Option<u32>,
}

impl Lending {
    fn capacity(&self) -> u32 {
        self.area[0].1 + self.area[1].1
    }

    /// The address of `at` in the area, and the bytes left in its piece from there.
    fn locate(&self, at: u32) -> Option<(u32, u32)> {
        let [(a, n), (b, m)] = self.area;
        match at {
            at if at < n => Some((a + at, n - at)),
            at if at < n + m => Some((b + at - n, n + m - at)),
            _ => None,
        }
    }
}

/// What [`Store::mount`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mount {
    /// The data is as it was left.
    Ready,
    /// The partition is lent to an update: the data is in the area.
    Lent,
    /// Laid out before the ring: moved to it.
    Moved,
    /// Nothing of the companion's was there: the partition starts empty.
    Fresh,
    /// The flash failed to take the move.
    Failed,
}

/// A record in the area: its data's place and length, and the CRC it must have.
struct Rec {
    tag: u8,
    key: u8,
    at: u32,
    len: u32,
    crc: u32,
}

fn rec_size(len: u32) -> u32 {
    REC_HEAD + len.next_multiple_of(4)
}

/// Streaming zero-run packer matching [`pack`] byte-for-byte with O(1) stack state.
struct StreamPacker {
    zeros: u8,
}

impl StreamPacker {
    fn new() -> Self {
        Self { zeros: 0 }
    }

    fn push(&mut self, data: &[u8], emit: &mut impl FnMut(&[u8]) -> bool) -> bool {
        for &b in data {
            if b == 0 {
                self.zeros += 1;
                if self.zeros == 255 {
                    if !emit(&[0, 255]) {
                        return false;
                    }
                    self.zeros = 0;
                }
            } else {
                if self.zeros > 0 {
                    if !emit(&[0, self.zeros]) {
                        return false;
                    }
                    self.zeros = 0;
                }
                if !emit(&[b]) {
                    return false;
                }
            }
        }
        true
    }

    fn finish(&mut self, emit: &mut impl FnMut(&[u8]) -> bool) -> bool {
        if self.zeros > 0 {
            let z = self.zeros;
            self.zeros = 0;
            return emit(&[0, z]);
        }
        true
    }
}

/// Streaming zero-run unpacker matching [`unpack`] byte-for-byte with O(1) stack state.
struct StreamUnpacker {
    expect_run: bool,
}

impl StreamUnpacker {
    fn new() -> Self {
        Self { expect_run: false }
    }

    fn push(&mut self, data: &[u8], emit: &mut impl FnMut(&[u8]) -> bool) -> bool {
        const ZEROS: [u8; 255] = [0; 255];
        for &b in data {
            if self.expect_run {
                self.expect_run = false;
                if b > 0 && !emit(&ZEROS[..b as usize]) {
                    return false;
                }
            } else if b == 0 {
                self.expect_run = true;
            } else if !emit(&[b]) {
                return false;
            }
        }
        true
    }
}

/// Accumulates streamed bytes into 256-byte word-aligned flash writes (padding only the tail).
struct WordBuf {
    buf: [u8; 256],
    fill: usize,
    at: u32,
}

impl WordBuf {
    fn new(at: u32) -> Self {
        Self { buf: [0; 256], fill: 0, at }
    }

    fn push(&mut self, mut data: &[u8], write: &mut impl FnMut(u32, &[u8]) -> bool) -> bool {
        while !data.is_empty() {
            let n = data.len().min(self.buf.len() - self.fill);
            self.buf[self.fill..self.fill + n].copy_from_slice(&data[..n]);
            self.fill += n;
            data = &data[n..];
            if self.fill == self.buf.len() {
                if !write(self.at, &self.buf) {
                    return false;
                }
                self.at += self.buf.len() as u32;
                self.fill = 0;
            }
        }
        true
    }

    fn finish(self, write: &mut impl FnMut(u32, &[u8]) -> bool) -> bool {
        self.fill == 0 || write(self.at, &self.buf[..self.fill])
    }
}

/// Runs of zero bytes as `[0, run]`: names and paths in contact records are mostly zeros.
pub(super) fn pack(data: &[u8]) -> Vec<u8> {
    let mut len = 0usize;
    let mut p = StreamPacker::new();
    p.push(data, &mut |part| {
        len += part.len();
        true
    });
    p.finish(&mut |part| {
        len += part.len();
        true
    });
    let mut out = Vec::with_capacity(len);
    let mut p = StreamPacker::new();
    p.push(data, &mut |part| {
        out.extend_from_slice(part);
        true
    });
    p.finish(&mut |part| {
        out.extend_from_slice(part);
        true
    });
    out
}

pub(super) fn unpack(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() * 2);
    let mut u = StreamUnpacker::new();
    u.push(data, &mut |part| {
        out.extend_from_slice(part);
        true
    });
    out
}

impl<F: NorFlash> Store<F> {
    /// Use the companion's ring layout without lending its partition to updates.
    pub fn with_companion_ring(mut self) -> Self {
        self.ring = true;
        self
    }

    /// The companion partition is lent to firmware updates: its data moves to `area` (two
    /// pieces, `(address, length)`) meanwhile. `before`: where the data was laid out before,
    /// moved from at the first start. [`Self::mount`] comes next.
    pub fn with_lending(mut self, area: [(u32, u32); 2], before: Option<Before>) -> Self {
        self.ring = true;
        self.lending = Some(Lending { area, before, head: None });
        self
    }

    /// At start, with the ring layout: find where the data is, move it to this layout if it was laid out
    /// before, clear the partition if it holds nothing of the companion's.
    pub fn mount(&mut self) -> Mount {
        let Some((base, size)) = self.comp.filter(|_| self.ring) else {
            return Mount::Ready;
        };
        if let Some((_, head)) = self.rescue_records() {
            self.lending.as_mut().unwrap().head = Some(head);
            return Mount::Lent;
        }
        if self.comp_load(CompBlob::Layout).is_some() {
            return Mount::Ready;
        }
        if let Some(b) = self.lending.as_ref().and_then(|l| l.before) {
            // in the ring where the partition began before, or with the advert table
            for (size, ring) in [(b.ring, true), (b.table, false)] {
                if self.laid_out_at(b.base, ring) {
                    info!("companion region: moving from the layout before");
                    return if self.lend_from((b.base, size), ring) && self.take_back() { Mount::Moved } else { Mount::Failed };
                }
            }
        }
        // the repeater's firmware to go back to, an update it received, upstream's files
        let blank = (base..base + size)
            .step_by(256)
            .all(|a| self.read_words::<256>(a).is_some_and(|w| w.iter().all(|&b| b == 0xFF)));
        if !blank {
            info!("companion region: clearing what was there before");
        }
        match (blank || self.comp_erase()) && self.comp_save(CompBlob::Layout, LAYOUT_RING) {
            true => Mount::Fresh,
            false => Mount::Failed,
        }
    }

    /// The partition is lent: the data is in the area.
    pub fn lent(&self) -> bool {
        self.lending.as_ref().is_some_and(|l| l.head.is_some())
    }

    /// Move the data aside: the partition is the update's until [`Self::take_back`]. `false` if
    /// the data does not fit the area (or the flash failed): the partition stays as it is.
    pub fn lend(&mut self) -> bool {
        if self.lent() {
            return true;
        }
        if self.lending.is_none() {
            return false;
        }
        let mut recs = self.blob_records();
        for (key, data) in self.ring_newest(ADVERTS_MOVED).into_iter().rev() {
            recs.push((TAG_ADVERT, 0, [&key[..], &data].concat()));
        }
        let contacts = match self.unlent_log_latest_span() {
            Ok(Some((addr, len))) => {
                let Some((packed_len, packed_crc)) = self.measure_packed_log(addr, len) else {
                    warn!("companion data: could not read contacts for OTA");
                    return false;
                };
                if packed_len > u16::MAX as u32 {
                    warn!("companion data: packed contacts ({} KB) exceed record limit", packed_len / 1024);
                    return false;
                }
                Some((addr, len, packed_len, packed_crc))
            }
            Ok(None) => None,
            Err(()) => {
                warn!("companion data: could not read contacts for OTA");
                return false;
            }
        };
        self.write_rescue_stream(&recs, contacts)
    }

    /// Give the partition back: write the data in it anew from the area, then let the area go.
    pub fn take_back(&mut self) -> bool {
        if !self.lent() {
            return true;
        }
        let Some((recs, _)) = self.rescue_records() else {
            return false;
        };
        let mut blobs = Vec::new();
        for b in ALL_BLOBS {
            let mut newest = recs.iter().rev().filter(|r| r.tag == TAG_BLOB && r.key == b as u8);
            if let Some(d) = newest.find_map(|r| self.rec_data(r)) {
                blobs.push((b, d));
            }
        }
        // the adverts as they stand, oldest first
        let mut adverts: Vec<Vec<u8>> = Vec::new();
        for r in recs.iter().filter(|r| matches!(r.tag, TAG_ADVERT | TAG_ADVERT_GONE) && r.len >= 32) {
            if let Some(d) = self.rec_data(r) {
                adverts.retain(|a| a[..32] != d[..32]);
                if r.tag == TAG_ADVERT {
                    adverts.push(d);
                }
            }
        }
        let skip = adverts.len().saturating_sub(ADVERTS_MOVED);
        let contacts = recs
            .iter()
            .rev()
            .filter(|r| r.tag == TAG_CONTACTS)
            .find_map(|r| self.measure_unpacked_rescue(r.at, r.len, r.crc).map(|(len, crc)| (r.at, r.len, len, crc)));
        // from here the store writes the partition
        let head = self.lending.as_mut().and_then(|l| l.head.take());
        let ok = self.comp_erase()
            && blobs.iter().all(|(b, d)| self.comp_save(*b, d))
            && self.comp_save(CompBlob::Layout, LAYOUT_RING)
            && adverts[skip..].iter().all(|a| self.ring_put(a[..32].try_into().unwrap(), &a[32..]))
            && contacts.is_none_or(|(at, rlen, ulen, ucrc)| {
                self.comp_log_append_stream(ulen, ucrc, |s, dst| s.stream_unpack_rescue(at, rlen, dst))
            });
        if !ok {
            warn!("companion region: could not write it back, the data stays aside");
            self.lending.as_mut().unwrap().head = head;
            return false;
        }
        // Home is complete. Only clear the marker: erasing this page could damage rescue
        // records while leaving its magic intact. Any changed magic bit selects home at
        // the next boot; an unchanged marker still selects the intact rescue copy.
        let retired = self.rescue_write(0, &[0; 8]);
        if !retired {
            self.resolve_rescue_header(head.unwrap());
        }
        retired
    }

    /// An error can arrive after the marker was programmed. Follow the same copy as a
    /// cold mount, or refuse further appends if its state cannot be read. The latter is
    /// conservative for generic flash drivers; the NVMC reads this in-bounds header directly.
    fn resolve_rescue_header(&mut self, next: u32) {
        let header = self.rescue_read(0, HEADER_MAGIC.len());
        let l = self.lending.as_mut().unwrap();
        l.head = match header {
            Some(header) if header == HEADER_MAGIC => Some(next),
            Some(_) => None,
            None => Some(l.capacity()),
        };
    }

    /// What is used of the area and its size, while the partition is lent.
    pub(super) fn lent_usage(&self) -> Option<(u32, u32)> {
        let l = self.lending.as_ref()?;
        Some((l.head?, l.capacity()))
    }

    /// The newest intact record of a kind, while lent.
    pub(super) fn lent_load(&mut self, tag: u8, key: u8) -> Option<Vec<u8>> {
        let (recs, _) = self.rescue_records()?;
        recs.iter().rev().filter(|r| r.tag == tag && r.key == key).find_map(|r| self.rec_data(r))
    }

    /// An advert, while lent.
    pub(super) fn lent_advert(&mut self, key: &[u8; 32]) -> Option<Vec<u8>> {
        let (recs, _) = self.rescue_records()?;
        for r in recs.iter().rev().filter(|r| matches!(r.tag, TAG_ADVERT | TAG_ADVERT_GONE) && r.len >= 32) {
            if let Some(d) = self.rec_data(r)
                && d[..32] == key[..]
            {
                return (r.tag == TAG_ADVERT).then(|| d[32..].to_vec());
            }
        }
        None
    }

    /// Append a record of `parts`, while lent; `reserve`: only while room for the small blobs
    /// stays after it.
    pub(super) fn lent_append(&mut self, tag: u8, key: u8, parts: &[&[u8]], reserve: bool) -> bool {
        let Some((at, cap)) = self.lent_usage() else {
            return false;
        };
        let len: usize = parts.iter().map(|p| p.len()).sum();
        let size = rec_size(len as u32);
        if len > u16::MAX as usize || at + size + if reserve { RESERVE } else { 0 } > cap {
            return false;
        }
        // the next record goes after this one even if its write is cut short: its length skips it
        self.lending.as_mut().unwrap().head = Some(at + size);
        let saved = self.rescue_record(at, tag, key, &parts.concat());
        if !saved {
            // Only a readable length lets the scanner reach a later record. Use the same
            // next position as a cold mount; a torn header must not hide an accepted save.
            let next = self.rescue_records().map_or(cap, |(_, next)| next);
            self.lending.as_mut().unwrap().head = Some(next);
        }
        saved
    }

    /// The area's data anew: `recs` behind a fresh header, the partition lent from then on.
    pub(super) fn write_rescue(&mut self, recs: &[(u8, u8, Vec<u8>)]) -> bool {
        self.write_rescue_stream(recs, None)
    }

    /// Like [`Self::write_rescue`], plus an optional contact snapshot `(src_addr, src_len,
    /// packed_len, packed_crc)` streamed straight from flash through [`StreamPacker`] without
    /// buffering the snapshot in RAM.
    fn write_rescue_stream(
        &mut self, recs: &[(u8, u8, Vec<u8>)], contacts: Option<(u32, u32, u32, u32)>,
    ) -> bool {
        let Some(l) = self.lending.as_mut() else {
            return false;
        };
        let contacts_need = contacts.map_or(0, |(_, _, plen, _)| rec_size(plen));
        let need = HEADER_LEN + recs.iter().map(|r| rec_size(r.2.len() as u32)).sum::<u32>() + contacts_need;
        if need > l.capacity() {
            warn!("companion data: {} KB, more than the {} KB it has while an update comes", need / 1024, l.capacity() / 1024);
            return false;
        }
        // the header goes first: until the new one, the data is wherever it was
        l.head = None;
        let area = l.area;
        if !area.iter().all(|&(a, n)| n == 0 || self.flash.erase(a, a + n).is_ok()) {
            warn!("companion data: could not erase rescue area");
            return false;
        }
        let mut at = HEADER_LEN;
        for (tag, key, data) in recs {
            if !self.rescue_record(at, *tag, *key, data) {
                warn!("companion data: could not write rescue record");
                return false;
            }
            at += rec_size(data.len() as u32);
        }
        if let Some((src_addr, src_len, packed_len, packed_crc)) = contacts {
            if !self.rescue_record_head(at, TAG_CONTACTS, 0, packed_len as u16, packed_crc)
                || !self.stream_pack_to_rescue(src_addr, src_len, at + REC_HEAD)
            {
                warn!("companion data: could not write contacts to rescue area");
                return false;
            }
            at += rec_size(packed_len);
        }
        let mut header = [0xFFu8; HEADER_LEN as usize];
        header[..8].copy_from_slice(HEADER_MAGIC);
        header[8..12].copy_from_slice(&1u32.to_le_bytes());
        if !self.rescue_write(0, &header) {
            warn!("companion data: could not write rescue header");
            self.resolve_rescue_header(at);
            return false;
        }
        self.lending.as_mut().unwrap().head = Some(at);
        true
    }

    /// Pass 1 for [`Self::lend`]: compute `(packed_len, packed_crc)` of the flash log at
    /// `src_addr..src_addr + src_len` using only stack buffers.
    fn measure_packed_log(&mut self, src_addr: u32, src_len: u32) -> Option<(u32, u32)> {
        let mut packer = StreamPacker::new();
        let mut packed_len = 0u32;
        let mut crc = 0xFFFF_FFFFu32;
        let ok = self.stream_flash(src_addr, src_len, |chunk| {
            packer.push(chunk, &mut |part| {
                packed_len = packed_len.saturating_add(part.len() as u32);
                crc = crc32_update(crc, part);
                true
            })
        }) && packer.finish(&mut |part| {
            packed_len = packed_len.saturating_add(part.len() as u32);
            crc = crc32_update(crc, part);
            true
        });
        ok.then_some((packed_len, !crc))
    }

    /// Pass 2 for [`Self::lend`]: stream-pack `src_addr..src_addr + src_len` directly into the
    /// rescue area starting at word-aligned offset `dst_at`.
    fn stream_pack_to_rescue(&mut self, src_addr: u32, src_len: u32, dst_at: u32) -> bool {
        let mut packer = StreamPacker::new();
        let mut wbuf = WordBuf::new(dst_at);
        let mut rbuf = [0u32; 64];
        let mut off = 0u32;
        while off < src_len {
            let n = ((src_len - off) as usize).min(256);
            let bytes: &mut [u8; 256] = bytemuck_bytes(&mut rbuf);
            if ReadNorFlash::read(&mut self.flash, src_addr + off, &mut bytes[..n.next_multiple_of(4)]).is_err() {
                return false;
            }
            let chunk = &bytemuck_bytes(&mut rbuf)[..n];
            let mut ok = true;
            packer.push(chunk, &mut |part| {
                ok = wbuf.push(part, &mut |at, data| self.rescue_write(at, data));
                ok
            });
            if !ok {
                return false;
            }
            off += n as u32;
        }
        let mut ok = true;
        packer.finish(&mut |part| {
            ok = wbuf.push(part, &mut |at, data| self.rescue_write(at, data));
            ok
        });
        ok && wbuf.finish(&mut |at, data| self.rescue_write(at, data))
    }

    /// Pass 1 for [`Self::take_back`]: verify the rescue record's CRC and compute the unpacked
    /// `(len, crc)` without allocating the snapshot on the heap.
    fn measure_unpacked_rescue(&mut self, rec_at: u32, rec_len: u32, expected_crc: u32) -> Option<(u32, u32)> {
        let mut unpacker = StreamUnpacker::new();
        let mut packed_crc = 0xFFFF_FFFFu32;
        let mut unpacked_len = 0u32;
        let mut unpacked_crc = 0xFFFF_FFFFu32;
        let mut rbuf = [0u8; 256];
        let mut off = 0u32;
        while off < rec_len {
            let n = ((rec_len - off) as usize).min(rbuf.len());
            if !self.rescue_read_into(rec_at + off, &mut rbuf[..n]) {
                return None;
            }
            packed_crc = crc32_update(packed_crc, &rbuf[..n]);
            unpacker.push(&rbuf[..n], &mut |part| {
                unpacked_len = unpacked_len.saturating_add(part.len() as u32);
                unpacked_crc = crc32_update(unpacked_crc, part);
                true
            });
            off += n as u32;
        }
        (!packed_crc == expected_crc).then_some((unpacked_len, !unpacked_crc))
    }

    /// Pass 2 for [`Self::take_back`]: stream-unpack a rescue record straight to flash at `dst_addr`.
    fn stream_unpack_rescue(&mut self, rec_at: u32, rec_len: u32, dst_addr: u32) -> bool {
        let mut unpacker = StreamUnpacker::new();
        let mut wbuf = WordBuf::new(dst_addr);
        let mut rbuf = [0u8; 256];
        let mut off = 0u32;
        while off < rec_len {
            let n = ((rec_len - off) as usize).min(rbuf.len());
            if !self.rescue_read_into(rec_at + off, &mut rbuf[..n]) {
                return false;
            }
            let mut ok = true;
            unpacker.push(&rbuf[..n], &mut |part| {
                ok = wbuf.push(part, &mut |at, data| self.write_chunked(at, data));
                ok
            });
            if !ok {
                return false;
            }
            off += n as u32;
        }
        wbuf.finish(&mut |at, data| self.write_chunked(at, data))
    }

    /// Read `out.len()` bytes from word-aligned `at` in the rescue area into a stack buffer.
    fn rescue_read_into(&mut self, mut at: u32, mut out: &mut [u8]) -> bool {
        let mut buf = [0u32; 64];
        while !out.is_empty() {
            let Some((addr, room)) = self.lending.as_ref().and_then(|l| l.locate(at)) else {
                return false;
            };
            let n = out.len().min(room as usize).min(256);
            let bytes: &mut [u8; 256] = bytemuck_bytes(&mut buf);
            if ReadNorFlash::read(&mut self.flash, addr, &mut bytes[..n.next_multiple_of(4)]).is_err() {
                return false;
            }
            out[..n].copy_from_slice(&bytes[..n]);
            at += n as u32;
            out = &mut out[n..];
        }
        true
    }

    fn rescue_record_head(&mut self, at: u32, tag: u8, key: u8, len: u16, crc: u32) -> bool {
        let mut head = [0u8; REC_HEAD as usize];
        head[..4].copy_from_slice(&REC_MAGIC.to_le_bytes());
        head[4..6].copy_from_slice(&[tag, key]);
        head[6..8].copy_from_slice(&len.to_le_bytes());
        head[8..].copy_from_slice(&crc.to_le_bytes());
        self.rescue_write(at, &head)
    }

    /// The small blobs, as records.
    fn blob_records(&mut self) -> Vec<(u8, u8, Vec<u8>)> {
        ALL_BLOBS.iter().filter_map(|&b| Some((TAG_BLOB, b as u8, self.comp_load(b)?))).collect()
    }

    /// The companion's data is laid out from `base`, its adverts in the ring or the table.
    fn laid_out_at(&mut self, base: u32, ring: bool) -> bool {
        let comp = self.comp.replace((base, 0));
        let found = self.comp_load(CompBlob::Identity).is_some() && self.comp_load(CompBlob::Layout).is_some() == ring;
        self.comp = comp;
        found
    }

    /// Lend the data as a layout before left it: in `region`, its adverts in the ring or the
    /// table. A contact list too long for the area loses its tail (the adverts go first) rather
    /// than all.
    pub(super) fn lend_from(&mut self, region: (u32, u32), ring: bool) -> bool {
        let (comp, ring_now) = (self.comp, self.ring);
        (self.comp, self.ring, self.log_head, self.log_latest, self.log_commit, self.ring_head) = (Some(region), ring, None, None, None, None);
        let blobs = self.blob_records();
        let mut contacts = self.comp_log_latest();
        let mut adverts = match ring {
            true => self.ring_newest(ADVERTS_MOVED).into_iter().rev().collect(),
            false => self.table_newest(ADVERTS_MOVED),
        };
        (self.comp, self.ring, self.log_head, self.log_latest, self.log_commit, self.ring_head) = (comp, ring_now, None, None, None, None);
        let Some(cap) = self.lending.as_ref().map(|l| l.capacity()) else {
            return false;
        };
        loop {
            let mut recs = blobs.clone();
            for (key, data) in &adverts {
                recs.push((TAG_ADVERT, 0, [&key[..], data].concat()));
            }
            if let Some(c) = &contacts {
                recs.push((TAG_CONTACTS, 0, pack(c)));
            }
            let need = HEADER_LEN + recs.iter().map(|r| rec_size(r.2.len() as u32)).sum::<u32>();
            if need <= cap {
                return self.write_rescue(&recs);
            }
            if !adverts.is_empty() {
                adverts.clear();
            } else if let Some(c) = contacts.as_mut().filter(|c| !c.is_empty()) {
                warn!("companion region: the contact list is cut to fit");
                c.truncate(c.len().saturating_sub(4096));
            } else {
                return false;
            }
        }
    }

    /// Up to `max` adverts of the table (laid out before the ring), in no order.
    fn table_newest(&mut self, max: usize) -> Vec<([u8; 32], Vec<u8>)> {
        let mut out = Vec::new();
        for i in 0..self.table_slots() {
            if out.len() >= max {
                break;
            }
            if let Some(h) = self.slot_head(i).filter(|h| h[0] == SLOT_USED)
                && let Some(d) = self.slot_data(i)
            {
                out.push((h[2..34].try_into().unwrap(), d));
            }
        }
        out
    }

    /// The area's records and where the next one goes, if its header is there.
    fn rescue_records(&mut self) -> Option<(Vec<Rec>, u32)> {
        let cap = self.lending.as_ref()?.capacity();
        if self.rescue_read(0, 8)?[..] != HEADER_MAGIC[..] {
            return None;
        }
        let mut recs = Vec::new();
        let mut at = HEADER_LEN;
        while at + REC_HEAD <= cap {
            let h = self.rescue_read(at, REC_HEAD as usize)?;
            let word = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
            if word(0) != REC_MAGIC {
                // the end; or a header cut short, which nothing may follow
                if h.iter().any(|&b| b != 0xFF) {
                    at = cap;
                }
                break;
            }
            let len = u16::from_le_bytes([h[6], h[7]]) as u32;
            if at + rec_size(len) > cap {
                at = cap;
                break;
            }
            recs.push(Rec { tag: h[4], key: h[5], at: at + REC_HEAD, len, crc: word(8) });
            at += rec_size(len);
        }
        Some((recs, at))
    }

    fn rec_data(&mut self, r: &Rec) -> Option<Vec<u8>> {
        let data = self.rescue_read(r.at, r.len as usize)?;
        (crc32(&data) == r.crc).then_some(data)
    }

    /// The record's head, then its data.
    fn rescue_record(&mut self, at: u32, tag: u8, key: u8, data: &[u8]) -> bool {
        let mut head = [0u8; REC_HEAD as usize];
        head[..4].copy_from_slice(&REC_MAGIC.to_le_bytes());
        head[4..6].copy_from_slice(&[tag, key]);
        head[6..8].copy_from_slice(&(data.len() as u16).to_le_bytes());
        head[8..].copy_from_slice(&crc32(data).to_le_bytes());
        self.rescue_write(at, &head) && self.rescue_write(at + REC_HEAD, data)
    }

    /// Write at a word-aligned `at` of the area, across its pieces.
    fn rescue_write(&mut self, mut at: u32, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            let Some((addr, room)) = self.lending.as_ref().and_then(|l| l.locate(at)) else {
                return false;
            };
            let n = data.len().min(room as usize);
            if !self.write_chunked(addr, &data[..n]) {
                return false;
            }
            (at, data) = (at + n as u32, &data[n..]);
        }
        true
    }

    fn rescue_read(&mut self, mut at: u32, len: usize) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let (addr, room) = self.lending.as_ref()?.locate(at)?;
            let n = (len - out.len()).min(room as usize);
            out.extend_from_slice(&self.read_chunked(addr, n)?);
            at += n as u32;
        }
        Some(out)
    }
}
