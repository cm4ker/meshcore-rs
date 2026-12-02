//! Power-loss-safe storage in a data region of a NOR flash (and the companion role's own region).
//! The platform finds the regions (ESP32: the `meshcore` and `companion` partitions).
//!
//! Small blobs: each owns two 4 KiB sectors. A record is `magic | seq | len | crc32 | data`;
//! writes go to the sector not holding the newest valid record, so an interrupted write never
//! loses the previous value.
//! The clock on each role appends to its active sector between compatible checkpoints.
//!
//! The companion partition also holds a ring log (contact list snapshots, which can be tens of
//! KiB and change often: appending spreads the wear over the whole log) and a table of raw
//! contact adverts keyed by public key.
//!
//! A platform short of flash may lend the companion partition to firmware updates ([`lend`]):
//! the adverts then go in a short ring, and the data moves to a small area of its own while an
//! update is in the partition.
//!
//! Data always passes through a small stack buffer, so heap buffers may live anywhere.

mod clock;
mod lend;
#[cfg(test)]
mod blob_read_tests;
#[cfg(test)]
mod log_read_tests;
#[cfg(test)]
mod rescue_write_tests;
#[cfg(test)]
mod rescue_handover_tests;

pub use lend::{Before, Mount};

use alloc::collections::TryReserveError;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};

const SECTOR: u32 = 4096;
const HEADER: usize = 16;
const MAGIC: u32 = 0x5352_434D; // "MCRS"
const LOG_MAGIC: u32 = 0x474C_434D; // "MCLG"

#[derive(Clone, Copy, Debug)]
pub enum Blob {
    Identity = 0,
    Prefs = 1,
    Acl = 2,
    /// Last known wall-clock time (u32 LE), so adverts keep increasing across power cycles.
    Clock = 3,
    /// Firmware slots: a pending trial `[slot, previous slot, boots]`, the release rolled back
    /// from, the name of the other slot's firmware (see the ESP crate's `ota.rs`; the Pro Micro
    /// keeps its own layout, see its `ota.rs`).
    OtaTrial = 4,
    /// Region map (text form, see `meshcore::region`).
    Regions = 5,
    /// Hosted room server: private key (64 bytes) followed by its prefs (text form).
    Room = 6,
    /// Hosted room server's ACL.
    RoomAcl = 7,
    /// Text-described I2C sensors (`sensor add`), one descriptor per line.
    Sensors = 8,
}

/// Small blobs of the companion partition.
#[derive(Clone, Copy, Debug)]
pub enum CompBlob {
    /// Private key (64 bytes) + public key (32 bytes).
    Identity = 0,
    /// `CompanionPrefs` text form.
    Prefs = 1,
    Channels = 2,
    Clock = 3,
    /// BLE bonds (paired phones).
    Bonds = 4,
    /// The partition's layout, with lending (`lend`): the advert ring and the log after it.
    Layout = 5,
}

/// Blobs in the `meshcore` partition (two sectors each).
const BLOBS: u32 = 9;

/// Companion partition layout, in sectors: small blobs, the advert table, then the ring log.
const COMP_BLOB_SECTORS: u32 = 16;
const COMP_TABLE_FIRST: u32 = COMP_BLOB_SECTORS;
const COMP_TABLE_SECTORS: u32 = 24;
const COMP_LOG_FIRST: u32 = COMP_TABLE_FIRST + COMP_TABLE_SECTORS;
/// With lending, the adverts go in a ring of this many sectors instead of the table: the newest
/// ones are kept (63 or more; upstream keeps 20).
const RING_SECTORS: u32 = 4;

/// Advert table slot: `[state][len][key 32][data 158]`; state 0xFF = free, 0x01 = used,
/// 0x00 = deleted (programmed in place, no erase).
const SLOT: u32 = 192;
const SLOTS_PER_SECTOR: u32 = SECTOR / SLOT;
pub const MAX_ADVERT_BLOB: usize = SLOT as usize - 34;
const SLOT_USED: u8 = 0x01;
const SLOT_DELETED: u8 = 0x00;
const SLOT_FREE: u8 = 0xFF;

pub struct Store<F> {
    flash: F,
    base: u32,
    size: u32,
    data_first: u32,
    /// The companion region (offset, size), if the platform has one.
    comp: Option<(u32, u32)>,
    /// Where the blobs past the end of the data region go (offset, size), if the platform has
    /// such a place (`with_overflow`).
    overflow: Option<(u32, u32)>,
    /// Ring log write position (offset in the partition) and next sequence number.
    log_head: Option<(u32, u32)>,
    /// Newest complete log record (header offset, aligned end), protected while appending.
    log_latest: Option<(u32, u32)>,
    /// A final marker write failed and could not yet be read back; block further appends.
    log_commit: Option<(u32, u32)>,
    /// The adverts in a ring ([`RING_SECTORS`]) rather than the table.
    ring: bool,
    /// The slot the ring's next advert goes to, once found.
    ring_head: Option<u32>,
    /// Where the companion's data goes while its partition is lent to an update (`lend`).
    lending: Option<lend::Lending>,
}

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    crc
}

fn crc32(data: &[u8]) -> u32 {
    !crc32_update(0xFFFF_FFFF, data)
}

