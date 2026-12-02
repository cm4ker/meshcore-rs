//! Pulling a firmware update (`fw.auto`, see [`crate::fwshare`]). A companion that pins a root
//! key asks for a delta from the image it runs: on Wi-Fi, the release server (`fw.server`), whose
//! answer comes in pieces as the server sends it, so the update takes no air time; connected to
//! nothing, or with the server out of reach, the repeater it hears best directly, a piece at a
//! time over LoRa. Either way the delta goes into its update slot through the same session an
//! app's update uses, and is installed when its user says so (`fw.auto download`, then
//! `fw install` or a button on the device) or by itself (`fw.auto install`). Where it stands: `fw`
//! and `fw_status` ([`crate::fwstate`]).

use alloc::string::ToString;

use super::*;
use crate::FIRMWARE_VERSION;
#[cfg(feature = "net")]
use crate::fwshare::Offer;
use crate::fwshare::{self, ANSWER_WAIT_MS, FW_PIECE, FwQuery, Loader, PendingTags, Resume, status};
use crate::fwstate::{self, FwState, mode};
use crate::ota::{OtaOutcome, REQ_TYPE_OTA_ABORT, REQ_TYPE_OTA_COMMIT};

/// The first check, a while after boot (the node has heard its neighbours by then), and the next.
const FIRST_CHECK_MS: u64 = 10 * 60_000;
const CHECK_EVERY_MS: u64 = 12 * 3_600_000;
/// After a failure or with no repeater to ask.
const RETRY_LATER_MS: u64 = 3_600_000;
/// Pause before attempting to resume an interrupted LoRa download from where it stopped.
const RESUME_RETRY_MS: u64 = 5 * 60_000;
/// Resume rounds before giving up and discarding partial progress (~2 hours at 5 min each).
const MAX_RESUME_ROUNDS: u8 = 24;
/// While an update over the app link is under way.
const BUSY_RETRY_MS: u64 = 10 * 60_000;
const TRIES: u8 = 6;
/// Between pieces: an update leaves the channel to the others most of the time.
const PIECE_GAP_MS: u64 = 1_200;
/// Repeaters heard directly within this long are asked.
const HEARD_RECENTLY_SECS: u32 = 2 * 86_400;
/// Pieces fed from the store per pass of the main loop: it keeps serving the radio and the app
/// meanwhile.
#[cfg(feature = "net")]
const PIECES_PER_PASS: usize = 8;
/// The store came to hold another file while this one loaded: asked again after this long.
#[cfg(feature = "net")]
const STORE_CHANGED_MS: u64 = 60_000;
/// The next bytes of the file are still on their way from the server: looked for again after this.
#[cfg(feature = "net")]
const BYTES_WAIT_MS: u64 = 20;

#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(not(feature = "net"), allow(dead_code))]
enum Step {
    Sleep,
    /// From the store, the piece at `offset` of its file `id` next.
    Load { id: u32, offset: u32 },
    /// Over LoRa: waiting for the repeater's answer to a query, or to the request for a piece.
    Query,
    Get { offset: u32 },
    Ready,
}

/// A check asked for by hand: `fw check` follows the mode once it has the update, `fw update`
/// installs it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hand {
    Check,
    Update,
}

pub struct FwPull {
    pub state: FwState,
    step: Step,
    /// When the step is due: the end of a sleep, or the deadline of an answer.
    at: u64,
    tags: PendingTags,
    wait_ms: u64,
    tries: u8,
    repeater: [u8; PUB_KEY_SIZE],
    file_id: u32,
    release: fwstate::Release,
    /// The update session being fed, while the file comes.
    loader: Option<Loader>,
    /// Open OTA session we can resume if a LoRa pull is interrupted mid-patch.
    resume: Option<Resume>,
    /// Generation of the OTA session this pull opened: kept after `resume` is cleared on Ready so
    /// a failed commit aborts its own session, and never one another update took over.
    owned: Option<u32>,
    resume_rounds: u8,
    by_hand: Option<Hand>,
    /// The next query was asked for by hand: the repeater should not answer from what it knew.
    fresh: bool,
    /// The store said the server can't be reached: that is why a repeater is asked.
    server_down: bool,
}

