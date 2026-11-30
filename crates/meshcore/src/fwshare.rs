//! Firmware passed along the mesh (this firmware's extension, off by default at both ends): a
//! repeater with an internet link (`set fw.serve on`) hands signed releases on to the companions
//! next to it, and a companion that pins a root key (`fw.auto`) asks it for an update by itself,
//! connected to nothing. Neither end trusts the other or the server the repeater fetched from: a
//! companion pulls only while it pins a root key, and installs only what that root signed (see
//! [`crate::release`], [`crate::ota`]), and what its owner signed too when it pins an owner key.
//!
//! What travels is a delta file (`.mcfd`, made by the release CI with `ota-sign delta`): the signed
//! envelope of the new release, the image the delta starts from, and the delta, a zlib-compressed
//! bsdiff patch as LoRa updates use (see [`crate::ota::REQ_TYPE_OTA_BEGIN`]):
//!
//! ```text
//! envelope | base_len u32 | base_sha256 32 | patch
//! ```
//!
//! The requests are anonymous (ANON_REQ, kinds below the printable bytes a login's password starts
//! with) and direct only: they reach a neighbour, and are never flooded. Their data, after
//! upstream's `[tag u32][kind u8][reply path_len u8][reply path]` prologue, and the replies after
//! the reflected tag:
//!
//! - `FW_QUERY [board u8][role u8][counter u32][base_len u32][base_sha256 first 8][channel u8]
//!   [owner first 8]` -> `[status]`, and for `READY` `[len u32][id u32][counter u32][version_len u8]
//!   [version]`, for `FETCHING` `[retry_secs u16]`. The channel (see [`release::channel`]) may be
//!   left out: stable. Its bit 7 asks for a fresh answer: someone asked for an update by hand, so
//!   the repeater forgets what it knew about this image (that the server had nothing newer) and
//!   asks again. The owner is the start of the fingerprint of the owner key the companion pins
//!   (see [`crate::release`]), zeroes or left out for none: only a release that key signed is an
//!   update then, and the file carries that signature.
//! - `FW_GET [id u32][offset u32][len u8]` -> `[status][offset u32][data]`

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

use crate::FIRMWARE_VERSION;
use crate::ota::{
    OtaEndpoint, OtaError, REQ_TYPE_OTA_BEGIN, REQ_TYPE_OTA_MANIFEST, REQ_TYPE_OTA_STATUS,
};
use crate::release::{self, Envelope, Manifest, Peek};

pub const ANON_REQ_TYPE_FW_QUERY: u8 = 0x1C;
pub const ANON_REQ_TYPE_FW_GET: u8 = 0x1D;

/// Data in one FW_GET reply: with the tag, status and offset (9 bytes) it fills a RESPONSE
/// datagram, which takes at most 167 bytes (upstream's `createDatagram` bound); a multiple of 4
/// for flash writes.
pub const FW_PIECE: usize = 156;

/// Reply statuses.
pub mod status {
    /// FW_QUERY: an update is here (its length, id, release follow). FW_GET: the data follows.
    pub const READY: u8 = 0;
    /// The repeater is fetching it: ask again after `retry_secs`.
    pub const FETCHING: u8 = 1;
    /// No newer release with a delta from this image.
    pub const NONE: u8 = 2;
    /// The repeater can't get updates now (no internet link, or the server failed).
    pub const UNAVAILABLE: u8 = 3;
    /// FW_GET: the repeater holds another file now; query again.
    pub const CHANGED: u8 = 4;
    pub const BAD_REQUEST: u8 = 5;
    /// FW_QUERY: there is an update, but its delta (length follows) is larger than the asking
    /// node takes over LoRa ([`super::FwQuery::max_file`]): it goes in over USB or BLE.
    pub const TOO_LARGE: u8 = 6;
}

/// The largest update file a node takes over LoRa by itself: 160 KB keeps the shared channel busy
/// for some 1.5 hours near the two nodes at SF7/62.5 kHz. Asked by hand (`fw update`), it takes
/// what its update slot holds; a node with less room asks for less ([`FwQuery::max_file`]; a Pro
/// Micro about 60 KB). A query from older firmware, which doesn't say, gets this much.
pub const MAX_LORA_FILE: u32 = 160 * 1024;

/// What a companion asks for: an update for its board and role, from the image it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FwQuery {
    pub board: u8,
    pub role: u8,
    /// Its build's release number: only a newer release is an update.
    pub counter: u32,
    pub base_len: u32,
    pub base_sha8: [u8; 8],
    /// The release channel it follows ([`release::channel`]).
    pub channel: u8,
    /// Asked by hand (`fw update`): what the repeater knew about this image is not good enough.
    pub fresh: bool,
    /// The first bytes of the fingerprint of the owner key whose signature an update must carry;
    /// zeroes for none.
    pub owner8: [u8; 8],
    /// The largest update file the node takes: what its update slot holds next to the image it
    /// rebuilds, by itself at most [`MAX_LORA_FILE`] (a query without it, from older firmware,
    /// gets that).
    pub max_file: u32,
}

/// Bit 7 of FW_QUERY's channel byte: [`FwQuery::fresh`].
const FRESH: u8 = 0x80;

impl FwQuery {
    pub const LEN: usize = 31;
    /// Without an owner key.
    pub const NO_OWNER: [u8; 8] = [0; 8];