fn slot_header(seq: u32, data: &[u8]) -> [u8; HEADER] {
    let mut hdr = [0u8; HEADER];
    hdr[..4].copy_from_slice(&MAGIC.to_le_bytes());
    hdr[4..8].copy_from_slice(&seq.to_le_bytes());
    hdr[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
    hdr[12..].copy_from_slice(&crc32(data).to_le_bytes());
    hdr
}

/// The store, shared between the main loop and what writes beside it (firmware slots, adverts).
pub type SharedStore<F> = Rc<RefCell<Store<F>>>;

/// Smallest companion region: its blobs, the advert table and a ring log of at least 16 sectors.
pub const MIN_COMPANION_SIZE: u32 = (COMP_LOG_FIRST + 16) * SECTOR;

impl<F: NorFlash> Store<F> {
    /// A store in the data region `(offset, size)` of `flash`, plus the companion role's region if
    /// the platform has one (ignored if smaller than [`MIN_COMPANION_SIZE`]).
    pub fn with_regions(flash: F, data: (u32, u32), companion: Option<(u32, u32)>) -> Self {
        let comp = companion.filter(|&(_, len)| len >= MIN_COMPANION_SIZE);
        Self { flash, base: data.0, size: data.1, data_first: 0, comp, overflow: None, log_head: None, log_latest: None, log_commit: None, ring: false, ring_head: None, lending: None }
    }

    /// Start the data region at this blob, leaving earlier blobs unmapped.
    pub fn with_data_from(self, first: Blob) -> Self {
        Self { data_first: first as u32, ..self }
    }

    /// The blobs the data region has no room for go to `region` (offset, size), in order: for a
    /// data region laid out before they came (the Pro Micro's 64 KiB, eight blobs).
    pub fn with_overflow(self, region: (u32, u32)) -> Self {
        Self { overflow: Some(region), ..self }
    }

    pub fn has_companion_partition(&self) -> bool {
        self.comp.is_some()
    }

    // ------------------------------------------------------------ raw access

    /// Write `data` at `addr` (word aligned), padding the tail with 0xFF.
    fn write_chunked(&mut self, addr: u32, data: &[u8]) -> bool {
        let mut buf = [0u32; 64];
        for (i, chunk) in data.chunks(256).enumerate() {
            let bytes: &mut [u8; 256] = bytemuck_bytes(&mut buf);
            bytes[..chunk.len()].copy_from_slice(chunk);
            let n = chunk.len().next_multiple_of(4);
            bytes[chunk.len()..n].fill(0xFF);
            if self.flash.write(addr + (i * 256) as u32, &bytes[..n]).is_err() {
                return false;
            }
        }
        true
    }

    /// Stream `len` bytes from `addr` (word aligned) in 256-byte chunks without heap allocation.
    pub(super) fn stream_flash(&mut self, addr: u32, len: u32, mut f: impl FnMut(&[u8]) -> bool) -> bool {
        let mut buf = [0u32; 64];
        let mut off = 0u32;
        while off < len {
            let bytes: &mut [u8; 256] = bytemuck_bytes(&mut buf);
            let n = ((len - off) as usize).min(256);
            if ReadNorFlash::read(&mut self.flash, addr + off, &mut bytes[..n.next_multiple_of(4)]).is_err() {
                return false;
            }
            if !f(&bytes[..n]) {
                return false;
            }
            off += n as u32;
        }
        true
    }

    /// CRC-32 of `len` bytes at `addr` (word aligned), streamed through a stack buffer.
    pub(super) fn flash_crc32(&mut self, addr: u32, len: u32) -> Option<u32> {
        let mut crc = 0xFFFF_FFFFu32;
        self.stream_flash(addr, len, |chunk| {
            crc = crc32_update(crc, chunk);
            true
        })
        .then_some(!crc)
    }

    /// Read `len` bytes at `addr` (word aligned).
    fn read_chunked(&mut self, addr: u32, len: usize) -> Option<Vec<u8>> {
        self.try_read_chunked(addr, len).expect("flash read allocation")
    }

    fn try_read_chunked(&mut self, addr: u32, len: usize) -> Result<Option<Vec<u8>>, TryReserveError> {
        let mut out = Vec::new();
        out.try_reserve_exact(len)?;
        let mut buf = [0u32; 64];
        let mut off = 0;
        while off < len {
            let bytes: &mut [u8; 256] = bytemuck_bytes(&mut buf);
            let n = (len - off).min(256);
            if ReadNorFlash::read(&mut self.flash, addr + off as u32, &mut bytes[..n.next_multiple_of(4)]).is_err() {
                return Ok(None);
            }
            out.extend_from_slice(&bytes[..n]);
            off += n;
        }
        Ok(Some(out))
    }

    /// A short read (`N` <= 256, a multiple of 4).
    fn read_words<const N: usize>(&mut self, addr: u32) -> Option<[u8; N]> {
        let mut buf = [0u32; 64];
        let bytes: &mut [u8; 256] = bytemuck_bytes(&mut buf);
        ReadNorFlash::read(&mut self.flash, addr, &mut bytes[..N]).ok()?;
        bytes[..N].try_into().ok()
    }

    fn erase_sector(&mut self, addr: u32) -> bool {
        self.flash.erase(addr, addr + SECTOR).is_ok()
    }

    // ------------------------------------------------------------ small blobs

    /// (seq, data) of a valid record; distinguish unreadable from absent or corrupt.
    fn read_slot(&mut self, addr: u32) -> Result<Option<(u32, Vec<u8>)>, ()> {
        let hdr: [u8; HEADER] = self.read_words(addr).ok_or(())?;
        let word = |i: usize| u32::from_le_bytes(hdr[i * 4..i * 4 + 4].try_into().unwrap());
        if word(0) != MAGIC {
            return Ok(None);
        }
        let (seq, len, crc) = (word(1), word(2) as usize, word(3));
        if len > SECTOR as usize - HEADER {
            return Ok(None);
        }
        let data = self.read_chunked(addr + HEADER as u32, len).ok_or(())?;
        Ok((crc32(&data) == crc).then_some((seq, data)))
    }

    /// Newest record among a blob's two sectors at `addr`, and the sector it is in.
    fn newest(&mut self, addr: [u32; 2]) -> (Option<(u32, Vec<u8>)>, u32) {
        // Preserve the existing read-only fallback to whichever slot can be read.
        Self::choose_slot(self.read_slot(addr[0]).ok().flatten(), self.read_slot(addr[1]).ok().flatten())
    }

    fn choose_slot(a: Option<(u32, Vec<u8>)>, b: Option<(u32, Vec<u8>)>) -> (Option<(u32, Vec<u8>)>, u32) {
        match (a, b) {
            (Some(a), Some(b)) => {
                if b.0 > a.0 { (Some(b), 1) } else { (Some(a), 0) }
            }
            (Some(a), None) => (Some(a), 0),
            (None, Some(b)) => (Some(b), 1),
            (None, None) => (None, 1),
        }
    }

    fn save_pair(&mut self, addr: [u32; 2], data: &[u8]) -> bool {
        if data.len() > SECTOR as usize - HEADER {
            return false;
        }
        // An unreadable slot may contain the latest good copy. Do not select it for
        // erasure based on an incomplete comparison of the pair.
        let (Ok(a), Ok(b)) = (self.read_slot(addr[0]), self.read_slot(addr[1])) else { return false };
        let (cur, cur_slot) = Self::choose_slot(a, b);
        let seq = cur.map(|(s, _)| s.wrapping_add(1)).unwrap_or(1);
        let target = addr[1 - cur_slot as usize];
        let hdr = slot_header(seq, data);
        // data first, header last: a record is only valid once complete
        self.erase_sector(target) && self.write_chunked(target + HEADER as u32, data) && self.write_chunked(target, &hdr)
    }

    fn blob_addr(&self, blob: Blob) -> Option<[u32; 2]> {
        let i = (blob as u32).checked_sub(self.data_first)?;
        let in_data = self.size / (2 * SECTOR);
        let (base, size, i) = match self.overflow {
            Some((base, size)) if i >= in_data => (base, size, i - in_data),
            _ => (self.base, self.size, i),
        };
        let off = i * 2 * SECTOR;
        (off + 2 * SECTOR <= size).then_some([base + off, base + off + SECTOR])
    }

    /// Newest value of a blob; an empty record counts as absent.
    pub fn load(&mut self, blob: Blob) -> Option<Vec<u8>> {
        let addr = self.blob_addr(blob)?;
        if matches!(blob, Blob::Clock) {
            return self.load_clock(addr);
        }
        self.newest(addr).0.map(|(_, d)| d).filter(|d| !d.is_empty())
    }

    /// Raw flash access (OTA slot writes, partition table).
    pub fn flash(&mut self) -> &mut F {
        &mut self.flash
    }

    pub fn save(&mut self, blob: Blob, data: &[u8]) -> bool {
        match self.blob_addr(blob) {
            Some(addr) if matches!(blob, Blob::Clock) => self.save_clock(addr, data),
            Some(addr) => self.save_pair(addr, data),
            None => false,
        }
    }

    pub fn erase_all(&mut self) -> bool {
        let blobs = BLOBS - self.data_first;
        let end = self.base + (blobs * 2 * SECTOR).min(self.size);
        let overflow = match self.overflow {
            Some((base, size)) => {
                let blobs = blobs.saturating_sub(self.size / (2 * SECTOR));
                blobs == 0 || self.flash.erase(base, base + (blobs * 2 * SECTOR).min(size)).is_ok()
            }
            None => true,
        };
        self.flash.erase(self.base, end).is_ok() && overflow
    }

    // ------------------------------------------------------- companion partition

    fn comp_blob_addr(&self, blob: CompBlob) -> Option<[u32; 2]> {
        let (base, _) = self.comp?;
        let off = blob as u32 * 2 * SECTOR;
        Some([base + off, base + off + SECTOR])
    }

    pub fn comp_load(&mut self, blob: CompBlob) -> Option<Vec<u8>> {
        if self.lent() {
            return self.lent_load(lend::TAG_BLOB, blob as u8).filter(|d| !d.is_empty());
        }
        let addr = self.comp_blob_addr(blob)?;
        if matches!(blob, CompBlob::Clock) {
            return self.load_clock(addr);
        }
        self.newest(addr).0.map(|(_, d)| d).filter(|d| !d.is_empty())
    }

    pub fn comp_save(&mut self, blob: CompBlob, data: &[u8]) -> bool {
        if self.lent() {
            return self.lent_append(lend::TAG_BLOB, blob as u8, &[data], false);
        }
        match self.comp_blob_addr(blob) {
            Some(addr) if matches!(blob, CompBlob::Clock) => self.save_clock(addr, data),
            Some(addr) => self.save_pair(addr, data),
            None => false,
        }
    }

    /// Erase the whole companion partition (factory reset).
    pub fn comp_erase(&mut self) -> bool {
        if self.lent() {
            // the partition holds the update: the data starts over where it is
            return self.write_rescue(&[]);
        }
        self.log_head = None;
        self.log_latest = None;
        self.log_commit = None;
        self.ring_head = None;
        match self.comp {
            Some((base, size)) => self.flash.erase(base, base + size).is_ok(),
            None => false,
        }
    }

    /// The first sector of the ring log.
    fn log_first(&self) -> u32 {
        COMP_TABLE_FIRST + if self.ring { RING_SECTORS } else { COMP_TABLE_SECTORS }
    }

    fn log_range(&self) -> Option<(u32, u32)> {
        let (base, size) = self.comp?;
        Some((base + self.log_first() * SECTOR, base + size))
    }

    /// Scan the ring log: candidate records `(seq, addr, len, crc)`.
    fn log_scan(&mut self) -> Result<Vec<(u32, u32, u32, u32)>, ()> {
        let mut found = Vec::new();
        let Some((start, end)) = self.log_range() else {
            return Ok(found);
        };
        let mut addr = start;
        while addr + HEADER as u32 <= end {
            let hdr = self.read_words::<HEADER>(addr).ok_or(())?;
            let word = |i: usize| u32::from_le_bytes(hdr[i * 4..i * 4 + 4].try_into().unwrap());
            let rec_end = addr as u64 + (HEADER as u64 + word(2) as u64).next_multiple_of(4);
            if word(0) == LOG_MAGIC && rec_end <= end as u64 {
                found.push((word(1), addr, word(2), word(3)));
                addr = rec_end as u32;
            } else {
                addr = (addr / SECTOR + 1) * SECTOR; // nothing here: try the next sector
            }
        }
        Ok(found)
    }

    /// The newest complete snapshot in the ring log.
    pub fn comp_log_latest(&mut self) -> Option<Vec<u8>> {
        if self.lent() {
            return self.lent_load(lend::TAG_CONTACTS, 0).map(|d| lend::unpack(&d));
        }
        let (addr, len) = self.unlent_log_latest_span().ok()??;
        self.read_chunked(addr, len as usize)
    }

    /// Locate the newest intact snapshot in the unlent ring log as `(data_addr, len)` without
    /// loading the snapshot into RAM. Initializes `log_head` if unset, only after the scan and
    /// CRC reads succeed. A read error must not be mistaken for an empty or corrupt log.
    pub(super) fn unlent_log_latest_span(&mut self) -> Result<Option<(u32, u32)>, ()> {
        let mut found = self.log_scan()?;
        // the newest first, those of one number as found; by insertion, for the few records there
        // are: core's sort is 3 KB of code on a board whose core is not built for size
        for i in 1..found.len() {
            let mut j = i;
            while j > 0 && found[j - 1].0 < found[j].0 {
                found.swap(j - 1, j);
                j -= 1;
            }
        }
        // Appends continue after the newest record, even an interrupted one, but do not cache
        // this head until the newest intact snapshot has been located without read errors.
        let head = found.first().map(|&(seq, addr, len, _)| {
            (addr + (HEADER as u32 + len).next_multiple_of(4), seq.wrapping_add(1))
        });
        let mut latest = None;
        for (_, addr, len, crc) in found {
            if self.flash_crc32(addr + HEADER as u32, len).ok_or(())? == crc {
                self.log_latest = Some((addr, addr + (HEADER as u32 + len).next_multiple_of(4)));
                latest = Some((addr + HEADER as u32, len));
                break;
            }
        }
        if self.log_head.is_none() {
            self.log_head = head;
        }
        Ok(latest)
    }

    /// Append a snapshot to the ring log, wrapping around (and erasing ahead) as needed.
    pub fn comp_log_append(&mut self, data: &[u8]) -> bool {
        if self.lent() {
            return self.lent_append(lend::TAG_CONTACTS, 0, &[&lend::pack(data)], true);
        }
        self.comp_log_append_stream(data.len() as u32, crc32(data), |s, at| s.write_chunked(at, data))
    }

    fn resolve_log_commit(&mut self) -> bool {
        let Some((addr, end)) = self.log_commit else {
            return true;
        };
        let Some(magic) = self.read_words::<4>(addr) else {
            return false;
        };
        if magic == LOG_MAGIC.to_le_bytes() {
            self.log_latest = Some((addr, end));
        }
        self.log_commit = None;
        true
    }

    /// Append a `len`-byte snapshot with precomputed `crc` to the unlent ring log, letting
    /// `write_body` stream its payload to the data address without a full RAM copy.
    pub(super) fn comp_log_append_stream(
        &mut self, len: u32, crc: u32, write_body: impl FnOnce(&mut Self, u32) -> bool,
    ) -> bool {
        let Some((start, end)) = self.log_range() else {
            return false;
        };
        if !self.resolve_log_commit() {
            return false;
        }
        if self.log_head.is_none() && self.unlent_log_latest_span().is_err() {
            return false;
        }
        let (mut addr, seq) = self.log_head.unwrap_or((start, 1));
        let total = (HEADER as u32 + len).next_multiple_of(4);
        if total > (end - start) / 2 {
            return false; // must leave room for the previous snapshot
        }
        // When only two snapshots fit, sharing their boundary sector can leave no safe
        // place for the next one after wrapping. Keep large records sector-aligned.
        if total > (end - start) / 3 {
            addr = addr.next_multiple_of(SECTOR);
        }
        if addr + total > end {
            addr = start;
        }
        if addr % SECTOR != 0 {
            let Some(hdr) = self.read_words::<HEADER>(addr) else {
                return false;
            };
            // A restart may find a torn, uncommitted header after the last known record.
            // Do not program over its cleared bits or erase the sector holding that record.
            if hdr.iter().any(|&b| b != 0xFF) {
                addr = addr.next_multiple_of(SECTOR);
                if addr + total > end {
                    addr = start;
                }
            }
        }
        if let Some((good_start, good_end)) = self.log_latest {
            // Writes start at addr; erasing later sectors also touches the tail past the
            // new record. Neither may overlap the last complete snapshot. Cache its span
            // rather than rescanning its CRC on every save, including repeated failures.
            let safe = |at: u32| {
                at + total <= end && (at >= good_end || (at + total).next_multiple_of(SECTOR) <= good_start)
            };
            if !safe(addr) {
                let Some(next) = [good_end.next_multiple_of(SECTOR), start].into_iter().find(|&at| safe(at)) else {
                    // Legacy unaligned records can already split the log into two gaps
                    // too short for this snapshot. Keep that copy until a smaller save
                    // fits; repairing it in place would require another durable copy.
                    return false;
                };
                addr = next;
            }
        }
        // erase every sector the record enters from its start
        let mut s = addr.next_multiple_of(SECTOR);
        if addr % SECTOR == 0 {
            s = addr;
        }
        while s < addr + total {
            if !self.erase_sector(s) {
                return false;
            }
            s += SECTOR;
        }
        let mut hdr = [0u8; HEADER];
        hdr[..4].copy_from_slice(&LOG_MAGIC.to_le_bytes());
        hdr[4..8].copy_from_slice(&seq.to_le_bytes());
        hdr[8..12].copy_from_slice(&len.to_le_bytes());
        hdr[12..].copy_from_slice(&crc.to_le_bytes());
        // Keep the existing format, but publish its magic only after the metadata and body.
        // Otherwise a torn length can make the scanner skip a later successful append.
        let body_saved = self.write_chunked(addr + 4, &hdr[4..]) && write_body(self, addr + HEADER as u32);
        let saved = body_saved && self.write_chunked(addr, &hdr[..4]);
        if saved {
            self.log_latest = Some((addr, addr + total));
        } else if body_saved {
            // Err may arrive after the complete marker reached flash. Protect that newer
            // copy too; if the read also fails, no retry may erase either possible copy.
            self.log_commit = Some((addr, addr + total));
            let _ = self.resolve_log_commit();
        }
        // An uncommitted header makes log_scan jump to a sector boundary. Put the retry on
        // one too, beyond any partially written body, instead of hiding it in this sector.
        let next = if saved { addr + total } else { (addr + total).next_multiple_of(SECTOR) };
        self.log_head = Some((next, seq.wrapping_add(1)));
        saved
    }

    // ------------------------------------------------------------ adverts

    pub fn advert_get(&mut self, key: &[u8; 32]) -> Option<Vec<u8>> {
        if self.lent() {
            self.lent_advert(key)
        } else if self.ring {
            let i = self.ring_find(key)?;
            self.slot_data(i)
        } else {
            self.table_get(key)
        }
    }

    pub fn advert_put(&mut self, key: &[u8; 32], data: &[u8]) -> bool {
        if data.len() > MAX_ADVERT_BLOB || self.comp.is_none() {
            return false;
        }
        if self.lent() {
            return self.lent_advert(key).as_deref() == Some(data)
                || self.lent_append(lend::TAG_ADVERT, 0, &[key, data], true);
        }
        if self.ring { self.ring_put(key, data) } else { self.table_put(key, data) }
    }

    pub fn advert_delete(&mut self, key: &[u8; 32]) {
        if self.lent() {
            if self.lent_advert(key).is_some() {
                self.lent_append(lend::TAG_ADVERT_GONE, 0, &[key], false);
            }
        } else if self.ring {
            while let Some(i) = self.ring_find(key) {
                if !self.mark_deleted(i) {
                    break;
                }
            }
        } else {
            self.table_delete(key)
        }
    }

    /// A slot's record: `[state][len][key 32][data]`.
    fn slot_head(&mut self, i: u32) -> Option<[u8; 36]> {
        let addr = self.slot_addr(i)?;
        self.read_words::<36>(addr)
    }

    fn slot_data(&mut self, i: u32) -> Option<Vec<u8>> {
        let rec = self.read_chunked(self.slot_addr(i)?, SLOT as usize)?;
        let len = (rec[1] as usize).min(MAX_ADVERT_BLOB);
        Some(rec[34..34 + len].to_vec())
    }

    fn mark_deleted(&mut self, i: u32) -> bool {
        let Some(addr) = self.slot_addr(i) else {
            return false;
        };
        let Some(mut w) = self.read_words::<4>(addr) else {
            return false;
        };
        w[0] = SLOT_DELETED; // only clears bits: programmable without an erase
        self.write_chunked(addr, &w)
    }

    // ------------------------------------------------------------ advert ring (with lending)

    fn ring_slots(&self) -> u32 {
        RING_SECTORS * SLOTS_PER_SECTOR
    }

    /// The next slot, reconstructed from the blank run or an interrupted boundary append.
    /// A full ring read never erases a sector. Reclaiming space is left to the next writer.
    fn ring_head(&mut self) -> u32 {
        if let Some(h) = self.ring_head {
            return h;
        }
        let n = self.ring_slots();
        let mut after_interrupted = None;
        let blank: Vec<bool> = (0..n)
            .map(|i| {
                self.ring_slot(i).is_some_and(|record| {
                    let blank = record.iter().all(|&b| b == SLOT_FREE);
                    if !blank && record[..4] == [SLOT_FREE; 4] && (i + 1).is_multiple_of(SLOTS_PER_SECTOR) {
                        after_interrupted = Some((i + 1) % n);
                    }
                    blank
                })
            })
            .collect();
        let head = (0..n)
            .find(|&i| blank[i as usize] && !blank[((i + n - 1) % n) as usize])
            .or(after_interrupted)
            .unwrap_or(0);
        self.ring_head = Some(head);
        head
    }

    fn ring_slot(&mut self, i: u32) -> Option<[u8; SLOT as usize]> {
        self.read_words::<{ SLOT as usize }>(self.slot_addr(i)?)
    }

    fn slot_is_blank(&mut self, i: u32) -> Option<bool> {
        self.ring_slot(i).map(|record| record.iter().all(|&b| b == SLOT_FREE))
    }

    fn erase_ring_sector(&mut self, slot: u32) -> bool {
        match self.slot_addr(slot) {
            Some(addr) => self.erase_sector(addr - addr % SECTOR),
            None => false,
        }
    }

    /// The newest slot holding `key`, from the head backwards.
    fn ring_find(&mut self, key: &[u8; 32]) -> Option<u32> {
        let (n, head) = (self.ring_slots(), self.ring_head());
        (1..=n).map(|k| (head + n - k) % n).find(|&i| {
            self.slot_head(i).is_some_and(|h| h[0] == SLOT_USED && h[2..34] == key[..])
        })
    }

    fn ring_put(&mut self, key: &[u8; 32], data: &[u8]) -> bool {
        let old = self.ring_find(key);
        if let Some(i) = old
            && self.slot_data(i).as_deref() == Some(data)
        {
            return true; // unchanged: no flash wear
        }
        let n = self.ring_slots();
        let mut i = self.ring_head();
        // A failed rollover may leave the next sector occupied. Never reclaim the one
        // holding the advert being replaced before the new copy is committed.
        loop {
            let Some(blank) = self.slot_is_blank(i) else {
                return false;
            };
            if blank {
                break;
            }
            if i.is_multiple_of(SLOTS_PER_SECTOR) {
                if old.is_some_and(|old| old / SLOTS_PER_SECTOR == i / SLOTS_PER_SECTOR)
                    || !self.erase_ring_sector(i)
                {
                    return false;
                }
                break;
            }
            i = (i + 1) % n;
        }
        if i.is_multiple_of(SLOTS_PER_SECTOR) {
            let previous = (i + n - 1) % n;
            let Some(record) = self.ring_slot(previous) else {
                return false;
            };
            // The next sector has space now. Retire the old incomplete-tail marker
            // before moving on so a later recovery only finds the current marker.
            if record[..4] == [SLOT_FREE; 4]
                && record[4..].iter().any(|&b| b != SLOT_FREE)
                && !self.mark_deleted(previous)
            {
                return false;
            }
        }
        let Some(addr) = self.slot_addr(i) else {
            return false;
        };
        let mut rec = vec![0xFFu8; SLOT as usize];
        rec[..4].copy_from_slice(&[SLOT_USED, data.len() as u8, key[0], key[1]]);
        rec[4..34].copy_from_slice(&key[2..]);
        rec[34..34 + data.len()].copy_from_slice(data);
        let next = (i + 1) % n;
        // Write the entire first word only at commit, so deleting a new slot is
        // the second program of that word.
        if !self.write_chunked(addr + 4, &rec[4..]) || !self.write_chunked(addr, &rec[..4]) {
            // Retry a still-blank slot, or skip a partially programmed one. Neither
            // the prior copy nor the next sector is touched on this path.
            self.ring_head = Some(if self.slot_is_blank(i) == Some(true) { i } else { next });
            return false;
        }

        self.ring_head = Some(next);
        let mut ok = old.is_none_or(|old| self.mark_deleted(old));
        // The next sector can now be cleared, even if it held the old copy.
        if next.is_multiple_of(SLOTS_PER_SECTOR) {
            ok &= self.erase_ring_sector(next);
        }
        ok
    }

    /// Up to `max` adverts of the ring, newest first: `(key, data)`.
    fn ring_newest(&mut self, max: usize) -> Vec<([u8; 32], Vec<u8>)> {
        let (n, head) = (self.ring_slots(), self.ring_head());
        let mut out: Vec<([u8; 32], Vec<u8>)> = Vec::new();
        for i in (1..=n).map(|k| (head + n - k) % n) {
            if out.len() >= max {
                break;
            }
            if let Some(h) = self.slot_head(i).filter(|h| h[0] == SLOT_USED) {
                let key: [u8; 32] = h[2..34].try_into().unwrap();
                if !out.iter().any(|(k, _)| *k == key)
                    && let Some(d) = self.slot_data(i)
                {
                    out.push((key, d));
                }
            }
        }
        out
    }

    // ------------------------------------------------------------ advert table

    fn table_slots(&self) -> u32 {
        COMP_TABLE_SECTORS * SLOTS_PER_SECTOR
    }

    fn slot_addr(&self, i: u32) -> Option<u32> {
        let (base, _) = self.comp?;
        Some(base + (COMP_TABLE_FIRST + i / SLOTS_PER_SECTOR) * SECTOR + (i % SLOTS_PER_SECTOR) * SLOT)
    }

    /// Probe sequence for a key: `(slot, state, key matches)` until a free slot.
    fn find_slot(&mut self, key: &[u8; 32]) -> (Option<u32>, Option<u32>) {
        let n = self.table_slots();
        let start = u32::from_le_bytes(key[..4].try_into().unwrap()) % n;
        let mut first_reusable = None;
        for k in 0..n {
            let i = (start + k) % n;
            let Some(addr) = self.slot_addr(i) else {
                break;
            };
            let Some(head) = self.read_words::<36>(addr) else {
                break;
            };
            match head[0] {
                SLOT_FREE => return (None, first_reusable.or(Some(i))),
                SLOT_USED if head[2..34] == key[..] => return (Some(i), first_reusable),
                SLOT_DELETED if first_reusable.is_none() => first_reusable = Some(i),
                _ => {}
            }
        }
        (None, first_reusable)
    }

    fn table_get(&mut self, key: &[u8; 32]) -> Option<Vec<u8>> {
        let (found, _) = self.find_slot(key);
        self.slot_data(found?)
    }

    fn table_put(&mut self, key: &[u8; 32], data: &[u8]) -> bool {
        let mut rec = vec![0xFFu8; SLOT as usize];
        rec[0] = SLOT_USED;
        rec[1] = data.len() as u8;
        rec[2..34].copy_from_slice(key);
        rec[34..34 + data.len()].copy_from_slice(data);
        let (found, reusable) = self.find_slot(key);
        if let Some(i) = found {
            if self.table_get(key).as_deref() == Some(data) {
                return true; // unchanged: no flash wear
            }
            self.rewrite_slot(i, &rec)
        } else if let Some(i) = reusable {
            let addr = self.slot_addr(i).unwrap();
            match self.read_words::<4>(addr) {
                // a free slot can be programmed directly; a deleted one needs its sector rewritten
                Some(w) if w[0] == SLOT_FREE => self.write_chunked(addr, &rec),
                _ => self.rewrite_slot(i, &rec),
            }
        } else {
            false // table full
        }
    }

    fn table_delete(&mut self, key: &[u8; 32]) {
        if let (Some(i), _) = self.find_slot(key) {
            self.mark_deleted(i);
        }
    }

    /// Read-modify-write the sector holding slot `i`.
    fn rewrite_slot(&mut self, i: u32, rec: &[u8]) -> bool {
        let addr = self.slot_addr(i).unwrap();
        let sector = addr - addr % SECTOR;
        let Some(mut data) = self.read_chunked(sector, SECTOR as usize) else {
            return false;
        };
        let off = (addr - sector) as usize;
        data[off..off + SLOT as usize].copy_from_slice(rec);
        self.erase_sector(sector) && self.write_chunked(sector, &data)
    }

    /// Used and total size of the companion partition, KiB (of the area the data is in while
    /// the partition is lent).
    pub fn comp_usage_kb(&mut self) -> (u32, u32) {
        if let Some((used, size)) = self.lent_usage() {
            return (used / 1024, size / 1024);
        }
        let Some((_, size)) = self.comp else {
            return (0, 0);
        };
        let log = self.log_head.map_or(0, |(addr, _)| addr - self.log_range().map_or(0, |r| r.0));
        ((self.log_first() * SECTOR + log) / 1024, size / 1024)
    }
}

fn bytemuck_bytes(buf: &mut [u32; 64]) -> &mut [u8; 256] {
    // SAFETY: same size, u8 has no alignment requirement, any bit pattern is valid
    unsafe { &mut *(buf as *mut [u32; 64] as *mut [u8; 256]) }
}

#[cfg(test)]
mod tests {
    use embedded_storage::nor_flash::{ErrorType, NorFlashErrorKind};

    use super::*;

    /// A NOR flash in RAM: erase sets 0xFF, a write only clears bits.
    pub(super) struct RamFlash(pub(super) Vec<u8>);

    impl ErrorType for RamFlash {
        type Error = NorFlashErrorKind;
    }

    impl ReadNorFlash for RamFlash {
        const READ_SIZE: usize = 4;
        fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
            let at = offset as usize;
            bytes.copy_from_slice(self.0.get(at..at + bytes.len()).ok_or(NorFlashErrorKind::OutOfBounds)?);
            Ok(())
        }
        fn capacity(&self) -> usize {
            self.0.len()
        }
    }

    impl NorFlash for RamFlash {
        const WRITE_SIZE: usize = 4;
        const ERASE_SIZE: usize = SECTOR as usize;
        fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
            self.0.get_mut(from as usize..to as usize).ok_or(NorFlashErrorKind::OutOfBounds)?.fill(0xFF);
            Ok(())
        }
        fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
            let at = offset as usize;
            let to = self.0.get_mut(at..at + bytes.len()).ok_or(NorFlashErrorKind::OutOfBounds)?;
            to.iter_mut().zip(bytes).for_each(|(t, b)| *t &= b);
            Ok(())
        }
    }

    #[derive(Clone, Copy)]
    enum WriteFault {
        Body { slot: u32, written: usize },
        Commit { slot: u32 },
        At { offset: u32, written: usize },
        NextBody { written: usize },
    }

    struct FaultFlash {
        ram: RamFlash,
        fail: Option<WriteFault>,
        fail_read: Option<u32>,
        fail_erase: bool,
        read_bytes: usize,
    }

    impl FaultFlash {
        fn new(ram: RamFlash) -> Self {
            Self { ram, fail: None, fail_read: None, fail_erase: false, read_bytes: 0 }
        }
    }

    impl ErrorType for FaultFlash {
        type Error = NorFlashErrorKind;
    }

    impl ReadNorFlash for FaultFlash {
        const READ_SIZE: usize = RamFlash::READ_SIZE;

        fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
            self.read_bytes += bytes.len();
            if self.fail_read == Some(offset) {
                return Err(NorFlashErrorKind::Other);
            }
            self.ram.read(offset, bytes)
        }

        fn capacity(&self) -> usize {
            self.ram.capacity()
        }
    }

    impl NorFlash for FaultFlash {
        const WRITE_SIZE: usize = RamFlash::WRITE_SIZE;
        const ERASE_SIZE: usize = RamFlash::ERASE_SIZE;

        fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
            if core::mem::take(&mut self.fail_erase) {
                // A failed erase may already have changed part of its destination.
                self.ram.0[from as usize..(from + SECTOR / 2) as usize].fill(0xFF);
                return Err(NorFlashErrorKind::Other);
            }
            self.ram.erase(from, to)
        }

        fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
            let end = offset + bytes.len() as u32;
            let written = match self.fail {
                Some(WriteFault::Body { slot, written }) if (offset..end).contains(&(slot + 4)) => written,
                Some(WriteFault::Commit { slot }) if offset == slot && bytes.len() == 4 => 0,
                Some(WriteFault::At { offset: at, written }) if offset == at => written,
                Some(WriteFault::NextBody { written }) if bytes.len() == 256 => written,
                _ => return self.ram.write(offset, bytes),
            };
            self.fail = None;
            if written != 0 {
                self.ram.write(offset, &bytes[..written])?;
            }
            Err(NorFlashErrorKind::Other)
        }
    }

    // the Pro Micro's layout, from 0: overflow 2 sectors, a sector between, data 64 KiB
    const OVERFLOW: (u32, u32) = (0, 2 * SECTOR);
    const DATA: (u32, u32) = (3 * SECTOR, 16 * SECTOR);

    fn flash() -> RamFlash {
        RamFlash(vec![0x5A; (3 + 16) as usize * SECTOR as usize])
    }

    #[test]
    fn esp_rollback_record_survives_slot_errors_until_destination_boots() {
        use crate::esp_ota_trial::{FwRecord, MAX_TRIAL_BOOTS, Rollback, TrialBoot};

        let mount = |flash| Store::with_regions(flash, DATA, None);
        for booted_after_error in [0, 1] {
            let mut store = mount(flash());
            let trial = FwRecord { trial: Some([1, 0, MAX_TRIAL_BOOTS]), skip: 0, prev: "previous".into() };
            assert!(trial.save(&mut store));
            assert!(matches!(FwRecord::load(&mut store).on_boot(&mut store, 1), TrialBoot::Rollback));

            let result = FwRecord::load(&mut store).request_rollback(
                &mut store,
                1,
                0,
                || (69, "failed image".into()),
                |store, slot| {
                    assert_eq!(slot, 0);
                    assert!(FwRecord::load(store).rollback_pending());
                    false
                },
            );
            assert_eq!(result, Rollback::SlotError);

            // An OTA-data error may leave the original slot selected or occur after the switch.
            let mut store = mount(core::mem::replace(store.flash(), RamFlash(Vec::new())));
            let mut pending = FwRecord::load(&mut store);
            assert!(pending.rollback_pending());
            if booted_after_error == 1 {
                assert!(matches!(pending.on_boot(&mut store, 1), TrialBoot::Rollback));
                let result = pending.request_rollback(
                    &mut store,
                    1,
                    0,
                    || panic!("the retry must reuse the saved record"),
                    |_, slot| slot == 0,
                );
                assert_eq!(result, Rollback::Selected);
                assert!(FwRecord::load(&mut store).rollback_pending());
                store = mount(core::mem::replace(store.flash(), RamFlash(Vec::new())));
                pending = FwRecord::load(&mut store);
                assert!(matches!(pending.on_boot(&mut store, 1), TrialBoot::RollbackRejected));
                assert!(FwRecord::load(&mut store).rollback_pending());
            }
            assert!(matches!(pending.on_boot(&mut store, 0), TrialBoot::RolledBack));
            let completed = FwRecord::load(&mut store);
            assert_eq!(completed.trial, None);
            assert_eq!(completed.skip, 69);
            assert_eq!(completed.prev, "failed image");
        }
    }

    #[test]
    fn esp_rollback_keeps_trial_and_avoids_selecting_on_record_write_error() {
        use crate::esp_ota_trial::{FwRecord, MAX_TRIAL_BOOTS, Rollback};

        let mut store = Store::with_regions(flash(), DATA, None);
        let trial = Some([1, 0, MAX_TRIAL_BOOTS]);
        assert!(FwRecord { trial, skip: 0, prev: "previous".into() }.save(&mut store));
        // The first journal record is readable, but erasing the alternate sector fails.
        let alternate = store.blob_addr(Blob::OtaTrial).unwrap()[1];
        store.flash().0.truncate(alternate as usize);
        let result = FwRecord::load(&mut store).request_rollback(
            &mut store,
            1,
            0,
            || (69, "failed image".into()),
            |_, _| panic!("the boot slot must not change before the rollback is recorded"),
        );
        assert_eq!(result, Rollback::RecordError);
        assert_eq!(FwRecord::load(&mut store).trial, trial);
    }

    #[test]
    fn esp_last_trial_boot_is_still_a_trial() {
        use crate::esp_ota_trial::{FwRecord, MAX_TRIAL_BOOTS, TrialBoot};

        let mut store = Store::with_regions(flash(), DATA, None);
        assert!(store.save(Blob::OtaTrial, &[1, 0, MAX_TRIAL_BOOTS - 1]));
        assert!(matches!(
            FwRecord::load(&mut store).on_boot(&mut store, 1),
            TrialBoot::Trial(MAX_TRIAL_BOOTS)
        ));
        let trial = FwRecord::load(&mut store);
        assert_eq!(trial.trial, Some([1, 0, MAX_TRIAL_BOOTS]));
        assert!(!trial.rollback_pending());
    }

    #[test]
    fn a_blob_past_the_data_region_goes_to_the_overflow() {
        let mut store = Store::with_regions(flash(), DATA, None).with_overflow(OVERFLOW);
        assert!(store.save(Blob::RoomAcl, b"acl"));
        assert!(store.save(Blob::Sensors, b"bme 76"));
        assert!(store.save(Blob::Sensors, b"bme 77"));
        assert_eq!(store.load(Blob::Sensors).as_deref(), Some(&b"bme 77"[..]));
        assert_eq!(store.load(Blob::RoomAcl).as_deref(), Some(&b"acl"[..]));
        // the sector between is left alone
        assert!(store.flash().0[2 * SECTOR as usize..3 * SECTOR as usize].iter().all(|&b| b == 0x5A));

        assert!(store.erase_all());
        assert_eq!(store.load(Blob::Sensors), None);
        assert_eq!(store.load(Blob::RoomAcl), None);
    }

    // lending, as on the Pro Micro (in sectors): data 16, the companion partition 86 (91 before
    // the ring), the area 5 right after the partition and 7 more after the old one's end
    const COMP_AT: u32 = 16 * SECTOR;
    const COMP: (u32, u32) = (COMP_AT, 86 * SECTOR);
    const LEGACY: u32 = 91 * SECTOR;
    const AREA: [(u32, u32); 2] = [(COMP_AT + 86 * SECTOR, 5 * SECTOR), (COMP_AT + 91 * SECTOR, 7 * SECTOR)];
    const BEFORE: Before = Before { base: COMP_AT, ring: COMP.1, table: LEGACY };

    fn lending_flash() -> RamFlash {
        RamFlash(vec![0xFF; (16 + 98) as usize * SECTOR as usize])
    }

    fn lending(flash: RamFlash) -> Store<RamFlash> {
        Store::with_regions(flash, (0, 16 * SECTOR), Some(COMP)).with_lending(AREA, Some(BEFORE))
    }

    // the Pro Micro since its updates went in place: the partition 20 sectors further on, to the
    // same end
    const MOVED: (u32, u32) = (COMP_AT + 20 * SECTOR, 66 * SECTOR);

    fn moved(flash: RamFlash) -> Store<RamFlash> {
        Store::with_regions(flash, (0, 16 * SECTOR), Some(MOVED)).with_lending(AREA, Some(BEFORE))
    }

    fn key(i: u32) -> [u8; 32] {
        let mut k = [0u8; 32];
        k[..4].copy_from_slice(&i.to_le_bytes());
        k[31] = 0xA5;
        k
    }

    /// A contact list as the companion writes it: 151-byte records, mostly zeros past the name.
    fn contacts(n: u32) -> Vec<u8> {
        let mut out = Vec::new();
        for i in 0..n {
            let mut rec = [0u8; 151];
            rec[..32].copy_from_slice(&key(i));
            rec[32..40].copy_from_slice(b"node-abc");
            rec[131..135].copy_from_slice(&(1_700_000_000 + i).to_le_bytes());
            out.extend_from_slice(&rec);
        }
        out
    }

    /// An update fills the partition.
    fn update_over(store: &mut Store<RamFlash>) {
        store.flash().0[COMP.0 as usize..(COMP.0 + COMP.1) as usize].fill(0x3C);
    }

    #[test]
    fn standalone_companion_ring_clears_old_app_data_and_survives_restart() {
        let region = (COMP_AT, MIN_COMPANION_SIZE);
        let mut flash = lending_flash();
        flash.0[region.0 as usize..(region.0 + region.1) as usize].fill(0x3C);
        let mut store = Store::with_regions(flash, (0, COMP_AT), Some(region)).with_companion_ring();

        assert_eq!(store.mount(), Mount::Fresh);
        assert!(store.comp_save(CompBlob::Identity, b"identity"));
        assert!(store.advert_put(&key(1), b"advert"));
        assert!(!store.lend());

        let flash = core::mem::replace(store.flash(), RamFlash(Vec::new()));
        let mut store = Store::with_regions(flash, (0, COMP_AT), Some(region)).with_companion_ring();
        assert_eq!(store.mount(), Mount::Ready);
        assert_eq!(store.comp_load(CompBlob::Identity).as_deref(), Some(&b"identity"[..]));
        assert_eq!(store.advert_get(&key(1)).as_deref(), Some(&b"advert"[..]));
    }

    #[test]
    fn t096_ota_lends_existing_data_and_keeps_its_trial_record_separate() {
        let data = (0x90000, 0x2000);
        let comp = (0x9C000, MIN_COMPANION_SIZE);
        let aside = [(0x92000, 0xA000), (0x9C000, 0)];
        let flash = RamFlash(vec![0xFF; 0xD5000]);
        let mut old = Store::with_regions(flash, (0x8C000, 0x10000), Some(comp)).with_companion_ring();
        assert_eq!(old.mount(), Mount::Fresh);
        assert!(old.comp_save(CompBlob::Identity, b"identity"));
        assert!(old.comp_save(CompBlob::Prefs, b"name=T096"));
        assert!(old.comp_save(CompBlob::Channels, b"channels"));
        assert!(old.comp_save(CompBlob::Bonds, b"phone"));
        assert!(old.comp_log_append(&contacts(350)));
        assert!(old.advert_put(&key(1), b"advert"));

        let mount = |flash| Store::with_regions(flash, data, Some(comp))
            .with_data_from(Blob::OtaTrial)
            .with_lending(aside, None);
        let mut updated = mount(core::mem::replace(old.flash(), RamFlash(Vec::new())));
        assert_eq!(updated.mount(), Mount::Ready);
        assert!(!updated.save(Blob::Prefs, b"unmapped"));
        assert!(!updated.save(Blob::Regions, b"unmapped"));
        assert!(updated.lend());
        assert!(updated.save(Blob::OtaTrial, b"trial"));
        updated.flash().0[comp.0 as usize..(comp.0 + comp.1) as usize].fill(0x3C);

        let mut updated = mount(core::mem::replace(updated.flash(), RamFlash(Vec::new())));
        assert_eq!(updated.mount(), Mount::Lent);
        assert!(updated.take_back());
        assert_eq!(updated.comp_load(CompBlob::Identity).as_deref(), Some(&b"identity"[..]));
        assert_eq!(updated.comp_load(CompBlob::Prefs).as_deref(), Some(&b"name=T096"[..]));
        assert_eq!(updated.comp_load(CompBlob::Channels).as_deref(), Some(&b"channels"[..]));
        assert_eq!(updated.comp_load(CompBlob::Bonds).as_deref(), Some(&b"phone"[..]));
        assert_eq!(updated.comp_log_latest(), Some(contacts(350)));
        assert_eq!(updated.advert_get(&key(1)).as_deref(), Some(&b"advert"[..]));
        assert_eq!(updated.load(Blob::OtaTrial).as_deref(), Some(&b"trial"[..]));
    }

    fn fault_ring(flash: FaultFlash) -> Store<FaultFlash> {
        let mut store = Store::with_regions(flash, (0, COMP_AT), Some(COMP)).with_lending(AREA, Some(BEFORE));
        assert!(matches!(store.mount(), Mount::Fresh | Mount::Ready));
        store
    }

    fn fault_t096(flash: FaultFlash) -> Store<FaultFlash> {
        let mut store = Store::with_regions(flash, (0x90000, 0x2000), Some((0x9C000, MIN_COMPANION_SIZE)))
            .with_companion_ring();
        assert!(matches!(store.mount(), Mount::Fresh | Mount::Ready));
        store
    }

    fn check_contact_log_retry(stage: u32, written: usize, reopen: bool, at_end: bool) {
        let mut store = fault_ring(FaultFlash::new(lending_flash()));
        if at_end {
            // An append at the last sector, as after earlier snapshots filled the ring.
            let end = store.log_range().unwrap().1;
            store.log_head = Some((end - SECTOR, 20));
        }
        let old = [0x11; 64];
        assert!(store.comp_log_append(&old));
        let failed_at = store.log_head.unwrap().0;
        let old_at = failed_at - (HEADER + old.len()) as u32;
        let failed = if at_end { vec![0x33; SECTOR as usize - 2 * HEADER - old.len()] } else { vec![0x33; 64] };
        store.flash().fail = Some(WriteFault::At { offset: failed_at + stage, written });
        assert!(!store.comp_log_append(&failed));
        assert!(store.flash().fail.is_none());
        // An error may arrive after all four commit bytes reached flash: that new record is valid.
        let before_retry = if stage == 0 && written == 4 { &failed[..] } else { &old[..] };
        assert_eq!(store.comp_log_latest().as_deref(), Some(before_retry));
        assert_eq!(store.read_chunked(old_at + HEADER as u32, old.len()).as_deref(), Some(&old[..]));
        if reopen {
            store = fault_ring(store.flash);
            assert_eq!(store.comp_log_latest().as_deref(), Some(before_retry));
        }

        // Different bits prevent a retry from succeeding accidentally over partially programmed data.
        let retry = [0x55; 96];
        assert!(store.comp_log_append(&retry));
        assert_eq!(store.comp_log_latest().as_deref(), Some(&retry[..]), "stage={stage}, written={written}, reopen={reopen}, end={at_end}");
        let mut remounted = fault_ring(store.flash);
        assert_eq!(remounted.comp_log_latest().as_deref(), Some(&retry[..]));
    }

    #[test]
    fn contact_log_repeated_failed_wraps_preserve_full_t096_snapshot() {
        for reopen in [false, true] {
            let mut store = fault_t096(FaultFlash::new(RamFlash(vec![0xFF; 0xD5000])));
            let old = contacts(350);
            let mut changed = old.clone();
            changed[32] = b'X';
            assert!(store.comp_log_append(&old));
            assert_eq!(store.log_range().unwrap().1 - store.log_range().unwrap().0, 36 * SECTOR);
            // Two maximum snapshots fit, but the next attempt wraps into the last good one.
            for attempt in 0..8 {
                store.flash().fail = Some(WriteFault::NextBody { written: 64 });
                assert!(!store.comp_log_append(&changed));
                assert!(store.flash().fail.is_none());
                assert!(store.comp_log_latest().as_deref() == Some(old.as_slice()), "attempt={attempt}, reopen={reopen}");
                if reopen {
                    store = fault_t096(store.flash);
                    assert!(store.comp_log_latest().as_deref() == Some(old.as_slice()));
                }
            }
            assert!(store.comp_log_append(&changed));
            let mut store = fault_t096(store.flash);
            assert_eq!(store.comp_log_latest(), Some(changed));
        }
    }

    #[test]
    fn contact_log_refuses_wrap_that_would_erase_the_latest_unaligned_header() {
        for (ring, count) in [(false, 216), (true, 350)] {
            let mount = |flash| {
                let store = Store::with_regions(flash, (0, COMP_AT), Some((COMP_AT, MIN_COMPANION_SIZE)));
                if ring { store.with_companion_ring() } else { store }
            };
            let mut store = mount(FaultFlash::new(lending_flash()));
            let old = contacts(count);
            let total = (HEADER + old.len()).next_multiple_of(4) as u32;
            let start = store.log_range().unwrap().0;
            // Seed two compact legacy records: the second header shares a sector with
            // the first body. Neither gap can hold another full snapshot safely.
            for seq in 1u32..=2 {
                let at = start + (seq - 1) * total;
                let hdr = [LOG_MAGIC.to_le_bytes(), seq.to_le_bytes(), (old.len() as u32).to_le_bytes(), crc32(&old).to_le_bytes()].concat();
                store.flash().ram.write(at, &hdr).unwrap();
                store.flash().ram.write(at + HEADER as u32, &old).unwrap();
            }
            let before = store.flash().ram.0.clone();
            assert!(!store.comp_log_append(&old));
            assert!(store.flash().ram.0 == before);
            let mut store = mount(store.flash);
            assert!(store.comp_log_latest().as_deref() == Some(old.as_slice()));
            assert!(!store.comp_log_append(&old));
            assert!(store.flash().ram.0 == before);
            assert!(store.comp_log_append(b"smaller snapshot fits without erasing the old header"));
            let mut store = mount(store.flash);
            assert_eq!(store.comp_log_latest().as_deref(), Some(&b"smaller snapshot fits without erasing the old header"[..]));
            assert!(store.comp_log_append(&old));
            let mut store = mount(store.flash);
            assert!(store.comp_log_latest().as_deref() == Some(old.as_slice()));
        }
    }

    #[test]
    fn contact_log_large_snapshots_keep_wrapping_without_rescanning() {
        for (ring, count) in [(false, 216), (true, 350)] {
            let mount = |flash| {
                let store = Store::with_regions(flash, (0, COMP_AT), Some((COMP_AT, MIN_COMPANION_SIZE)));
                if ring { store.with_companion_ring() } else { store }
            };
            let mut store = mount(FaultFlash::new(lending_flash()));
            let mut data = contacts(count);
            for version in 0..20 {
                data[32] = version;
                store.flash().read_bytes = 0;
                assert!(store.comp_log_append(&data), "version={version}, ring={ring}");
                if version != 0 {
                    assert!(store.flash().read_bytes <= HEADER, "a save must not rescan the log or its payload");
                }
            }
            let mut store = mount(store.flash);
            assert!(store.comp_log_latest().as_deref() == Some(data.as_slice()));
        }
    }

    #[test]
    fn contact_log_failed_commit_is_protected_without_reading_before_retry() {
        for written in [0, 3, 4] {
            for read_error in [false, true] {
                let mut store = fault_t096(FaultFlash::new(RamFlash(vec![0xFF; 0xD5000])));
                let old = contacts(350);
                let mut changed = old.clone();
                changed[32] = b'X';
                assert!(store.comp_log_append(&old));
                let at = store.log_head.unwrap().0.next_multiple_of(SECTOR);
                store.flash().fail = Some(WriteFault::At { offset: at, written });
                store.flash().fail_read = read_error.then_some(at);
                assert!(!store.comp_log_append(&changed));
                assert!(store.flash().fail.is_none());
                if read_error {
                    let before = store.flash().ram.0.clone();
                    for _ in 0..4 {
                        assert!(!store.comp_log_append(&old));
                        assert!(store.flash().ram.0 == before, "unresolved commit must not erase either possible copy");
                    }
                    store.flash().fail_read = None;
                }
                // No comp_log_latest() here: repeated saves must protect the right copy
                // from their cached state, including Err after all magic bytes were written.
                for _ in 0..8 {
                    store.flash().fail = Some(WriteFault::NextBody { written: 64 });
                    assert!(!store.comp_log_append(&old));
                    assert!(store.flash().fail.is_none());
                }
                let expected = if written == 4 { &changed } else { &old };
                assert!(store.comp_log_latest().as_deref() == Some(expected.as_slice()));
                let mut store = fault_t096(store.flash);
                assert!(store.comp_log_latest().as_deref() == Some(expected.as_slice()));
                assert!(store.comp_log_append(&changed));
                let mut store = fault_t096(store.flash);
                assert!(store.comp_log_latest().as_deref() == Some(changed.as_slice()));
            }
        }
    }

    #[test]
    fn contact_log_failed_erase_preserves_the_latest_snapshot() {
        for reopen in [false, true] {
            let mut store = fault_t096(FaultFlash::new(RamFlash(vec![0xFF; 0xD5000])));
            let old = contacts(350);
            let mut changed = old.clone();
            changed[32] = b'X';
            assert!(store.comp_log_append(&old));
            assert!(store.comp_log_append(&changed));
            store.flash().fail_erase = true;
            assert!(!store.comp_log_append(&old));
            assert!(!store.flash().fail_erase);
            if reopen {
                store = fault_t096(store.flash);
            }
            assert!(store.comp_log_latest().as_deref() == Some(changed.as_slice()));
            assert!(store.comp_log_append(&old));
            let mut store = fault_t096(store.flash);
            assert!(store.comp_log_latest().as_deref() == Some(old.as_slice()));
        }
    }

    #[test]
    fn contact_log_retry_after_header_failure_is_discoverable() {
        for written in 0..=HEADER - 4 {
            for at_end in [false, true] {
                check_contact_log_retry(4, written, false, at_end);
            }
        }
    }

    #[test]
    fn contact_log_retry_after_torn_header_and_restart_is_discoverable() {
        for written in 0..=HEADER - 4 {
            for at_end in [false, true] {
                check_contact_log_retry(4, written, true, at_end);
            }
        }
    }

    #[test]
    fn contact_log_retry_after_body_failure_is_discoverable() {
        for written in [0, 1, 4, 32, 63, 64] {
            for reopen in [false, true] {
                for at_end in [false, true] {
                    check_contact_log_retry(HEADER as u32, written, reopen, at_end);
                }
            }
        }
    }

    #[test]
    fn contact_log_retry_after_commit_failure_is_discoverable() {
        for written in 0..=4 {
            for reopen in [false, true] {
                for at_end in [false, true] {
                    check_contact_log_retry(0, written, reopen, at_end);
                }
            }
        }
    }

    #[test]
    fn contact_log_recovers_legacy_torn_headers() {
        for written in 0..=HEADER {
            let mut store = fault_ring(FaultFlash::new(lending_flash()));
            assert!(store.comp_log_append(b"old snapshot"));
            let (at, seq) = store.log_head.unwrap();
            let failed = [0x33; 64];
            let hdr = [LOG_MAGIC.to_le_bytes(), seq.to_le_bytes(), (failed.len() as u32).to_le_bytes(), crc32(&failed).to_le_bytes()].concat();
            // Power fails during the old MAGIC-first header write, potentially inside a word.
            store.flash().ram.write(at, &hdr[..written]).unwrap();
            let mut store = fault_ring(store.flash);
            assert_eq!(store.comp_log_latest().as_deref(), Some(&b"old snapshot"[..]));
            let retry = [0x55; 96]; // a different length also exercises torn length bits
            assert!(store.comp_log_append(&retry));
            let mut store = fault_ring(store.flash);
            assert_eq!(store.comp_log_latest().as_deref(), Some(&retry[..]), "legacy prefix {written}");
        }
    }

    #[test]
    fn contact_log_keeps_legacy_interrupted_body_skippable() {
        let mut store = fault_ring(FaultFlash::new(lending_flash()));
        assert!(store.comp_log_append(b"old snapshot"));
        let (at, seq) = store.log_head.unwrap();
        let failed = [0x33; 64];
        let hdr = [LOG_MAGIC.to_le_bytes(), seq.to_le_bytes(), (failed.len() as u32).to_le_bytes(), crc32(&failed).to_le_bytes()].concat();
        store.flash().ram.write(at, &hdr).unwrap();
        store.flash().ram.write(at + HEADER as u32, &failed[..4]).unwrap();
        let mut store = fault_ring(store.flash);
        assert_eq!(store.comp_log_latest().as_deref(), Some(&b"old snapshot"[..]));
        assert_eq!(store.log_head.unwrap(), (at + (HEADER + failed.len()) as u32, seq + 1));
        assert!(store.comp_log_append(b"retry"));
        let mut store = fault_ring(store.flash);
        assert_eq!(store.comp_log_latest().as_deref(), Some(&b"retry"[..]));
    }

    #[test]
    fn successful_contact_log_appends_keep_the_compact_layout() {
        let mut store = fault_ring(FaultFlash::new(lending_flash()));
        let start = store.log_range().unwrap().0;
        assert!(store.comp_log_append(b"one"));
        assert!(store.comp_log_append(b"second"));
        let used = (HEADER + 3).next_multiple_of(4) + (HEADER + 6).next_multiple_of(4);
        assert_eq!(store.log_head.unwrap(), (start + used as u32, 3));
        let mut store = fault_ring(store.flash);
        assert_eq!(store.comp_log_latest().as_deref(), Some(&b"second"[..]));
        assert_eq!(store.log_head.unwrap(), (start + used as u32, 3));
    }

    #[test]
    fn a_failed_advert_update_keeps_the_previous_copy() {
        for reopen in [false, true] {
            for stage in 0..3 {
                let mut store = fault_ring(FaultFlash::new(lending_flash()));
                let k = key(1);
                assert!(store.advert_put(&k, b"old advert"));
                let slot = store.slot_addr(1).unwrap();
                let failure = match stage {
                    0 => WriteFault::Body { slot, written: 0 },
                    1 => WriteFault::Body { slot, written: 4 },
                    _ => WriteFault::Commit { slot },
                };
                store.flash().fail = Some(failure);
                assert!(!store.advert_put(&k, b"new advert"));
                assert!(store.flash().fail.is_none());
                assert_eq!(store.advert_get(&k).as_deref(), Some(&b"old advert"[..]));

                if reopen {
                    store = fault_ring(store.flash);
                    assert_eq!(store.advert_get(&k).as_deref(), Some(&b"old advert"[..]));
                }
                // Change the retry data so a torn slot cannot safely be programmed in place.
                assert!(store.advert_put(&k, b"different advert"));
                let mut store = fault_ring(store.flash);
                assert_eq!(store.advert_get(&k).as_deref(), Some(&b"different advert"[..]));
            }
        }
    }

    #[test]
    fn a_failed_advert_commit_does_not_erase_the_sector_holding_the_previous_copy() {
        let mut store = fault_ring(FaultFlash::new(lending_flash()));
        let old_slot = SLOTS_PER_SECTOR;
        let old_key = key(old_slot);
        // Fill to the last slot before the sector containing old_key, after wrapping.
        for i in 0..store.ring_slots() + old_slot - 1 {
            assert!(store.advert_put(&key(i), &i.to_le_bytes()));
        }
        let slot = store.slot_addr(old_slot - 1).unwrap();
        store.flash().fail = Some(WriteFault::Commit { slot });
        assert!(!store.advert_put(&old_key, b"new advert"));
        assert!(store.flash().fail.is_none());
        assert_eq!(store.advert_get(&old_key).as_deref(), Some(&old_slot.to_le_bytes()[..]));

        let mut store = fault_ring(store.flash);
        assert_eq!(store.advert_get(&old_key).as_deref(), Some(&old_slot.to_le_bytes()[..]));
        let newer_key = store.ring_slots();
        assert_eq!(store.advert_get(&key(newer_key)).as_deref(), Some(&newer_key.to_le_bytes()[..]));
        assert_eq!(store.ring_head(), old_slot);
        // The next sector can only be reclaimed without risking an update to old_key.
        assert!(!store.advert_put(&old_key, b"retry"));
        assert_eq!(store.advert_get(&old_key).as_deref(), Some(&old_slot.to_le_bytes()[..]));
        assert!(store.advert_put(&key(1_000), b"another key"));
        assert!(store.advert_put(&old_key, b"retry"));
        assert_eq!(store.advert_get(&old_key).as_deref(), Some(&b"retry"[..]));
    }

    #[test]
    fn reopening_uses_the_latest_failed_ring_boundary() {
        let mut store = fault_ring(FaultFlash::new(lending_flash()));
        let n = store.ring_slots();
        for i in 0..n - 1 {
            assert!(store.advert_put(&key(i), &i.to_le_bytes()));
        }
        let slot = store.slot_addr(n - 1).unwrap();
        store.flash().fail = Some(WriteFault::Commit { slot });
        assert!(!store.advert_put(&key(0), b"first failed update"));

        for i in n..n + SLOTS_PER_SECTOR - 1 {
            assert!(store.advert_put(&key(i), &i.to_le_bytes()));
        }
        let slot = store.slot_addr(SLOTS_PER_SECTOR - 1).unwrap();
        store.flash().fail = Some(WriteFault::Commit { slot });
        assert!(!store.advert_put(&key(SLOTS_PER_SECTOR), b"second failed update"));

        let mut store = fault_ring(store.flash);
        assert_eq!(store.ring_head(), SLOTS_PER_SECTOR);
        assert!(store.advert_put(&key(1_000), b"another key"));
        assert_eq!(store.advert_get(&key(n)).as_deref(), Some(&n.to_le_bytes()[..]));
    }

    #[test]
    fn the_ring_keeps_the_newest_adverts() {
        let mut store = lending(lending_flash());
        assert_eq!(store.mount(), Mount::Fresh);
        for i in 0..200 {
            assert!(store.advert_put(&key(i), &[i as u8; 100]));
        }
        // an advert again: one copy, the new one
        assert!(store.advert_put(&key(199), &[7; 90]));
        assert_eq!(store.advert_get(&key(199)), Some(vec![7; 90]));
        assert_eq!(store.advert_get(&key(198)), Some(vec![198; 100]));
        assert_eq!(store.advert_get(&key(0)), None, "the oldest went");
        store.advert_delete(&key(198));
        assert_eq!(store.advert_get(&key(198)), None);

        // after a restart the ring goes on where it was
        let mut store = lending(core::mem::replace(store.flash(), RamFlash(Vec::new())));
        assert_eq!(store.mount(), Mount::Ready);
        assert_eq!(store.advert_get(&key(199)), Some(vec![7; 90]));
        assert!(store.advert_put(&key(500), &[1; 10]));
        assert_eq!(store.advert_get(&key(197)), Some(vec![197; 100]));
        assert_eq!(store.advert_get(&key(500)), Some(vec![1; 10]));
    }

    #[test]
    fn data_lent_to_an_update_comes_back() {
        let mut store = lending(lending_flash());
        assert_eq!(store.mount(), Mount::Fresh);
        assert!(store.comp_save(CompBlob::Identity, &[1; 96]));
        assert!(store.comp_save(CompBlob::Prefs, b"name=a"));
        for i in 0..30 {
            assert!(store.advert_put(&key(i), &[i as u8; 120]));
        }
        assert!(store.comp_log_append(&contacts(350)));

        assert!(store.lend());
        update_over(&mut store);
        assert!(store.lent());
        assert_eq!(store.comp_load(CompBlob::Identity), Some(vec![1; 96]));
        assert_eq!(store.comp_log_latest(), Some(contacts(350)));
        assert_eq!(store.advert_get(&key(29)), Some(vec![29; 120]));
        assert_eq!(store.advert_get(&key(5)), None, "only the newest 20 move");

        // what changes meanwhile is kept
        assert!(store.comp_save(CompBlob::Prefs, b"name=b"));
        assert!(store.comp_log_append(&contacts(351)));
        assert!(store.advert_put(&key(77), &[77; 50]));
        store.advert_delete(&key(29));
        assert_eq!(store.comp_load(CompBlob::Prefs).as_deref(), Some(&b"name=b"[..]));
        assert_eq!(store.advert_get(&key(29)), None);

        // a restart meanwhile finds it there
        let mut store = lending(core::mem::replace(store.flash(), RamFlash(Vec::new())));
        assert_eq!(store.mount(), Mount::Lent);
        assert_eq!(store.comp_log_latest(), Some(contacts(351)));

        assert!(store.take_back());
        assert!(!store.lent());
        let mut store = lending(core::mem::replace(store.flash(), RamFlash(Vec::new())));
        assert_eq!(store.mount(), Mount::Ready);
        assert_eq!(store.comp_load(CompBlob::Identity), Some(vec![1; 96]));
        assert_eq!(store.comp_load(CompBlob::Prefs).as_deref(), Some(&b"name=b"[..]));
        assert_eq!(store.comp_log_latest(), Some(contacts(351)));
        assert_eq!(store.advert_get(&key(77)), Some(vec![77; 50]));
        assert_eq!(store.advert_get(&key(28)), Some(vec![28; 120]));
        assert_eq!(store.advert_get(&key(29)), None);
    }

    #[test]
    fn a_take_back_cut_short_is_done_again() {
        let mut store = lending(lending_flash());
        store.mount();
        assert!(store.comp_save(CompBlob::Identity, &[2; 96]));
        assert!(store.comp_log_append(&contacts(40)));
        assert!(store.lend());
        update_over(&mut store);
        // the partition half written back when the power went: the area still holds the data
        store.flash().0[COMP.0 as usize..(COMP.0 + 10 * SECTOR) as usize].fill(0xFF);
        let mut store = lending(core::mem::replace(store.flash(), RamFlash(Vec::new())));
        assert_eq!(store.mount(), Mount::Lent);
        assert!(store.take_back());
        assert_eq!(store.comp_load(CompBlob::Identity), Some(vec![2; 96]));
        assert_eq!(store.comp_log_latest(), Some(contacts(40)));
    }

    #[test]
    fn appends_stop_short_of_the_room_for_blobs() {
        let mut store = lending(lending_flash());
        store.mount();
        assert!(store.comp_save(CompBlob::Identity, &[3; 96]));
        assert!(store.lend());
        // contact lists that pack badly: the area fills, then the blobs still go in
        let noisy: Vec<u8> = (0..20_000u32).map(|i| (i % 251 + 1) as u8).collect();
        assert!(store.comp_log_append(&noisy));
        assert!(store.comp_log_append(&noisy));
        assert!(!store.comp_log_append(&noisy));
        assert!(store.comp_save(CompBlob::Clock, &[9; 4]));
        assert_eq!(store.comp_load(CompBlob::Clock), Some(vec![9; 4]));
        assert_eq!(store.comp_log_latest(), Some(noisy));
    }

    #[test]
    fn data_too_large_for_the_area_is_not_lent() {
        let mut store = lending(lending_flash());
        store.mount();
        let noisy: Vec<u8> = (0..60_000u32).map(|i| (i % 251 + 1) as u8).collect();
        assert!(store.comp_log_append(&noisy));
        assert!(!store.lend());
        assert!(!store.lent());
        assert_eq!(store.comp_log_latest(), Some(noisy));
    }

    #[test]
    fn the_layout_before_the_ring_moves_to_it() {
        // the partition as the companion laid it out before: advert table, log up to 91 sectors
        let mut old = Store::with_regions(lending_flash(), (0, 16 * SECTOR), Some((COMP_AT, LEGACY)));
        assert!(old.comp_save(CompBlob::Identity, &[4; 96]));
        assert!(old.comp_save(CompBlob::Channels, b"public"));
        for i in 0..40 {
            assert!(old.advert_put(&key(i), &[i as u8; 60]));
        }
        // enough snapshots for the newest to lie past the new end
        for n in 300..306 {
            assert!(old.comp_log_append(&contacts(n)));
        }
        let mut store = lending(core::mem::replace(old.flash(), RamFlash(Vec::new())));
        assert_eq!(store.mount(), Mount::Moved);
        assert_eq!(store.comp_load(CompBlob::Identity), Some(vec![4; 96]));
        assert_eq!(store.comp_load(CompBlob::Channels).as_deref(), Some(&b"public"[..]));
        assert_eq!(store.comp_log_latest(), Some(contacts(305)));
        assert_eq!((0..40).filter(|&i| store.advert_get(&key(i)).is_some()).count(), 20);
        let mut store = lending(core::mem::replace(store.flash(), RamFlash(Vec::new())));
        assert_eq!(store.mount(), Mount::Ready);
        assert_eq!(store.comp_log_latest(), Some(contacts(305)));
    }

    #[test]
    fn companion_clock_follows_the_lent_partition() {
        let mut store = lending(lending_flash());
        assert_eq!(store.mount(), Mount::Fresh);
        assert!(store.comp_save(CompBlob::Clock, &100u32.to_le_bytes()));
        assert!(store.comp_save(CompBlob::Clock, &101u32.to_le_bytes()));
        assert!(store.lend());
        assert_eq!(store.comp_load(CompBlob::Clock).as_deref(), Some(101u32.to_le_bytes().as_slice()));
        assert!(store.comp_save(CompBlob::Clock, &102u32.to_le_bytes()));
        assert!(store.take_back());
        assert_eq!(store.comp_load(CompBlob::Clock).as_deref(), Some(102u32.to_le_bytes().as_slice()));
    }

    #[test]
    fn the_data_follows_the_partition_where_it_begins_now() {
        let mut old = lending(lending_flash());
        assert_eq!(old.mount(), Mount::Fresh);
        assert!(old.comp_save(CompBlob::Identity, &[6; 96]));
        assert!(old.comp_save(CompBlob::Prefs, b"name=c"));
        for i in 0..30 {
            assert!(old.advert_put(&key(i), &[i as u8; 80]));
        }
        for n in 200..204 {
            assert!(old.comp_log_append(&contacts(n)));
        }
        let mut store = moved(core::mem::replace(old.flash(), RamFlash(Vec::new())));
        assert_eq!(store.mount(), Mount::Moved);
        assert_eq!(store.comp_load(CompBlob::Identity), Some(vec![6; 96]));
        assert_eq!(store.comp_load(CompBlob::Prefs).as_deref(), Some(&b"name=c"[..]));
        assert_eq!(store.comp_log_latest(), Some(contacts(203)));
        assert_eq!(store.advert_get(&key(29)), Some(vec![29; 80]));
        assert_eq!(store.advert_get(&key(9)), None, "only the newest 20 move");
        let mut store = moved(core::mem::replace(store.flash(), RamFlash(Vec::new())));
        assert_eq!(store.mount(), Mount::Ready);
        assert_eq!(store.comp_log_latest(), Some(contacts(203)));
        assert!(store.lend() && store.take_back());
        assert_eq!(store.comp_load(CompBlob::Identity), Some(vec![6; 96]));
    }

    #[test]
    fn a_move_cut_short_is_done_again() {
        let mut old = lending(lending_flash());
        old.mount();
        assert!(old.comp_save(CompBlob::Identity, &[7; 96]));
        assert!(old.comp_log_append(&contacts(120)));
        // the power went with the new partition half written: the area holds the data
        let mut store = moved(core::mem::replace(old.flash(), RamFlash(Vec::new())));
        assert!(store.lend_from((COMP_AT, COMP.1), true));
        store.flash().0[MOVED.0 as usize..(MOVED.0 + 10 * SECTOR) as usize].fill(0xFF);
        let mut store = moved(core::mem::replace(store.flash(), RamFlash(Vec::new())));
        assert_eq!(store.mount(), Mount::Lent);
        assert!(store.take_back());
        assert_eq!(store.comp_load(CompBlob::Identity), Some(vec![7; 96]));
        assert_eq!(store.comp_log_latest(), Some(contacts(120)));
    }

    #[test]
    fn the_table_layout_follows_the_partition_too() {
        let mut old = Store::with_regions(lending_flash(), (0, 16 * SECTOR), Some((COMP_AT, LEGACY)));
        assert!(old.comp_save(CompBlob::Identity, &[8; 96]));
        for i in 0..10 {
            assert!(old.advert_put(&key(i), &[i as u8; 60]));
        }
        assert!(old.comp_log_append(&contacts(77)));
        let mut store = moved(core::mem::replace(old.flash(), RamFlash(Vec::new())));
        assert_eq!(store.mount(), Mount::Moved);
        assert_eq!(store.comp_load(CompBlob::Identity), Some(vec![8; 96]));
        assert_eq!(store.comp_log_latest(), Some(contacts(77)));
        assert_eq!((0..10).filter(|&i| store.advert_get(&key(i)).is_some()).count(), 10);
    }

    #[test]
    fn a_partition_with_something_else_in_it_starts_empty() {
        let mut flash = lending_flash();
        flash.0[COMP.0 as usize..(COMP.0 + COMP.1) as usize].fill(0x11);
        let mut store = lending(flash);
        assert_eq!(store.mount(), Mount::Fresh);
        assert_eq!(store.comp_load(CompBlob::Identity), None);
        assert_eq!(store.comp_log_latest(), None);
        let mut store = lending(core::mem::replace(store.flash(), RamFlash(Vec::new())));
        assert_eq!(store.mount(), Mount::Ready);
    }

    #[test]
    fn a_factory_reset_while_lent_leaves_the_update_alone() {
        let mut store = lending(lending_flash());
        store.mount();
        assert!(store.comp_save(CompBlob::Identity, &[5; 96]));
        assert!(store.lend());
        update_over(&mut store);
        assert!(store.comp_erase());
        assert!(store.lent());
        assert_eq!(store.comp_load(CompBlob::Identity), None);
        assert!(store.flash().0[COMP.0 as usize..(COMP.0 + COMP.1) as usize].iter().all(|&b| b == 0x3C));
    }

    #[test]
    fn without_an_overflow_a_blob_past_the_data_region_is_not_kept() {
        let mut store = Store::with_regions(flash(), DATA, None);
        assert!(!store.save(Blob::Sensors, b"bme 76"));
        assert_eq!(store.load(Blob::Sensors), None);
        assert!(store.erase_all());
        assert!(store.flash().0[..3 * SECTOR as usize].iter().all(|&b| b == 0x5A));
    }

    #[test]
    fn streamed_lend_and_take_back_preserve_zero_run_boundaries() {
        let mut store = lending(lending_flash());
        store.mount();
        // Mix zero runs of 254, 255, 256 and 512 bytes across 256-byte flash chunks and across the
        // two-piece rescue area boundary.
        let mut payload = Vec::new();
        for run in [0usize, 1, 2, 254, 255, 256, 512, 3, 255, 17] {
            payload.extend(core::iter::repeat_n(0u8, run));
            payload.extend_from_slice(&[0xA5, 0x5A, (run & 0xFF) as u8, 0x7E]);
        }
        payload.extend_from_slice(&contacts(300));
        payload.extend(core::iter::repeat_n(0u8, 300));
        assert!(store.comp_log_append(&payload));
        assert!(store.lend());
        update_over(&mut store);
        assert_eq!(store.comp_log_latest(), Some(payload.clone()));
        assert!(store.take_back());
        assert_eq!(store.comp_log_latest(), Some(payload));
    }
}