impl Default for FwPull {
    fn default() -> Self {
        Self {
            state: FwState::Waiting { at: 0 },
            step: Step::Sleep,
            at: FIRST_CHECK_MS,
            tags: PendingTags::default(),
            wait_ms: ANSWER_WAIT_MS,
            tries: 0,
            repeater: [0; PUB_KEY_SIZE],
            file_id: 0,
            release: fwstate::Release::default(),
            loader: None,
            resume: None,
            owned: None,
            resume_rounds: 0,
            by_hand: None,
            fresh: false,
            server_down: false,
        }
    }
}

/// Why an update setting or action was refused: a value it does not take, or not now.
pub(super) enum FwError {
    Value(String),
    State(String),
}

impl FwError {
    /// As a custom variable's error.
    pub(super) fn code(&self) -> u8 {
        match self {
            Self::Value(_) => ERR_CODE_ILLEGAL_ARG,
            Self::State(_) => ERR_CODE_BAD_STATE,
        }
    }

    pub(super) fn text(&self) -> &str {
        match self {
            Self::Value(t) | Self::State(t) => t,
        }
    }
}

impl Companion {
    /// Why the node can't check for updates now, if it can't: what a repeater hands on is only
    /// trusted for its signature, so a root key must be pinned, and an update needs a slot.
    pub(super) fn fw_blocked(&self) -> Option<FwState> {
        if self.ota.roots.is_empty() {
            Some(FwState::NoRoot)
        } else if self.ota.target.is_none() {
            Some(FwState::NoSlot)
        } else if self.prefs.fw_mode == mode::OFF && self.fwpull.by_hand.is_none() {
            Some(FwState::Off)
        } else {
            None
        }
    }

    /// When [`Self::fw_pull_loop`] is next due.
    pub(super) fn fw_pull_timer(&self) -> Option<u64> {
        (self.fw_blocked().is_none() && self.fwpull.step != Step::Ready && self.fwpull.at < u64::MAX).then_some(self.fwpull.at)
    }

    pub(super) fn fw_pull_loop(&mut self, ctx: &mut MeshCtx) {
        if let Some(blocked) = self.fw_blocked() {
            // A manual check with automatic updates off still leaves its image for `fw install`.
            if blocked == FwState::Off && self.fwpull.step == Step::Ready {
                return;
            }
            if !matches!(self.fwpull.step, Step::Sleep | Step::Ready) || self.fw_owns_ota_session() {
                self.fw_pull_reset();
            }
            return;
        }
        if ctx.now < self.fwpull.at {
            return;
        }
        match self.fwpull.step {
            Step::Sleep => self.fw_check(ctx),
            #[cfg(feature = "net")]
            Step::Load { id, offset } => self.fw_load(ctx, id, offset),
            #[cfg(not(feature = "net"))]
            Step::Load { .. } => {}
            Step::Query | Step::Get { .. } if self.fwpull.tries >= TRIES => {
                let name = self.fw_repeater_name();
                self.fw_pull_pause(ctx, alloc::format!("no answer from {name}"));
            }
            Step::Query => self.fw_query(ctx),
            Step::Get { offset } => self.fw_get(ctx, offset),
            Step::Ready => {}
        }
    }

    /// Where the update stands (the trial after an update aside, see [`Self::fw_line`]).
    pub fn fw_state(&self) -> FwState {
        match (self.fw_blocked(), &self.fwpull.state) {
            (Some(s @ (FwState::NoRoot | FwState::NoSlot)), _) => s,
            // off, and nothing asked by hand yet: what was last found stays in view otherwise
            (Some(FwState::Off), FwState::Waiting { .. }) => FwState::Off,
            (_, s) => s.clone(),
        }
    }

    /// The second line of `fw`, and `fw_status`.
    pub fn fw_line(&self, now: u64) -> String {
        if let Some(until) = self.board.fw_trial_until.filter(|&t| t > now) {
            return fwstate::trial_line((until - now) / 1000, &self.board.fw_prev);
        }
        self.fw_state().line()
    }