    /// [`FwQuery::owner8`] for a device that pins `owners`: the first one.
    pub fn owner_of(owners: &[release::Fingerprint]) -> [u8; 8] {
        owners.first().map_or(Self::NO_OWNER, |fp| fp[..8].try_into().unwrap())
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(Self::LEN);
        b.extend_from_slice(&[self.board, self.role]);
        b.extend_from_slice(&self.counter.to_le_bytes());
        b.extend_from_slice(&self.base_len.to_le_bytes());
        b.extend_from_slice(&self.base_sha8);
        b.push(self.channel | if self.fresh { FRESH } else { 0 });
        b.extend_from_slice(&self.owner8);
        b.extend_from_slice(&self.max_file.to_le_bytes());
        b
    }

    /// A query; without the channel byte (the first version of the request), stable, without the
    /// owner (older companions), none, and without the largest file (older firmware),
    /// [`MAX_LORA_FILE`]. The datagram's zero padding reads the same.
    pub fn parse(b: &[u8]) -> Option<Self> {
        let f = b.get(..18)?;
        Some(Self {
            board: f[0],
            role: f[1],
            counter: u32::from_le_bytes(f[2..6].try_into().unwrap()),
            base_len: u32::from_le_bytes(f[6..10].try_into().unwrap()),
            base_sha8: f[10..18].try_into().unwrap(),
            channel: b.get(18).map(|c| c & !FRESH).filter(|&c| c == release::channel::DEV).unwrap_or(release::channel::STABLE),
            fresh: b.get(18).is_some_and(|c| c & FRESH != 0),
            owner8: b.get(19..27).map_or(Self::NO_OWNER, |o| o.try_into().unwrap()),
            max_file: b
                .get(27..31)
                .map(|m| u32::from_le_bytes(m.try_into().unwrap()))
                .filter(|&m| m != 0)
                .unwrap_or(MAX_LORA_FILE),
        })
    }
}

/// The start of a delta file: the release's envelope and the image the patch applies to.
#[derive(Clone, Debug, PartialEq)]
pub struct DeltaHeader {
    pub envelope: Envelope,
    /// Bytes of the envelope at the start of the file (fed to the update session as they are).
    pub envelope_len: usize,
    pub base_len: u32,
    pub base_sha256: [u8; 32],
}

/// After the envelope: `base_len u32` and `base_sha256`.
const BASE_LEN: usize = 36;

/// Where a file's header ends, if `head` holds enough of it to tell.
pub enum HeaderSize {
    Known(usize),
    /// At least this many bytes are needed to tell.
    NeedMore(usize),
    NotDelta,
}

impl DeltaHeader {
    pub fn size(head: &[u8]) -> HeaderSize {
        match release::peek(head) {
            Peek::Envelope { len } => HeaderSize::Known(len + BASE_LEN),
            Peek::NeedMore(n) => HeaderSize::NeedMore(n),
            Peek::NotEnvelope => HeaderSize::NotDelta,
        }
    }

    /// The header at the start of `head`, if it is whole there.
    pub fn parse(head: &[u8]) -> Option<Self> {
        let (envelope, envelope_len) = Envelope::parse(head)?;
        let base = head.get(envelope_len..envelope_len + BASE_LEN)?;
        Some(Self {
            envelope,
            envelope_len,
            base_len: u32::from_le_bytes(base[..4].try_into().unwrap()),
            base_sha256: base[4..].try_into().unwrap(),
        })
    }

    /// Offset of the patch in the file.
    pub fn patch_offset(&self) -> usize {
        self.envelope_len + BASE_LEN
    }
}

/// A delta file: `envelope` (as it starts a `.mcfw` file), the base image, the zlib-compressed patch.
pub fn delta_file(envelope: &[u8], base_len: u32, base_sha256: &[u8; 32], patch: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(envelope.len() + BASE_LEN + patch.len());
    f.extend_from_slice(envelope);
    f.extend_from_slice(&base_len.to_le_bytes());
    f.extend_from_slice(base_sha256);
    f.extend_from_slice(patch);
    f
}

/// Why a device turns a release down, for people.
pub fn refusal(code: u8) -> &'static str {
    match code {
        c if c == OtaError::Untrusted as u8 => "not signed by the pinned root key",
        c if c == OtaError::NotOwner as u8 => "not signed by the owner key",
        c if c == OtaError::WrongBoard as u8 => "made for another board or role",
        c if c == OtaError::Downgrade as u8 => "older than this firmware",
        c if c == OtaError::BaseMismatch as u8 => "made for another firmware than this one",
        c if c == OtaError::BadEnvelope as u8 => "unreadable",
        c if c == OtaError::BadImage as u8 => "the update file is corrupted",
        c if c == OtaError::FlashError as u8 => "the update slot can't be written",
        c if c == OtaError::TooLarge as u8 => "larger than this device's update slot",
        c if c == OtaError::Installed as u8 => "an update is already waiting for restart",
        c if c == OtaError::NoRollbackSpace as u8 => "not enough staging space for the rollback plan",
        _ => "refused",
    }
}

/// Feeds a delta file into an update session as it comes, in order: the release's envelope
/// (MANIFEST: with a pinned root it is checked there, before any of the patch), BEGIN with the
/// image the delta applies to, then the patch in DATA chunks of [`FW_PIECE`]. The pieces must come
/// at the offsets [`Loader::feed`] asks for; the session is then complete, for COMMIT.
pub struct Loader {
    len: u32,
    /// The start of the file, until its header is whole.
    head: Vec<u8>,
    header: Option<DeltaHeader>,
    /// The channel the device follows: a dev release is refused on a stable one.
    channel: u8,
}