    /// `fw`: the release that runs, the channel and mode, and where its update stands; on Wi-Fi,
    /// what the release server last said.
    pub fn fw_reply(&self, now: u64) -> String {
        #[cfg_attr(not(feature = "net"), allow(unused_mut))]
        let mut s = alloc::format!(
            "{}\n{}",
            fwstate::head(&self.board.build_date, self.prefs.fw_channel, self.prefs.fw_mode),
            self.fw_line(now)
        );
        #[cfg(feature = "net")]
        if self.fw_store.is_some() && !self.board.fw_store.is_empty() {
            s.push('\n');
            s.push_str(&self.board.fw_store);
        }
        s
    }

    /// Check now (`fw check`, `fw update`, the device's button): the reply says whom it asks. An
    /// update already downloaded is installed at once by `fw update`.
    pub fn fw_check_now(&mut self, ctx: &MeshCtx, update: bool) -> Result<String, String> {
        if let Some(s @ (FwState::NoRoot | FwState::NoSlot)) = self.fw_blocked() {
            return Err(s.line());
        }
        match self.fwpull.step {
            Step::Ready if update => return self.fw_install(),
            Step::Ready => return Ok(self.fw_line(ctx.now)),
            Step::Sleep => {}
            _ => {
                if update {
                    self.fwpull.by_hand = Some(Hand::Update);
                }
                return Ok(self.fw_line(ctx.now));
            }
        }
        self.fwpull.by_hand = Some(if update { Hand::Update } else { Hand::Check });
        self.fwpull.at = ctx.now;
        self.fwpull.resume_rounds = 0;
        self.fwpull.fresh = true; // asked by hand
        #[cfg(feature = "net")]
        let whom = if self.fw_from_store() {
            // not what the store last heard from the server
            if let Some(q) = self.fw_own_query()
                && let Some(store) = self.fw_store.as_deref_mut()
            {
                store.refresh(&q);
            }
            self.prefs.fw_server.clone()
        } else {
            match self.fw_repeater(ctx) {
                Some(idx) => self.contacts[idx].name_lossy(),
                None => "the repeaters heard".into(),
            }
        };
        #[cfg(not(feature = "net"))]
        let whom = match self.fw_repeater(ctx) {
            Some(idx) => self.contacts[idx].name_lossy(),
            None => "the repeaters heard".into(),
        };
        Ok(match update {
            true => alloc::format!("asking {whom}; if there is an update the device installs it and restarts"),
            false => alloc::format!("asking {whom}, see fw"),
        })
    }

    /// Install the downloaded update: the device restarts into it.
    pub fn fw_install(&mut self) -> Result<String, String> {
        if self.fwpull.step != Step::Ready {
            return Err(match &self.fwpull.state {
                FwState::Downloading { .. } | FwState::Paused { .. } => {
                    alloc::format!("not downloaded yet: {}", self.fwpull.state.line())
                }
                _ => "nothing downloaded: fw check first".into(),
            });
        }
        if !self.fw_owns_ota_session() {
            let why = String::from("another update took over the OTA session");
            self.fw_pull_stop(why.clone());
            return Err(why);
        }
        let release = self.fwpull.release.clone();
        let (reply, outcome) = self.ota.handle(&[REQ_TYPE_OTA_COMMIT], FIRMWARE_VERSION);
        let why = match outcome {
            OtaOutcome::Committed => {
                self.effects.reboot = true;
                self.fwpull.owned = None;
                self.fwpull.state = FwState::Installing { release: release.clone() };
                return Ok(alloc::format!("installing {release}: restarting"));
            }
            OtaOutcome::CommitFailed(line) => line,
            OtaOutcome::None => fwshare::refusal(reply.and_then(|r| r.first().copied()).unwrap_or(0)).to_string(),
        };
        self.fw_pull_stop(why.clone());
        Err(why)
    }

    /// `fw rollback`: the firmware in the other slot, after a restart.
    pub fn fw_rollback(&mut self) -> Result<String, String> {
        if !self.board.fw_rollback {
            return Err("no previous firmware on this device".into());
        }
        self.effects.fw_rollback = true;
        Ok(match self.board.fw_prev.as_str() {
            "" => "back to the previous firmware: restarting".into(),
            prev => alloc::format!("back to {prev}: restarting"),
        })
    }

    /// Switched on: check now rather than at the next due time.
    pub(super) fn fw_check_soon(&mut self, ctx: &MeshCtx) {
        if self.fwpull.step == Step::Sleep {
            self.fwpull.at = ctx.now;
        }
    }

    /// Whether the currently open `self.ota` session belongs to this pull.
    fn fw_owns_ota_session(&self) -> bool {
        self.fwpull.owned.is_some_and(|s| self.ota.session_id() == Some(s))
    }

    /// Remember the open OTA session and next file offset so an interruption can resume from it.
    fn fw_record_resume(&mut self, offset: u32) {
        if let Some(len) = self.fwpull.loader.as_ref().filter(|l| l.started()).map(Loader::file_len)
            && let Some(session) = self.ota.session_id()
            && self.fwpull.owned.is_none_or(|owned| owned == session)
        {
            let p = &mut self.fwpull;
            p.owned = Some(session);
            p.resume = Some(Resume {
                file_id: p.file_id,
                len,
                counter: p.release.counter,
                offset,
                session,
            });
        }
    }

    fn fw_pull_reset(&mut self) {
        // a download given up leaves the update slot free (on some boards it is borrowed)
        if self.fw_owns_ota_session() {
            self.ota.handle(&[REQ_TYPE_OTA_ABORT], FIRMWARE_VERSION);
        }
        let state = core::mem::replace(&mut self.fwpull.state, FwState::Off);
        self.fwpull = FwPull { state, at: 0, ..FwPull::default() };
    }

    fn fw_sleep(&mut self, ctx: &MeshCtx, ms: u64, state: FwState) {
        self.fw_pull_reset();
        self.fwpull.state = state;
        self.fwpull.at = ctx.now + ms;
    }

    /// When a check `ms` from now happens, by the wall clock; 0 if the node does not check by itself.
    fn fw_next_check(&self, ctx: &MeshCtx, ms: u64) -> u32 {
        if self.prefs.fw_mode == mode::OFF { 0 } else { fwstate::wall(ctx.current_time(), ctx.now, ctx.now + ms) }
    }

    fn fw_pull_fail(&mut self, ctx: &MeshCtx, why: String) {
        let retry = self.fw_next_check(ctx, RETRY_LATER_MS);
        self.fw_sleep(ctx, RETRY_LATER_MS, FwState::Failed { why, retry });
    }

    /// Keep an open mid-patch session and retry sooner to resume; falls back to [`Self::fw_pull_fail`]
    /// if nothing can be resumed, the target borrows companion storage, or resume rounds are exhausted.
    fn fw_pull_pause(&mut self, ctx: &MeshCtx, why: String) {
        let Some(r) = self.fwpull.resume.filter(|_| {
            self.fw_owns_ota_session()
                && self.fwpull.loader.is_some()
                && !self.ota.borrows_storage()
                && self.fwpull.resume_rounds < MAX_RESUME_ROUNDS
        }) else {
            return self.fw_pull_fail(ctx, why);
        };
        self.fwpull.resume_rounds += 1;
        let retry = if self.prefs.fw_mode != mode::OFF || self.fwpull.by_hand.is_some() {
            fwstate::wall(ctx.current_time(), ctx.now, ctx.now + RESUME_RETRY_MS)
        } else {
            0
        };
        let p = &mut self.fwpull;
        p.step = Step::Sleep;
        p.tags.clear();
        p.tries = 0;
        p.at = ctx.now.saturating_add(RESUME_RETRY_MS);
        p.state = FwState::Paused { release: p.release.clone(), why, done: r.offset, total: r.len, retry };
    }

    /// The update itself failed: stop retrying automatically and wait for a manual `fw check`/`fw update`.
    fn fw_pull_stop(&mut self, why: String) {
        self.fw_pull_reset();
        self.fwpull.state = FwState::Failed { why, retry: 0 };
        self.fwpull.at = u64::MAX;
    }

    /// The update's delta is larger than this node takes over LoRa: until the next check (a later
    /// release may have a small delta from this image), it goes in over USB or BLE. One over the
    /// ceiling only comes with `fw update`.
    fn fw_too_large(&mut self, ctx: &MeshCtx, len: u32) {
        let (kb, room) = (len.div_ceil(1024), self.ota.delta_room());
        let why = if len > room {
            alloc::format!("the update is {kb} KB, more than this node takes over LoRa ({} KB): install it over USB or BLE", room / 1024)
        } else if self.fwpull.by_hand != Some(Hand::Update) {
            let max = fwshare::MAX_LORA_FILE / 1024;
            alloc::format!("the update is {kb} KB, over the {max} KB a node takes over LoRa by itself: fw update takes it")
        } else {
            // asked by hand: the repeater runs firmware that hands on no more than the ceiling
            let name = self.fw_repeater_name();
            alloc::format!("the update is {kb} KB, more than {name} hands on over LoRa: install it over USB or BLE")
        };
        let retry = self.fw_next_check(ctx, CHECK_EVERY_MS);
        self.fw_sleep(ctx, CHECK_EVERY_MS, FwState::Failed { why, retry });
    }