impl Loader {
    pub fn new(len: u32, channel: u8) -> Self {
        Self { len, head: Vec::new(), header: None, channel }
    }

    pub fn file_len(&self) -> u32 {
        self.len
    }

    /// The header was accepted and the update session has begun taking patch pieces.
    pub fn started(&self) -> bool {
        self.header.is_some()
    }

    /// The release, once the header is in.
    pub fn manifest(&self) -> Option<&Manifest> {
        self.header.as_ref().map(|h| &h.envelope.manifest)
    }

    /// Bytes of the piece wanted at `offset`.
    pub fn want(&self, offset: u32) -> usize {
        (self.len.saturating_sub(offset) as usize).min(FW_PIECE)
    }

    /// The piece at `offset`, [`Loader::want`] bytes of it (`piece` may be longer: datagrams are
    /// padded). The offset of the next piece wanted, or `None` once the session holds the whole
    /// update.
    pub fn feed(&mut self, ota: &mut OtaEndpoint, offset: u32, piece: &[u8]) -> Result<Option<u32>, &'static str> {
        let piece = piece.get(..self.want(offset)).ok_or("a piece came short")?;
        let mut next = offset + piece.len() as u32;
        match &self.header {
            None => {
                self.head.extend_from_slice(piece);
                match DeltaHeader::size(&self.head) {
                    HeaderSize::NotDelta => return Err("not an update file"),
                    HeaderSize::NeedMore(_) => {}
                    HeaderSize::Known(n) if self.head.len() < n => {}
                    HeaderSize::Known(_) => next = self.begin(ota)?,
                }
            }
            Some(h) => {
                let index = (offset as usize).checked_sub(h.patch_offset()).ok_or("a piece out of order")? / FW_PIECE;
                ota.feed_chunk(index as u16, piece).map_err(|e| refusal(e as u8))?;
            }
        }
        if next < self.len {
            return Ok(Some(next));
        }
        let (reply, _) = ota.handle(&[REQ_TYPE_OTA_STATUS, 0, 0], FIRMWARE_VERSION);
        let r = reply.unwrap_or_default();
        if r.len() >= 5 && r[0] == 0 && r[1..3] == r[3..5] { Ok(None) } else { Err("pieces of the update are missing") }
    }

    /// The header is whole: hand the release's envelope to the session and begin it. Returns
    /// where the patch starts.
    fn begin(&mut self, ota: &mut OtaEndpoint) -> Result<u32, &'static str> {
        let h = DeltaHeader::parse(&self.head).ok_or("the update file can't be read")?;
        let (run_len, run_sha) = ota.running().ok_or("can't read this firmware's image")?;
        if (h.base_len, h.base_sha256) != (run_len, run_sha) {
            return Err("made for another firmware than this one");
        }
        if !h.envelope.manifest.fits_channel(self.channel) {
            return Err("a dev release, and this device follows stable");
        }
        let envelope = self.head[..h.envelope_len].to_vec();
        for (i, piece) in envelope.chunks(ENVELOPE_PIECE).enumerate() {
            let mut req = alloc::vec![REQ_TYPE_OTA_MANIFEST];
            req.extend_from_slice(&((i * ENVELOPE_PIECE) as u16).to_le_bytes());
            req.extend_from_slice(&(envelope.len() as u16).to_le_bytes());
            req.push(piece.len() as u8);
            req.extend_from_slice(piece);
            let (reply, _) = ota.handle(&req, FIRMWARE_VERSION);
            let code = reply.and_then(|r| r.first().copied()).unwrap_or(OtaError::BadEnvelope as u8);
            if code != 0 {
                return Err(refusal(code));
            }
        }
        let m = &h.envelope.manifest;
        let patch_len = self.len.checked_sub(h.patch_offset() as u32).ok_or("the update file is cut short")?;
        let mut req = alloc::vec![REQ_TYPE_OTA_BEGIN];
        req.extend_from_slice(&patch_len.to_le_bytes());
        req.extend_from_slice(&m.image_sha256);
        req.extend_from_slice(&(FW_PIECE as u16).to_le_bytes());
        req.push(0b011); // zlib, delta
        req.extend_from_slice(&m.image_len.to_le_bytes());
        req.extend_from_slice(&h.base_len.to_le_bytes());
        req.extend_from_slice(&h.base_sha256);
        let (reply, _) = ota.handle(&req, FIRMWARE_VERSION);
        let code = reply.and_then(|r| r.first().copied()).unwrap_or(OtaError::BadParams as u8);
        if code != 0 {
            return Err(refusal(code));
        }
        let at = h.patch_offset() as u32;
        self.header = Some(h);
        Ok(at)
    }
}

/// Envelope pieces fed to the update session.
const ENVELOPE_PIECE: usize = 128;

/// Base timeout waiting for a LoRa FW reply on fast links.
pub const ANSWER_WAIT_MS: u64 = 8_000;
/// Ceiling for the adaptive first-try wait when a neighbour is duty-cycle throttled.
const MAX_BASE_WAIT_MS: u64 = 30_000;
/// Ceiling for a single retry wait during backoff.
const MAX_RETRY_WAIT_MS: u64 = 60_000;