    /// The largest update this node takes over LoRa: what its slot holds, by itself at most the
    /// ceiling (`fw update` takes more, and holds the channel longer).
    fn fw_max_file(&mut self) -> u32 {
        let room = self.ota.delta_room();
        if self.fwpull.by_hand == Some(Hand::Update) { room } else { room.min(fwshare::MAX_LORA_FILE) }
    }

    /// The release server is asked first: the node has a store, and `fw.source` names no repeater.
    #[cfg(feature = "net")]
    fn fw_from_store(&self) -> bool {
        self.prefs.fw_source.is_empty() && self.fw_store.is_some()
    }

    /// What this node asks for: an update from the image it runs.
    fn fw_own_query(&mut self) -> Option<FwQuery> {
        let (base_len, base_sha) = self.ota.running()?;
        Some(FwQuery {
            board: self.ota.build.board,
            role: self.ota.build.role,
            counter: self.ota.build.counter,
            base_len,
            base_sha8: base_sha[..8].try_into().unwrap(),
            channel: self.prefs.fw_channel,
            fresh: false,
            owner8: FwQuery::owner_of(&self.ota.owners),
            max_file: self.fw_max_file(),
        })
    }

    /// The release `counter` was rolled back on this node before: only a check by hand takes it.
    fn fw_skipped(&self, counter: u32) -> bool {
        counter == self.board.fw_skip && self.fwpull.by_hand.is_none()
    }

    /// A check: the release server through the store while the node is on Wi-Fi, else a
    /// repeater over LoRa.
    fn fw_check(&mut self, ctx: &mut MeshCtx) {
        if self.ota.busy() && !self.fw_owns_ota_session() {
            // an update over the app link is under way
            self.fwpull.loader = None;
            self.fwpull.resume = None;
            self.fwpull.owned = None;
            self.fwpull.at = ctx.now + BUSY_RETRY_MS;
            return;
        }
        self.fwpull.tries = 0;
        self.fwpull.tags.clear();
        self.fwpull.server_down = false;
        #[cfg(feature = "net")]
        if self.fw_from_store() {
            let Some(q) = self.fw_own_query() else {
                return self.fw_pull_fail(ctx, "can't read this firmware's image".into());
            };
            let Some(store) = self.fw_store.as_deref_mut() else { return };
            let offer = store.offer(&q);
            let server = self.prefs.fw_server.clone();
            match offer {
                Offer::Ready { counter, version, .. } if counter > q.counter && self.fw_skipped(counter) => {
                    let release = fwstate::Release::new(&version, counter);
                    return self.fw_sleep(ctx, CHECK_EVERY_MS, FwState::Skipped { release });
                }
                Offer::Ready { len, id, counter, version } if counter > q.counter => {
                    // the companion's HTTP stream starts from byte 0: replace any paused LoRa session
                    if self.fw_owns_ota_session() {
                        self.ota.handle(&[REQ_TYPE_OTA_ABORT], FIRMWARE_VERSION);
                    }
                    let release = fwstate::Release::new(&version, counter);
                    let p = &mut self.fwpull;
                    p.resume = None;
                    p.owned = None;
                    p.resume_rounds = 0;
                    p.file_id = id;
                    p.step = Step::Load { id, offset: 0 };
                    p.loader = Some(Loader::new(len, self.prefs.fw_channel));
                    p.state = FwState::Downloading { release: release.clone(), from: server, done: 0, total: len };
                    p.release = release;
                    p.at = ctx.now;
                    return;
                }
                Offer::Fetching { retry_secs } => {
                    self.fwpull.state = FwState::Asking { whom: server };
                    self.fwpull.at = ctx.now + retry_secs as u64 * 1000;
                    return;
                }
                Offer::Ready { .. } | Offer::NoUpdate => {
                    let at = ctx.current_time();
                    return self.fw_sleep(ctx, CHECK_EVERY_MS, FwState::UpToDate { whom: server, at });
                }
                // no link to the server now: a repeater nearby may have one
                Offer::Unavailable => self.fwpull.server_down = true,
            }
        }
        self.fw_query(ctx);
    }

    /// Pieces of the store's file `id` from `offset`, fed to the update session a few per pass, as
    /// they come from the server.
    #[cfg(feature = "net")]
    fn fw_load(&mut self, ctx: &mut MeshCtx, id: u32, mut offset: u32) {
        if self.ota.session_id() != self.fwpull.owned {
            return self.fw_pull_stop("another update took over the OTA session".into());
        }
        let mut buf = [0u8; FW_PIECE];
        let mut wait = 0;
        for _ in 0..PIECES_PER_PASS {
            let (Some(store), Some(loader)) = (self.fw_store.as_deref_mut(), self.fwpull.loader.as_mut()) else {
                return self.fw_pull_fail(ctx, "no update file".into());
            };
            let want = loader.want(offset);
            let Some(n) = store.read(id, offset, &mut buf[..want]) else {
                // the store holds another file now: asked again, the way it was asked
                let (by_hand, whom) = (self.fwpull.by_hand, self.prefs.fw_server.clone());
                self.fw_sleep(ctx, STORE_CHANGED_MS, FwState::Asking { whom });
                self.fwpull.by_hand = by_hand;
                return;
            };
            if n < want {
                wait = BYTES_WAIT_MS; // still on the way
                break;
            }
            match loader.feed(&mut self.ota, offset, &buf[..n]) {
                Ok(Some(next)) => {
                    offset = next;
                    self.fw_record_resume(offset);
                }
                Ok(None) => {
                    // the session may have opened and completed within this pass
                    self.fw_record_resume(offset);
                    return self.fw_loaded();
                }
                Err(why) => {
                    self.fw_record_resume(offset);
                    return self.fw_pull_stop(why.into());
                }
            }
        }
        self.fwpull.step = Step::Load { id, offset };
        self.fwpull.at = ctx.now + wait;
        if let FwState::Downloading { done, .. } = &mut self.fwpull.state {
            *done = offset;
        }
    }

    /// The repeater to ask: the one set (`fw.source`), else the best heard directly lately.
    fn fw_repeater(&self, ctx: &MeshCtx) -> Option<usize> {
        if !self.prefs.fw_source.is_empty() {
            return self.lookup_contact(&self.prefs.fw_source);
        }
        let now = ctx.current_time();
        self.heard
            .iter()
            .filter(|h| h.adv_type == ADV_TYPE_REPEATER && h.hops == 0 && now.saturating_sub(h.heard) < HEARD_RECENTLY_SECS)
            .filter_map(|h| Some((h.snr, self.lookup_contact(&h.key_prefix)?)))
            .max_by_key(|&(snr, _)| snr)
            .map(|(_, idx)| idx)
    }

    /// The repeater asked, for people.
    fn fw_repeater_name(&self) -> String {
        match self.lookup_contact(&self.fwpull.repeater) {
            Some(idx) => self.contacts[idx].name_lossy(),
            None => "the repeater".into(),
        }
    }

    /// Send FW request `kind` to the repeater, zero-hop (it is a neighbour), its answer due back
    /// the same way.
    fn fw_send(&mut self, ctx: &mut MeshCtx, kind: u8, payload: &[u8], piece: bool) -> bool {
        let Some(idx) = self.lookup_contact(&self.fwpull.repeater) else {
            return false;
        };
        let tag = ctx.current_time_unique();
        let mut data = tag.to_le_bytes().to_vec();
        data.extend_from_slice(&[kind, 0]); // the reply path: none, zero-hop
        data.extend_from_slice(payload);
        let secret = self.secret_of(ctx, idx);
        let id = self.contacts[idx].id;
        let Some(pkt) = ctx.create_anon_datagram(&id, &secret, &data) else {
            return false;
        };
        ctx.send_zero_hop(pkt, 0);
        self.fwpull.tags.push(tag, ctx.now);
        self.fwpull.tries += 1;
        self.fwpull.at = ctx.now + fwshare::retry_wait_ms(self.fwpull.wait_ms, self.fwpull.tries, piece);
        true
    }