/// Adapt the base piece-reply wait from an observed round-trip time `rtt_ms`.
pub fn adapt_wait_ms(current: u64, rtt_ms: u64) -> u64 {
    let base = current.max(ANSWER_WAIT_MS);
    let target = rtt_ms.saturating_add(4_000).clamp(ANSWER_WAIT_MS, MAX_BASE_WAIT_MS);
    if target >= base { target } else { (base * 3 / 4).max(target) }
}

/// Wait after sending `attempt` (1-based) of a piece (`piece = true`) or query (`false`):
/// piece retries back off (x1.5 up to 60 s) so a duty-cycle-throttled or busy neighbour can reply.
pub fn retry_wait_ms(base_ms: u64, attempt: u8, piece: bool) -> u64 {
    if !piece {
        return ANSWER_WAIT_MS;
    }
    let mut wait = base_ms.max(ANSWER_WAIT_MS);
    for _ in 1..attempt {
        wait = (wait * 3 / 2).min(MAX_RETRY_WAIT_MS);
    }
    wait
}

/// Tags sent for the current LoRa request, with when each was sent: accepting any of them keeps a
/// late reply (e.g. delayed by the neighbour's TX duty-cycle budget) from being dropped after a
/// retry, and gives its true round-trip time.
#[derive(Clone, Copy, Debug, Default)]
pub struct PendingTags {
    tags: [u32; 6],
    sent: [u64; 6],
    len: u8,
}

impl PendingTags {
    pub fn clear(&mut self) {
        self.len = 0;
    }

    pub fn push(&mut self, tag: u32, now: u64) {
        let n = self.len as usize;
        if n < self.tags.len() {
            self.tags[n] = tag;
            self.sent[n] = now;
            self.len += 1;
        } else {
            self.tags.copy_within(1.., 0);
            self.sent.copy_within(1.., 0);
            let last = self.tags.len() - 1;
            self.tags[last] = tag;
            self.sent[last] = now;
        }
    }

    /// If `tag` matches one of the pending attempts, return its round-trip time at `now`.
    pub fn rtt(&self, tag: u32, now: u64) -> Option<u64> {
        let i = self.tags[..self.len as usize].iter().position(|&t| t == tag)?;
        Some(now.saturating_sub(self.sent[i]))
    }
}

/// A download paused mid-patch whose update session is still open, so it can pick up from
/// `offset` when the same delta file (`file_id`, `len`, `counter`) is offered again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resume {
    pub file_id: u32,
    pub len: u32,
    pub counter: u32,
    pub offset: u32,
    /// [`OtaEndpoint::session_id`] when the session was opened: guards against another OTA
    /// replacing or aborting it while paused.
    pub session: u32,
}

impl Resume {
    pub fn matches(&self, file_id: u32, len: u32, counter: u32, ota_session: Option<u32>) -> bool {
        self.file_id == file_id && self.len == len && self.counter == counter && ota_session == Some(self.session)
    }
}

/// A delta file as it comes from a server, in order, read by a [`Loader`]: what came and was not
/// taken yet, and the last [`Stream::BEHIND`] bytes taken. The loader asks for its pieces in order,
/// except once: the patch starts again at its own offset when the header is in, up to a piece
/// back.
pub struct Stream {
    len: u32,
    /// The file's offset of `data[0]`.
    start: u32,
    data: VecDeque<u8>,
    /// Where what was taken ends.
    taken: u32,
}

impl Stream {
    /// Bytes kept behind what was taken.
    pub const BEHIND: u32 = FW_PIECE as u32;

    /// A file of `len` bytes, none of them here yet.
    pub fn new(len: u32) -> Self {
        Self { len, start: 0, data: VecDeque::new(), taken: 0 }
    }

    pub fn file_len(&self) -> u32 {
        self.len
    }

    /// Where what was taken ends: 0 before the first read.
    pub fn taken(&self) -> u32 {
        self.taken
    }

    /// Bytes held: what came and was not taken, and what is kept behind it.
    pub fn held(&self) -> usize {
        self.data.len()
    }

    /// How much of the file came.
    pub fn received(&self) -> u32 {
        self.start + self.data.len() as u32
    }

    /// The next bytes of the file (past its end: dropped).
    pub fn push(&mut self, bytes: &[u8]) {
        let room = self.len.saturating_sub(self.received()) as usize;
        self.data.extend(&bytes[..bytes.len().min(room)]);
    }

    /// All of `buf` from `offset`, or 0 while those bytes are still on the way; `None` for an
    /// offset before what is kept or past what was taken (the file can't be read there).
    pub fn read(&mut self, offset: u32, buf: &mut [u8]) -> Option<usize> {
        let n = buf.len() as u32;
        if offset < self.start || offset > self.taken {
            return None;
        }
        if offset + n > self.received() {
            return Some(0);
        }
        let at = (offset - self.start) as usize;
        for (i, b) in buf.iter_mut().enumerate() {
            *b = self.data[at + i];
        }
        self.taken = self.taken.max(offset + n);
        let drop = self.taken.saturating_sub(Self::BEHIND).saturating_sub(self.start) as usize;
        self.data.drain(..drop);
        self.start += drop as u32;
        Some(n as usize)
    }

    /// The whole file was taken.
    pub fn done(&self) -> bool {
        self.taken >= self.len
    }
}

/// What a repeater can offer for a query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Offer {
    /// A delta file of `len` bytes for the release `counter`/`version`; `id` names it in FW_GET.
    Ready { len: u32, id: u32, counter: u32, version: String },
    Fetching { retry_secs: u16 },
    NoUpdate,
    Unavailable,
}