    fn fw_query(&mut self, ctx: &mut MeshCtx) {
        if self.fwpull.tries == 0 {
            let Some(idx) = self.fw_repeater(ctx) else {
                #[cfg(feature = "net")]
                let server = match self.fwpull.server_down {
                    true => alloc::format!("{} not reachable, ", self.prefs.fw_server),
                    false => String::new(),
                };
                #[cfg(not(feature = "net"))]
                let server = "";
                let why = match self.prefs.fw_source.is_empty() {
                    true => alloc::format!("{server}no repeater heard directly; one with fw.serve on is needed"),
                    false => alloc::format!("{} is not a contact", crate::util::to_hex(&self.prefs.fw_source)),
                };
                return self.fw_pull_pause(ctx, why);
            };
            self.fwpull.repeater = self.contacts[idx].id.pub_key;
        }
        let Some(mut q) = self.fw_own_query() else {
            return self.fw_pull_fail(ctx, "can't read this firmware's image".into());
        };
        q.fresh = core::mem::take(&mut self.fwpull.fresh);
        self.fwpull.step = Step::Query;
        if !matches!(self.fwpull.state, FwState::Fetching { .. }) {
            self.fwpull.state = FwState::Asking { whom: self.fw_repeater_name() };
        }
        if !self.fw_send(ctx, fwshare::ANON_REQ_TYPE_FW_QUERY, &q.to_bytes(), false) {
            self.fw_pull_pause(ctx, "the repeater is not a contact".into());
        }
    }

    fn fw_get(&mut self, ctx: &mut MeshCtx, offset: u32) {
        self.fwpull.step = Step::Get { offset };
        let len = self.fwpull.loader.as_ref().map_or(FW_PIECE, |l| l.want(offset)) as u8;
        let mut req = self.fwpull.file_id.to_le_bytes().to_vec();
        req.extend_from_slice(&offset.to_le_bytes());
        req.push(len);
        if !self.fw_send(ctx, fwshare::ANON_REQ_TYPE_FW_GET, &req, true) {
            self.fw_pull_pause(ctx, "the repeater is not a contact".into());
        }
    }