/// A store's file is in use while someone has read it this recently (a transfer over LoRa reads a
/// piece every few seconds, and retries a lost one within a minute).
pub const STORE_IDLE_SECS: u64 = 120;

/// Which of a store's slots a new file may go into: a free one, else the one read least recently
/// among those nobody has read for [`STORE_IDLE_SECS`]. `slots` holds, per slot, `None` when it is
/// free, else when its file was last read (or fetched). `None` while every file is in use: the new
/// one waits rather than cut a transfer short.
pub fn pick_slot(slots: &[Option<u64>], now: u64) -> Option<usize> {
    if let Some(free) = slots.iter().position(Option::is_none) {
        return Some(free);
    }
    slots
        .iter()
        .enumerate()
        .filter_map(|(i, used)| used.map(|t| (i, t)))
        .filter(|&(_, t)| now >= t + STORE_IDLE_SECS)
        .min_by_key(|&(_, t)| t)
        .map(|(i, _)| i)
}

/// The updates a repeater hands on, kept by the firmware (fetched from the release server).
pub trait FwStore {
    /// The newest release for `q`'s board and role with a delta from `q`'s image, if the store
    /// holds it; a store that can fetch it starts doing so and answers `Fetching`.
    fn offer(&mut self, q: &FwQuery) -> Offer;
    /// Bytes of file `id` from `offset` into `buf`; `None` if the store holds another file now. A
    /// store that hands the file on as it comes from the server reads all of `buf` or nothing (0)
    /// while those bytes are still on the way.
    fn read(&mut self, id: u32, offset: u32, buf: &mut [u8]) -> Option<usize>;
    /// Someone asked for an update by hand: forget that the server had nothing newer for `q`'s
    /// image (or failed), so the next [`FwStore::offer`] asks it again.
    fn refresh(&mut self, _q: &FwQuery) {}
}

/// A repeater's answer to FW request `kind` with `data` (after the reply path), appended to
/// `reply`; false when there is nothing to answer.
pub fn answer(store: &mut dyn FwStore, kind: u8, data: &[u8], reply: &mut Vec<u8>) -> bool {
    match kind {
        ANON_REQ_TYPE_FW_QUERY => {
            let Some(q) = FwQuery::parse(data) else {
                reply.push(status::BAD_REQUEST);
                return true;
            };
            if q.fresh {
                store.refresh(&q);
            }
            match store.offer(&q) {
                Offer::Ready { counter, .. } if counter <= q.counter => reply.push(status::NONE),
                Offer::Ready { len, .. } if len > q.max_file => {
                    reply.push(status::TOO_LARGE);
                    reply.extend_from_slice(&len.to_le_bytes());
                }
                Offer::Ready { len, id, counter, version } => {
                    reply.push(status::READY);
                    reply.extend_from_slice(&len.to_le_bytes());
                    reply.extend_from_slice(&id.to_le_bytes());
                    reply.extend_from_slice(&counter.to_le_bytes());
                    let v = &version.as_bytes()[..version.len().min(release::VERSION_MAX)];
                    reply.push(v.len() as u8);
                    reply.extend_from_slice(v);
                }
                Offer::Fetching { retry_secs } => {
                    reply.push(status::FETCHING);
                    reply.extend_from_slice(&retry_secs.to_le_bytes());
                }
                Offer::NoUpdate => reply.push(status::NONE),
                Offer::Unavailable => reply.push(status::UNAVAILABLE),
            }
            true
        }
        ANON_REQ_TYPE_FW_GET => {
            let (Some(id), Some(offset), Some(&len)) = (
                data.get(..4).map(|b| u32::from_le_bytes(b.try_into().unwrap())),
                data.get(4..8).map(|b| u32::from_le_bytes(b.try_into().unwrap())),
                data.get(8),
            ) else {
                reply.push(status::BAD_REQUEST);
                return true;
            };
            let mut buf = [0u8; FW_PIECE];
            let want = (len as usize).min(FW_PIECE);
            match store.read(id, offset, &mut buf[..want]) {
                Some(n) => {
                    reply.push(status::READY);
                    reply.extend_from_slice(&offset.to_le_bytes());
                    reply.extend_from_slice(&buf[..n]);
                }
                None => reply.push(status::CHANGED),
            }
            true
        }
        _ => false,
    }
}

/// Whether `envelope` carries a signature by the key whose fingerprint starts with `owner8` (any
/// envelope does for [`FwQuery::NO_OWNER`]). Whether it is valid the device checks.
pub fn signed_by(envelope: &Envelope, owner8: &[u8; 8]) -> bool {
    *owner8 == FwQuery::NO_OWNER || envelope.signatures.iter().any(|s| release::fingerprint(&s.public_key)[..8] == *owner8)
}

/// A store holding one delta file in memory (tests, the companion simulator).
pub struct MemStore {
    pub file: Vec<u8>,
    pub id: u32,
    /// The board, role and base image the file is for.
    pub for_board: u8,
    pub for_role: u8,
    pub header: Option<DeltaHeader>,
}

impl MemStore {
    pub fn new(file: Vec<u8>, id: u32) -> Self {
        let header = DeltaHeader::parse(&file);
        let (for_board, for_role) = header.as_ref().map_or((0, 0), |h| (h.envelope.manifest.board, h.envelope.manifest.role));
        Self { file, id, for_board, for_role, header }
    }
}

impl FwStore for MemStore {
    fn offer(&mut self, q: &FwQuery) -> Offer {
        let Some(h) = &self.header else { return Offer::Unavailable };
        if q.board != self.for_board
            || q.role != self.for_role
            || q.base_len != h.base_len
            || q.base_sha8 != h.base_sha256[..8]
            || !h.envelope.manifest.fits_channel(q.channel)
            || !signed_by(&h.envelope, &q.owner8)
        {
            return Offer::NoUpdate;
        }
        let m = &h.envelope.manifest;
        Offer::Ready { len: self.file.len() as u32, id: self.id, counter: m.counter, version: m.version.clone() }
    }

    fn read(&mut self, id: u32, offset: u32, buf: &mut [u8]) -> Option<usize> {
        if id != self.id {
            return None;
        }
        let from = (offset as usize).min(self.file.len());
        let n = buf.len().min(self.file.len() - from);
        buf[..n].copy_from_slice(&self.file[from..from + n]);
        Some(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::LocalIdentity;
    use crate::release::{Manifest, board, role};

    fn release_envelope(counter: u32, image: &[u8]) -> Vec<u8> {
        let mut sha = [0u8; 32];
        crate::crypto::sha256(&mut sha, &[image]);
        let manifest = Manifest {
            board: board::T_ECHO,
            role: role::COMPANION,
            flags: 0,
            counter,
            image_len: image.len() as u32,
            image_sha256: sha,
            issued: 1_792_900_000,
            version: "0.5.2".into(),
        };
        let mut env = Envelope { manifest, signatures: Vec::new() };
        let root = LocalIdentity::from_seed(&[7; 32]);
        let sig = root.sign(&Envelope::signed_message(&env.manifest));
        env.add_signature(*root.pub_key(), sig);
        env.to_bytes()
    }

    #[test]
    fn a_stream_is_read_in_order_and_a_piece_back() {
        let file: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        let mut s = Stream::new(file.len() as u32);
        let mut buf = [0u8; FW_PIECE];
        assert_eq!(s.read(0, &mut buf), Some(0), "nothing came yet");
        s.push(&file[..400]);
        assert_eq!(s.read(0, &mut buf), Some(FW_PIECE));
        assert_eq!(s.read(156, &mut buf), Some(FW_PIECE));
        assert_eq!(s.read(400, &mut buf), None, "past what was taken");
        // the patch starts where the header ended, inside the piece just taken
        assert_eq!(s.read(200, &mut buf), Some(FW_PIECE));
        assert_eq!(&buf[..], &file[200..356]);
        assert_eq!(s.read(10, &mut buf), None, "more than a piece back");
        assert_eq!(s.read(356, &mut buf), Some(0), "not here yet");
        s.push(&file[400..]);
        s.push(b"past the end");
        assert_eq!(s.received(), 1000);
        let mut at = 356;
        while at < 1000 {
            let n = FW_PIECE.min(1000 - at as usize);
            assert_eq!(s.read(at, &mut buf[..n]), Some(n));
            assert_eq!(&buf[..n], &file[at as usize..at as usize + n]);
            at += n as u32;
        }
        assert!(s.done());
        assert!(s.held() <= FW_PIECE, "only a piece behind is kept");
    }

    #[test]
    fn a_delta_file_names_its_release_and_base() {
        let env = release_envelope(5, b"new image");
        let base_sha = [9u8; 32];
        let file = delta_file(&env, 1234, &base_sha, b"patch bytes");
        match DeltaHeader::size(&file[..20]) {
            HeaderSize::NeedMore(n) => assert!(n > 20),
            _ => panic!("20 bytes can't tell"),
        }
        let HeaderSize::Known(n) = DeltaHeader::size(&file) else { panic!() };
        let h = DeltaHeader::parse(&file).unwrap();
        assert_eq!((n, h.patch_offset()), (env.len() + 36, env.len() + 36));
        assert_eq!((h.base_len, h.base_sha256), (1234, base_sha));
        assert_eq!(&file[h.patch_offset()..], b"patch bytes");
        assert!(matches!(DeltaHeader::size(b"not a release file at all, no"), HeaderSize::NotDelta));
    }

    #[test]
    fn a_store_offers_only_what_fits_the_query() {
        let env = release_envelope(5, b"new image");
        let mut base_sha = [0u8; 32];
        crate::crypto::sha256(&mut base_sha, &[b"old image".as_slice()]);
        let file = delta_file(&env, 9, &base_sha, &[0xAB; 300]);
        let mut store = MemStore::new(file.clone(), 77);
        let q = FwQuery {
            board: board::T_ECHO,
            role: role::COMPANION,
            counter: 4,
            base_len: 9,
            base_sha8: base_sha[..8].try_into().unwrap(),
            channel: release::channel::STABLE,
            fresh: false,
            owner8: FwQuery::NO_OWNER,
            max_file: MAX_LORA_FILE,
        };
        assert_eq!(FwQuery::parse(&q.to_bytes()), Some(q));
        let owned = FwQuery { owner8: [1, 2, 3, 4, 5, 6, 7, 8], ..q };
        assert_eq!(FwQuery::parse(&owned.to_bytes()), Some(owned));
        assert_eq!(FwQuery::parse(&q.to_bytes()[..19]), Some(q), "a query from before owner keys");
        assert_eq!(FwQuery::parse(&q.to_bytes()[..27]), Some(q), "a query from before the largest file");
        let mut padded = q.to_bytes()[..27].to_vec();
        padded.resize(32, 0);
        assert_eq!(FwQuery::parse(&padded), Some(q), "zero padding asks for the ceiling");
        let small = FwQuery { max_file: 60 * 1024, ..q };
        assert_eq!(FwQuery::parse(&small.to_bytes()), Some(small));
        let fresh_dev = FwQuery { channel: release::channel::DEV, fresh: true, ..q };
        assert_eq!(FwQuery::parse(&fresh_dev.to_bytes()), Some(fresh_dev));
        let dev = FwQuery { channel: release::channel::DEV, ..q };
        assert_eq!(FwQuery::parse(&dev.to_bytes()), Some(dev));
        assert_eq!(FwQuery::parse(&q.to_bytes()[..18]), Some(q), "the first version of the query: stable");

        let mut r = Vec::new();
        assert!(answer(&mut store, ANON_REQ_TYPE_FW_QUERY, &q.to_bytes(), &mut r));
        assert_eq!(r[0], status::READY);
        assert_eq!(u32::from_le_bytes(r[1..5].try_into().unwrap()), file.len() as u32);
        assert_eq!(u32::from_le_bytes(r[5..9].try_into().unwrap()), 77);
        assert_eq!(&r[14..], b"0.5.2");

        // the same release is no update; another image or board gets nothing
        // nor does a device whose owner did not sign it
        for q in [FwQuery { counter: 5, ..q }, FwQuery { base_len: 10, ..q }, FwQuery { board: board::XIAO_C6, ..q }, owned] {
            let mut r = Vec::new();
            answer(&mut store, ANON_REQ_TYPE_FW_QUERY, &q.to_bytes(), &mut r);
            assert_eq!(r, [status::NONE]);
        }

        let mut get = |id: u32, offset: u32, len: u8| {
            let mut req = id.to_le_bytes().to_vec();
            req.extend_from_slice(&offset.to_le_bytes());
            req.push(len);
            let mut r = Vec::new();
            answer(&mut store, ANON_REQ_TYPE_FW_GET, &req, &mut r);
            r
        };
        let r = get(77, 100, 200);
        assert_eq!(r[0], status::READY);
        assert_eq!(&r[5..], &file[100..100 + FW_PIECE], "capped at one piece");
        let tail = file.len() as u32 - 10;
        assert_eq!(&get(77, tail, 160)[5..], &file[tail as usize..]);
        assert_eq!(get(78, 0, 16), [status::CHANGED]);
    }

    /// A file being read stays: a new one takes a free slot, else the one idle longest, else waits.
    #[test]
    fn a_file_in_use_is_never_evicted() {
        assert_eq!(pick_slot(&[None, None], 1000), Some(0));
        assert_eq!(pick_slot(&[Some(990), None], 1000), Some(1), "the other slot while one is read");
        assert_eq!(pick_slot(&[Some(990), Some(995)], 1000), None, "both in use: wait");
        let idle = 1000 - STORE_IDLE_SECS;
        assert_eq!(pick_slot(&[Some(990), Some(idle)], 1000), Some(1), "an idle file goes");
        assert_eq!(pick_slot(&[Some(idle), Some(idle - 50)], 1000), Some(1), "the one idle longest");
    }

    /// A delta larger than the asker takes is not offered: it learns the size instead.
    #[test]
    fn a_delta_larger_than_the_asker_takes_is_not_handed_on() {
        let env = release_envelope(5, b"new image");
        let mut base_sha = [0u8; 32];
        crate::crypto::sha256(&mut base_sha, &[b"old image".as_slice()]);
        let file = delta_file(&env, 9, &base_sha, &alloc::vec![0xAB; MAX_LORA_FILE as usize]);
        let mut store = MemStore::new(file.clone(), 77);
        let q = FwQuery {
            board: board::T_ECHO,
            role: role::COMPANION,
            counter: 4,
            base_len: 9,
            base_sha8: base_sha[..8].try_into().unwrap(),
            channel: release::channel::STABLE,
            fresh: false,
            owner8: FwQuery::NO_OWNER,
            max_file: MAX_LORA_FILE,
        };
        let mut r = Vec::new();
        assert!(answer(&mut store, ANON_REQ_TYPE_FW_QUERY, &q.to_bytes(), &mut r));
        assert_eq!(r[0], status::TOO_LARGE);
        assert_eq!(u32::from_le_bytes(r[1..5].try_into().unwrap()), file.len() as u32);
        // nor to older firmware, which doesn't say what it takes
        let mut r = Vec::new();
        answer(&mut store, ANON_REQ_TYPE_FW_QUERY, &q.to_bytes()[..27], &mut r);
        assert_eq!(r[0], status::TOO_LARGE);
        // asked by hand, with room for it: offered
        let mut r = Vec::new();
        answer(&mut store, ANON_REQ_TYPE_FW_QUERY, &FwQuery { max_file: 1024 * 1024, ..q }.to_bytes(), &mut r);
        assert_eq!(r[0], status::READY);

        // a 70 KB delta: fine for a node with room, too large for one that asks for 60 KB at most
        let file = delta_file(&env, 9, &base_sha, &alloc::vec![0xAB; 70 * 1024]);
        let mut store = MemStore::new(file, 77);
        for (max_file, expected) in [(MAX_LORA_FILE, status::READY), (60 * 1024, status::TOO_LARGE)] {
            let mut r = Vec::new();
            answer(&mut store, ANON_REQ_TYPE_FW_QUERY, &FwQuery { max_file, ..q }.to_bytes(), &mut r);
            assert_eq!(r[0], expected, "max_file {max_file}");
        }
    }

    /// The release's deltas (release.yml and promote.yml run tools/release/deltas.sh) and the delta
    /// report of every build warn about deltas over the same limit.
    #[test]
    fn the_release_workflow_knows_the_lora_limit() {
        let deltas = include_str!("../../../tools/release/deltas.sh");
        assert!(deltas.contains(&alloc::format!("lora_max={MAX_LORA_FILE}")), "deltas.sh: lora_max={MAX_LORA_FILE}");
        let report = include_str!("../../../tools/delta-report/delta_report.py");
        assert!(report.contains(&alloc::format!("LORA_MAX = {MAX_LORA_FILE}")), "delta_report.py: LORA_MAX = {MAX_LORA_FILE}");
    }

    #[test]
    fn loader_reports_slot_write_error_instead_of_missing_pieces() {
        struct FailingTarget {
            running: Vec<u8>,
            fail_write: bool,
        }
        impl crate::ota::FirmwareTarget for FailingTarget {
            fn capacity(&self) -> u32 { 64 * 1024 }
            fn erase(&mut self, _offset: u32, _len: u32) -> bool { !self.fail_write }
            fn write(&mut self, _offset: u32, _data: &[u8]) -> bool { !self.fail_write }
            fn read(&mut self, _offset: u32, _buf: &mut [u8]) -> bool { false }
            fn activate(&mut self, _size: u32) -> bool { false }
            fn running_capacity(&self) -> u32 { self.running.len() as u32 }
            fn read_running(&mut self, offset: u32, buf: &mut [u8]) -> bool {
                buf.copy_from_slice(&self.running[offset as usize..offset as usize + buf.len()]);
                true
            }
            fn format(&self) -> crate::ota::ImageFormat {
                crate::ota::ImageFormat::Nrf { chip: crate::ota::NRF_CHIP_NRF52840, load: 0x26000 }
            }
        }

        // Build a minimal valid nRF running image (trailer at end) and a tiny delta file.
        let mut old = alloc::vec![0x11u8; 4096];
        let mut app_sha = [0u8; 32];
        crate::crypto::sha256(&mut app_sha, &[&old]);
        old.extend_from_slice(crate::ota::NRF_TRAILER_MAGIC);
        old.extend_from_slice(&(4096u32).to_le_bytes());
        old.extend_from_slice(&(0x26000u32).to_le_bytes());
        old.extend_from_slice(&crate::ota::NRF_CHIP_NRF52840.to_le_bytes());
        old.extend_from_slice(&[0u8; 12]);
        old.extend_from_slice(&app_sha);
        let mut base_sha = [0u8; 32];
        crate::crypto::sha256(&mut base_sha, &[&old]);

        let env = release_envelope(5, &old);
        let file = delta_file(&env, old.len() as u32, &base_sha, &[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
        let mut ota = OtaEndpoint::new(Vec::new(), Vec::new(), role::COMPANION);
        ota.build.board = board::T_ECHO;
        ota.target = Some(alloc::boxed::Box::new(FailingTarget { running: old, fail_write: true }));

        let mut loader = Loader::new(file.len() as u32, release::channel::STABLE);
        let mut off = 0u32;
        let err = loop {
            let want = loader.want(off);
            match loader.feed(&mut ota, off, &file[off as usize..off as usize + want]) {
                Ok(Some(next)) => off = next,
                Ok(None) => panic!("expected write failure"),
                Err(e) => break e,
            }
        };
        assert_eq!(err, "the update slot can't be written");
    }

    #[test]
    fn pending_tags_tracks_attempts_and_rtts() {
        let mut t = PendingTags::default();
        for i in 1..=8u32 {
            t.push(i * 10, i as u64 * 1000);
        }
        // keeps the newest 6 attempts
        assert_eq!(t.rtt(10, 10_000), None);
        assert_eq!(t.rtt(20, 10_000), None);
        assert_eq!(t.rtt(30, 10_000), Some(7_000));
        assert_eq!(t.rtt(80, 10_000), Some(2_000));
        t.clear();
        assert_eq!(t.rtt(80, 10_000), None);
    }

    #[test]
    fn retry_wait_backs_off_and_adapts_to_slow_links() {
        // query stays at base 8 s
        assert_eq!(retry_wait_ms(20_000, 1, false), ANSWER_WAIT_MS);
        assert_eq!(retry_wait_ms(20_000, 2, false), ANSWER_WAIT_MS);
        // piece backs off x1.5 up to 60 s
        let waits: Vec<u64> = (1..=6).map(|n| retry_wait_ms(ANSWER_WAIT_MS, n, true)).collect();
        assert_eq!(waits, alloc::vec![8_000, 12_000, 18_000, 27_000, 40_500, 60_000]);
        // slow RTT raises base wait immediately; fast RTT decays smoothly back to 8 s
        let slow = adapt_wait_ms(ANSWER_WAIT_MS, 11_000);
        assert_eq!(slow, 15_000);
        assert_eq!(adapt_wait_ms(slow, 11_000), 15_000, "steady under steady slow RTT");
        assert_eq!(adapt_wait_ms(slow, 1_000), 11_250);
        assert_eq!(adapt_wait_ms(11_250, 1_000), 8_437);
        assert_eq!(adapt_wait_ms(8_437, 1_000), ANSWER_WAIT_MS);
    }
}