    /// An answer from contact `idx`; false if it is not one this node waits for.
    pub(super) fn fw_pull_answer(&mut self, ctx: &mut MeshCtx, idx: usize, data: &[u8]) -> bool {
        let waiting = matches!(self.fwpull.step, Step::Query | Step::Get { .. });
        if !waiting || data.len() < 5 {
            return false;
        }
        if self.contacts[idx].id.pub_key != self.fwpull.repeater {
            return false;
        }
        let Some(rtt) = self.fwpull.tags.rtt(read_u32(data, 0), ctx.now) else {
            return false;
        };
        self.fwpull.tags.clear();
        self.fwpull.tries = 0;
        let body = &data[5..];
        let name = self.contacts[idx].name_lossy();
        match (self.fwpull.step, data[4]) {
            // a repeater from before the limit offers it anyway: not loaded either
            (Step::Query, status::TOO_LARGE) if body.len() >= 4 => self.fw_too_large(ctx, read_u32(body, 0)),
            (Step::Query, status::READY) if body.len() >= 13 && read_u32(body, 0) > self.fw_max_file() => {
                self.fw_too_large(ctx, read_u32(body, 0))
            }
            (Step::Query, status::READY) if body.len() >= 13 => {
                let len = read_u32(body, 0);
                let id = read_u32(body, 4);
                let counter = read_u32(body, 8);
                let vlen = (body[12] as usize).min(body.len() - 13);
                let release = fwstate::Release::new(&String::from_utf8_lossy(&body[13..13 + vlen]), counter);
                if self.fw_skipped(counter) {
                    self.fw_sleep(ctx, CHECK_EVERY_MS, FwState::Skipped { release });
                    return true;
                }
                let offset = match self.fwpull.resume {
                    Some(r) if r.matches(id, len, counter, self.ota.session_id()) && self.fwpull.loader.is_some() => r.offset,
                    _ => {
                        if self.fw_owns_ota_session() {
                            self.ota.handle(&[REQ_TYPE_OTA_ABORT], FIRMWARE_VERSION);
                        }
                        self.fwpull.resume = None;
                        self.fwpull.owned = None;
                        self.fwpull.resume_rounds = 0;
                        self.fwpull.loader = Some(Loader::new(len, self.prefs.fw_channel));
                        0
                    }
                };
                self.fwpull.file_id = id;
                self.fwpull.state = FwState::Downloading { release: release.clone(), from: name, done: offset, total: len };
                self.fwpull.release = release;
                self.fw_get(ctx, offset);
            }
            (Step::Query, status::FETCHING) => {
                let secs = body.get(..2).map_or(60, |b| u16::from_le_bytes([b[0], b[1]])).clamp(10, 900);
                self.fwpull.step = Step::Sleep;
                self.fwpull.state = FwState::Fetching { whom: name };
                self.fwpull.at = ctx.now + secs as u64 * 1000;
            }
            (Step::Query, status::NONE) => {
                let at = ctx.current_time();
                self.fw_sleep(ctx, CHECK_EVERY_MS, FwState::UpToDate { whom: name, at })
            }
            (Step::Query, _) => self.fw_pull_pause(ctx, alloc::format!("{name} has no updates now")),
            (Step::Get { offset }, status::READY) if read_u32(body, 0) == offset && body.len() > 4 => {
                self.fwpull.wait_ms = fwshare::adapt_wait_ms(self.fwpull.wait_ms, rtt);
                self.fwpull.resume_rounds = 0;
                if let Err(why) = self.fw_piece(ctx, offset, &body[4..]) {
                    self.fw_record_resume(offset);
                    self.fw_pull_stop(why.into());
                }
            }
            (Step::Get { .. }, status::CHANGED) => {
                // the repeater holds another file now (or restarted): ask again, keeping any open
                // session so we resume if it offers the same delta again
                if !self.fw_owns_ota_session() {
                    self.fwpull.loader = None;
                    self.fwpull.resume = None;
                    self.fwpull.owned = None;
                }
                self.fwpull.step = Step::Query;
                self.fw_query(ctx);
            }
            (Step::Get { .. }, _) => self.fw_pull_pause(ctx, alloc::format!("{name} could not send the update")),
            _ => {}
        }
        true
    }

    /// A piece of the file at `offset`, fed to the update session; the next one is asked for after
    /// a pause, or the update is ready.
    fn fw_piece(&mut self, ctx: &mut MeshCtx, offset: u32, piece: &[u8]) -> Result<(), &'static str> {
        if self.ota.session_id() != self.fwpull.owned {
            return Err("another update took over the OTA session");
        }
        let Some(loader) = self.fwpull.loader.as_mut() else {
            return Err("no update file");
        };
        if piece.len() < loader.want(offset) {
            self.fwpull.at = ctx.now + PIECE_GAP_MS; // cut short: ask for it again
            return Ok(());
        }
        let next = loader.feed(&mut self.ota, offset, piece)?;
        let len = loader.file_len();
        if let FwState::Downloading { done, .. } = &mut self.fwpull.state {
            *done = next.unwrap_or(len);
        }
        match next {
            Some(next) => {
                self.fwpull.step = Step::Get { offset: next };
                self.fwpull.at = ctx.now + PIECE_GAP_MS;
                self.fw_record_resume(next);
            }
            None => {
                // the session may have opened and completed within this pass
                self.fw_record_resume(offset);
                self.fw_loaded()
            }
        }
        Ok(())
    }

    /// The whole patch is in the session: wait for the word to install (or install now).
    fn fw_loaded(&mut self) {
        let len = self.fwpull.loader.as_ref().map_or(0, |l| l.file_len());
        let install = self.prefs.fw_mode == mode::INSTALL || self.fwpull.by_hand == Some(Hand::Update);
        self.fwpull.step = Step::Ready;
        // the session stays open for COMMIT, so its generation is kept here: only `resume` (the
        // offset to pick up from) is done with
        self.fwpull.resume = None;
        self.fwpull.resume_rounds = 0;
        self.fwpull.tags.clear();
        self.fwpull.wait_ms = ANSWER_WAIT_MS;
        self.fwpull.by_hand = None;
        self.fwpull.state = FwState::Ready { release: self.fwpull.release.clone(), len };
        if install {
            let _ = self.fw_install();
        }
    }
}
