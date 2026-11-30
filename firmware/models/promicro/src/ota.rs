//! Firmware updates (an admin's requests over LoRa, a neighbour's delta for `fw.auto`, the BLE
//! window, the companion's app link), as on the other boards, applied in place: the boards have
//! their internal flash only, and an app slot beside a staging area as large would cap the app at
//! 340 KiB. A delta comes into the staging area as a plan (`meshcore_inplace`, which the protocol
//! core makes as it comes: `FirmwareTarget::in_place_shift`). Once the image it makes has checked
//! out, the plan is checked against the running firmware once more, and turned around into the
//! plan back to it, which is checked too and stays beside it. At the next reset the installer
//! (`installer/`, kept by this firmware at [`INSTALLER`]) moves the running firmware up by
//! [`SHIFT`] and writes the new one over it, a page at a time; a power loss only makes it go on at
//! the next boot. A whole image does not fit: it goes on as UF2 over USB.
//!
//! The update then runs on trial: after [`MAX_TRIAL_BOOTS`] boots that never ran long enough to be
//! kept, the plan back goes on the same way, as with `fw rollback`. It stays until the next update
//! comes into the staging area (on the companion, until its data comes back there after the
//! trial). The firmware rolled back from is not installed by itself again, as on the ESP32 boards.
//!
//! The Pro Micro took its updates by swapping them with the app before ([`IN_PLACE_AFTER_SWAP`]):
//! its app slot ended at 0x7B000, where the staging area began. The update to the first firmware
//! with updates in place came that way, and the one it replaced waits whole in that staging area,
//! until an update or the companion's data comes over it: going back to it is a swap again, which
//! the Pro Micro's installer still does (`installer/src/lib.rs`).
//!
//! Images are the app's flash contents followed by a trailer (`meshcore::ota::ImageFormat::Nrf`,
//! written by `tools/uf2/elf2uf2.py`), which is flashed with the app: the running firmware finds
//! its own image by it, the base of delta updates.
//!
//! Pro Micro and T114 layout (memory.x): the app 0x26000..0x8F000; the staging area 0x8F000..0xD6000, the plan from
//! its start, the plan back from the page after it; the companion keeps its data there and lends
//! it to its updates (to 0xD1000, `crate::COMPANION_REGION`); then the sensors' blob, the app's
//! first page while the installer works, the install request, the node's data, the installer.
//! The T096 keeps the same companion partition as its USB-only build; see ota_layout.rs.

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_nrf::pac;
use embedded_storage::nor_flash::NorFlash;
use meshcore::ota::{FirmwareTarget, ImageFormat, NRF_CHIP_NRF52840, NRF_TRAILER_LEN, NRF_TRAILER_MAGIC, OtaError};
use meshcore_fw_core::storage::{Blob, SharedStore, Store};
use meshcore_inplace::{Header, PAGE, Rebuilt, make_page, request_words};
use sha2::{Digest, Sha256};

use crate::flash::Flash;

// These addresses are also compiled into the installer.
pub use crate::ota_layout::{APP_END, APP_START, INSTALLER, RECORD, SAVED_FIRST, SHIFT};
use crate::ota_layout::{INSTALLER_END, STAGING, STAGING_END};

#[cfg(not(any(feature = "t096", feature = "mesh-pocket")))]
pub use crate::{COMPANION_ASIDE, COMPANION_REGION};
#[cfg(any(feature = "t096", feature = "mesh-pocket"))]
pub use crate::ota_layout::{COMPANION_ASIDE, COMPANION_REGION, TRIAL_REGION};

// the Pro Micro's layout before updates in place (installer/src/lib.rs)
const SWAP_APP_END: u32 = 0x7B000;
const SWAP_STAGING: u32 = 0x7B000;
const SWAP_MAGIC: &[u8; 8] = b"MCRS-IN2";

/// The Adafruit bootloader's settings page: `bank_0` (0x0001 = valid app), then `bank_0_crc`.
const BOOTLOADER_SETTINGS: u32 = 0xFF000;

pub const MAX_TRIAL_BOOTS: u8 = 3;

static INSTALLER_DEFLATE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/installer.bin.deflate"));
const _: () = assert!(INSTALLER_DEFLATE.len() >= 2);

type NrfStore = Store<Flash>;

/// An update is staged and checked: the reboot hands over to the installer.
static INSTALL_PENDING: AtomicBool = AtomicBool::new(false);
/// The way back to the firmware that ran before is still there: no update has come in over it.
static PREVIOUS_KEPT: AtomicBool = AtomicBool::new(false);

/// The bootloader starts whatever app is in place: it checks a CRC of the app only when its
/// settings hold one (UF2 copies and 0.9.2-OTAFIX's serial DFU leave it out, 0).
pub fn no_app_crc() -> bool {
    let settings = unsafe { core::ptr::read_volatile(BOOTLOADER_SETTINGS as *const u32) };
    let crc = settings >> 16;
    crc == 0 || crc == 0xFFFF
}

/// The watchdog, while a long flash job (inflating, patching) holds up the main loop.
pub fn feed_watchdog() {
    pac::WDT.rr(0).write(|w| w.set_rr(pac::wdt::vals::Rr::Reload));
}

/// `len` bytes of the internal flash from `addr`.
fn flash_bytes(addr: u32, len: u32) -> &'static [u8] {
    // SAFETY: inside the internal flash, which is memory-mapped
    unsafe { core::slice::from_raw_parts(addr as *const u8, len as usize) }
}

/// The SHA-256 of `len` bytes of the internal flash from `addr`.
fn sha256_at(addr: u32, len: u32) -> [u8; 32] {
    let mut h = Sha256::new();
    for part in flash_bytes(addr, len).chunks(PAGE as usize) {
        feed_watchdog();
        h.update(part);
    }
    h.finalize().into()
}

/// The image in the `len` bytes from `base`: its length and the app's hash its trailer names. The
/// trailer is the first one naming its own offset as the app's length, as `meshcore::ota` finds
/// the running image's.
fn image_in(base: u32, len: u32) -> Option<(u32, [u8; 32])> {
    let flash = flash_bytes(base, len);
    let last = flash.len().checked_sub(NRF_TRAILER_LEN as usize)?;
    let u32_at = |t: &[u8], i: usize| u32::from_le_bytes(t[i..i + 4].try_into().unwrap());
    (0..=last).step_by(4).find_map(|at| {
        let t = &flash[at..at + NRF_TRAILER_LEN as usize];
        (&t[..8] == NRF_TRAILER_MAGIC
            && u32_at(t, 8) == at as u32
            && u32_at(t, 12) == APP_START
            && u32_at(t, 16) == NRF_CHIP_NRF52840)
            .then(|| (at as u32 + NRF_TRAILER_LEN, t[32..].try_into().unwrap()))
    })
}

/// The running firmware: its length and the app's hash.
fn own() -> Option<(u32, [u8; 32])> {
    image_in(APP_START, APP_END - APP_START)
}

/// `Blob::OtaTrial`: `[trial boots so far u8, 0xFF when not on trial, 0xFE when the firmware gone
/// back from failed its trial boots][the release rolled back from u32 LE, 0 = none][the app hash
/// of the firmware on trial, first 8 bytes][the app hash of the firmware to go back to 32][its
/// name, UTF-8, to the end]`.
#[derive(Default)]
struct FwRecord {
    trial: Option<u8>,
    /// The node went back by itself from the firmware it was given.
    failed: bool,
    skip: u32,
    trial_hash: [u8; 8],
    prev_hash: [u8; 32],
    prev: String,
}

const NO_TRIAL: u8 = 0xFF;
const FAILED: u8 = 0xFE;

impl FwRecord {
    fn load(store: &mut NrfStore) -> Self {
        let Some(r) = store.load(Blob::OtaTrial).filter(|r| r.len() >= 45) else {
            return Self::default();
        };
        Self {
            trial: Some(r[0]).filter(|&b| b < FAILED),
            failed: r[0] == FAILED,
            skip: u32::from_le_bytes(r[1..5].try_into().unwrap()),
            trial_hash: r[5..13].try_into().unwrap(),
            prev_hash: r[13..45].try_into().unwrap(),
            prev: String::from_utf8_lossy(&r[45..]).into_owned(),
        }
    }

    fn save(&self, store: &mut NrfStore) -> bool {
        let mut r = Vec::from([self.trial.unwrap_or(if self.failed { FAILED } else { NO_TRIAL })]);
        r.extend_from_slice(&self.skip.to_le_bytes());
        r.extend_from_slice(&self.trial_hash);
        r.extend_from_slice(&self.prev_hash);
        r.extend_from_slice(self.prev.as_bytes());
        store.save(Blob::OtaTrial, &r)
    }

    /// This firmware is left for another: not installed by itself again.
    fn left(own: Option<(u32, [u8; 32])>) -> Self {
        Self {
            skip: meshcore::release::release_counter(),
            prev_hash: own.map_or([0; 32], |(_, h)| h),
            prev: own_label(),
            ..Self::default()
        }
    }
}

/// This firmware, as the record names it for after it is left: `0.8.6 #69`, or `0.8.6` on a local build.
fn own_label() -> String {
    meshcore::fwstate::Release::new(meshcore::release::PRODUCT_VERSION, meshcore::release::release_counter()).to_string()
}

/// The plan at `at` in the staging area.
fn plan_at(at: u32) -> Option<(Header, &'static [u8])> {
    let h = Header::parse(flash_bytes(STAGING + at, PAGE))?;
    at.checked_add(h.len)
        .is_some_and(|end| end <= STAGING_END - STAGING)
        .then(|| (h, flash_bytes(STAGING + at, h.len)))
}

/// Where the plan back starts: the page after the plan.
fn back_at(plan: &Header) -> u32 {
    plan.len.next_multiple_of(PAGE)
}

/// Make every page of the image `plan` makes, reading the image it is made from with `source`;
/// `page` gets them in turn. `None`: the plan does not hold together.
fn make_all(h: &Header, plan: &[u8], source: &mut impl FnMut(u32, &mut [u8]) -> bool, mut page: impl FnMut(u32, &[u8])) -> Option<()> {
    let mut buf = [0u8; PAGE as usize];
    for p in 0..h.pages {
        feed_watchdog();
        let (from, to) = h.record(plan, p)?;
        make_page(h, p, &plan[from as usize..to as usize], source, &mut buf)?;
        page(p, &buf[..h.page_len(p) as usize]);
    }
    Some(())
}

/// The running firmware read where it is.
fn running(at: u32, out: &mut [u8]) -> bool {
    out.copy_from_slice(flash_bytes(APP_START + at, out.len() as u32));
    true
}

/// Ask the installer for the request `words` (the plan's, or the swap's).
fn request(store: &mut NrfStore, words: &[u32]) -> bool {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let ok = NorFlash::erase(store.flash(), RECORD, RECORD + PAGE).is_ok() && NorFlash::write(store.flash(), RECORD, &bytes).is_ok();
    INSTALL_PENDING.fetch_or(ok, Ordering::Relaxed);
    ok
}

/// The request for the plan at `at` in the staging area, `len` bytes long, over the running
/// firmware of `old_len` bytes.
fn plan_request(store: &mut NrfStore, at: u32, len: u32, old_len: u32) -> bool {
    request(store, &request_words(at, len, old_len))
}

/// The request to swap the `size`-byte firmware in the staging area of before back in, over this
/// one of `running` bytes: `[magic 8][image length u32][its complement u32][running length
/// u32][its complement u32]`.
fn swap_request(store: &mut NrfStore, size: u32, running: u32) -> bool {
    let magic = |i: usize| u32::from_le_bytes(SWAP_MAGIC[4 * i..4 * i + 4].try_into().unwrap());
    request(store, &[magic(0), magic(1), size, !size, running, !running])
}

/// The way back to the firmware that ran before this one.
enum WayBack {
    /// The plan back at this offset of the staging area: the plan there made this very firmware,
    /// and the plan back after it goes from it.
    Plan(u32, Header),
    /// The firmware the swap of before left in its staging area, this long.
    Swap(u32),
}

fn way_back(after_swap: bool, record: &FwRecord) -> Option<WayBack> {
    let plan = || {
        let (plan, _) = plan_at(0)?;
        let (len, _) = own()?;
        let at = back_at(&plan);
        let (back, _) = plan_at(at)?;
        let fits = plan.new_len == len && back.old_len == len && back.new_len == plan.old_len;
        (fits && plan.new_sha256 == sha256_at(APP_START, len)).then_some(WayBack::Plan(at, back))
    };
    // whole, the one the record names
    let swapped = || {
        let hash = record.prev_hash;
        let (len, _) = image_in(SWAP_STAGING, SWAP_APP_END - APP_START).filter(|&(_, named)| named == hash && hash != [0; 32])?;
        (sha256_at(SWAP_STAGING, len - NRF_TRAILER_LEN) == hash).then_some(WayBack::Swap(len))
    };
    plan().or_else(|| after_swap.then(swapped).flatten())
}

/// Where an update's plan comes in. `LENDS`: the companion's, whose data the staging area holds
/// and moves aside as the update begins (a type parameter, so the repeater carries none of the
/// lending code).
struct InPlaceTarget<const LENDS: bool> {
    store: SharedStore<Flash>,
}

/// Outcome of writing and verifying the reverse (rollback) plan beside the forward plan.
enum PlanBack {
    /// Reverse plan written and verified against the running firmware.
    Ready,
    /// Forward plan is valid, but `forward + reverse` does not fit in the staging area.
    NoRoom,
    /// Heap, flash, or verification error: do not install.
    Failed,
}

impl<const LENDS: bool> InPlaceTarget<LENDS> {
    /// The staging area is the update's from here on.
    fn claim(&mut self) -> bool {
        if !LENDS {
            return true;
        }
        let mut store = self.store.borrow_mut();
        if store.lent() {
            return true;
        }
        log::info!("OTA: the companion's data moves aside for the update");
        store.lend()
    }

    /// The staged plan, checked against the running firmware: the image it makes, page by page as
    /// the installer will, must hash as the plan says (the protocol core checked that hash against
    /// the release as the plan came). Returns the plan's header and the new app's hash (its first 8
    /// bytes, as the trial record keeps it).
    fn check_plan(&self, size: u32) -> Option<(Header, [u8; 8])> {
        let (h, plan) = plan_at(0)?;
        let (old_len, _) = own()?;
        // Both images need room to move up: one on install, the other on rollback.
        let max_image = self.running_capacity() - SHIFT;
        if h.new_len != size || h.old_len != old_len || h.len > self.capacity() || h.shift != SHIFT
            || size > max_image || old_len > max_image
        {
            return None;
        }
        let mut hash = Sha256::new();
        let mut app_hash = [0u8; 8];
        make_all(&h, plan, &mut running, |p, page| {
            hash.update(page);
            // the trailer's app hash, wherever the page boundary cuts it
            let at = p * PAGE;
            for i in 0..8u32 {
                let k = size - NRF_TRAILER_LEN + 32 + i;
                if (at..at + page.len() as u32).contains(&k) {
                    app_hash[i as usize] = page[(k - at) as usize];
                }
            }
        })?;
        (hash.finalize()[..] == h.new_sha256).then_some((h, app_hash))
    }

    /// The plan back from the image the staged plan makes to the running firmware, written after
    /// it and checked: made from the new image (as the plan makes it), it must hash as the running
    /// firmware does. Returns [`PlanBack::NoRoom`] when the forward plan is valid but there is not
    /// enough staging room for a rollback plan beside it (large toolchain/layout jumps).
    fn plan_back(&mut self, plan: &Header) -> PlanBack {
        let (forward, old_len) = (flash_bytes(STAGING, plan.len), plan.old_len);
        let at = back_at(plan);
        let room = self.capacity();
        // Clear any stale plan header at `at` whenever we give up on writing a rollback plan, so
        // `way_back()` after reboot can never mistake leftover staging bytes for a valid plan.
        let clear_header = |store: &mut NrfStore| {
            let start = STAGING + at;
            if start + PAGE <= STAGING + room && flash_bytes(start, 4) != [0xFF; 4] {
                feed_watchdog();
                let _ = NorFlash::erase(store.flash(), start, start + PAGE);
            }
        };
        if at + PAGE >= room {
            log::warn!("OTA: back plan overflow (at={at}, room={room})");
            clear_header(&mut self.store.borrow_mut());
            return PlanBack::NoRoom;
        }
        let old_sha = sha256_at(APP_START, old_len);
        let mut store = self.store.borrow_mut();
        // the records from the plan back's second page on, a sector at a time
        let (mut sector, mut written, mut ok, mut no_room) = (Vec::with_capacity(PAGE as usize), 0u32, true, false);
        let mut put = |r: &[u8], sector: &mut Vec<u8>, written: &mut u32, no_room: &mut bool, flush: bool| -> bool {
            let mut r = r;
            while !r.is_empty() || (flush && !sector.is_empty()) {
                let n = r.len().min(PAGE as usize - sector.len());
                sector.extend_from_slice(&r[..n]);
                r = &r[n..];
                if sector.len() == PAGE as usize || (flush && r.is_empty()) {
                    let to = STAGING + at + PAGE + *written;
                    sector.resize(sector.len().next_multiple_of(4), 0xFF);
                    feed_watchdog();
                    if to + PAGE > STAGING + room {
                        log::warn!("OTA: back plan overflow (at={at}, written={}, room={room})", *written);
                        *no_room = true;
                        return false;
                    }
                    if NorFlash::erase(store.flash(), to, to + PAGE).is_err() {
                        log::warn!("OTA: back plan erase failed at {to:#x}");
                        return false;
                    }
                    if NorFlash::write(store.flash(), to, sector).is_err() {
                        log::warn!("OTA: back plan write failed at {to:#x}");
                        return false;
                    }
                    *written += PAGE;
                    sector.clear();
                }
            }
            true
        };
        let first = meshcore_inplace::reverse(forward, flash_bytes(APP_START, old_len), old_sha, &mut |r| {
            ok = ok && put(r, &mut sector, &mut written, &mut no_room, false);
            ok
        });
        if no_room {
            clear_header(&mut store);
            return PlanBack::NoRoom;
        }
        let Some(first) = first else {
            if ok {
                log::warn!("OTA: reverse plan failed (out of heap?)");
            }
            return PlanBack::Failed;
        };
        if !ok || !put(&[], &mut sector, &mut written, &mut no_room, true) {
            if no_room {
                clear_header(&mut store);
                return PlanBack::NoRoom;
            }
            return PlanBack::Failed;
        }
        let start = STAGING + at;
        if NorFlash::erase(store.flash(), start, start + PAGE).is_err() {
            log::warn!("OTA: back plan header erase failed at {start:#x}");
            return PlanBack::Failed;
        }
        if NorFlash::write(store.flash(), start, &first).is_err() {
            log::warn!("OTA: back plan header write failed at {start:#x}");
            return PlanBack::Failed;
        }
        drop(store);
        // made from the new image as the plan makes it, the plan back must give this firmware
        let Some((back, back_plan)) = plan_at(at) else {
            log::warn!("OTA: back plan header unreadable at {start:#x}");
            return PlanBack::Failed;
        };
        let Some(mut new_image) = Rebuilt::new(forward, running) else {
            log::warn!("OTA: forward plan unreadable during back check");
            return PlanBack::Failed;
        };
        let mut hash = Sha256::new();
        let made = make_all(&back, back_plan, &mut |at, out| new_image.read(at, out), |_, page| hash.update(page));
        let verified = made.is_some() && hash.finalize()[..] == old_sha;
        if !verified {
            log::warn!("OTA: back plan verification failed");
            return PlanBack::Failed;
        }
        PlanBack::Ready
    }
}

impl<const LENDS: bool> FirmwareTarget for InPlaceTarget<LENDS> {
    fn capacity(&self) -> u32 {
        if LENDS { COMPANION_REGION.1 } else { STAGING_END - STAGING }
    }

    fn prepare(&mut self) -> bool {
        !INSTALL_PENDING.load(Ordering::Relaxed) && self.claim()
    }

    fn borrows_storage(&self) -> bool {
        LENDS
    }

    // a staged plan waits for the restart as checked: nothing may write over it
    fn erase(&mut self, offset: u32, len: u32) -> bool {
        if INSTALL_PENDING.load(Ordering::Relaxed) || offset + len > self.capacity() || !self.claim() {
            return false;
        }
        // an update comes in over the way back
        PREVIOUS_KEPT.store(false, Ordering::Relaxed);
        let from = STAGING + offset;
        // a page takes ~85 ms with the CPU halted: the watchdog between pages
        (from..from + len).step_by(PAGE as usize).all(|page| {
            feed_watchdog();
            NorFlash::erase(self.store.borrow_mut().flash(), page, page + PAGE).is_ok()
        })
    }

    fn write(&mut self, offset: u32, data: &[u8]) -> bool {
        if INSTALL_PENDING.load(Ordering::Relaxed) || offset as usize + data.len() > self.capacity() as usize || !self.claim() {
            return false;
        }
        NorFlash::write(self.store.borrow_mut().flash(), STAGING + offset, data).is_ok()
    }

    fn read(&mut self, offset: u32, out: &mut [u8]) -> bool {
        if offset as usize + out.len() > self.capacity() as usize {
            return false;
        }
        out.copy_from_slice(flash_bytes(STAGING + offset, out.len() as u32));
        true
    }

    fn running_capacity(&self) -> u32 {
        APP_END - APP_START
    }

    fn read_running(&mut self, offset: u32, buf: &mut [u8]) -> bool {
        if offset as usize + buf.len() > self.running_capacity() as usize {
            return false;
        }
        buf.copy_from_slice(flash_bytes(APP_START + offset, buf.len() as u32));
        true
    }

    fn format(&self) -> ImageFormat {
        ImageFormat::Nrf { chip: NRF_CHIP_NRF52840, load: APP_START }
    }

    fn in_place_shift(&self) -> Option<u32> {
        Some(SHIFT)
    }

    fn activate(&mut self, size: u32) -> bool {
        self.activate_with(size, false).is_ok()
    }

    fn activate_with(&mut self, size: u32, allow_no_rollback: bool) -> Result<(), OtaError> {
        let Some((plan, trial_hash)) = self.check_plan(size) else {
            log::warn!("OTA: the plan does not make the image it should");
            return Err(OtaError::FlashError);
        };
        let has_back = match self.plan_back(&plan) {
            PlanBack::Ready => true,
            PlanBack::NoRoom if allow_no_rollback => {
                log::warn!("OTA: no room for rollback plan beside update; installing without rollback (confirmed)");
                false
            }
            PlanBack::NoRoom => {
                log::warn!("OTA: no room for rollback plan beside update; confirmation required");
                return Err(OtaError::NoRollbackSpace);
            }
            PlanBack::Failed => {
                log::warn!("OTA: rollback plan failed: not installed");
                return Err(OtaError::FlashError);
            }
        };
        let own = own();
        let mut store = self.store.borrow_mut();
        let skip = FwRecord::load(&mut store).skip;
        let record = if has_back {
            // the update runs on trial; the verified plan back is the way to this firmware
            FwRecord { trial: Some(0), skip, trial_hash, ..FwRecord::left(own) }
        } else {
            // large jump whose forward plan filled staging: SHA-256 verified, confirmed without rollback
            FwRecord { skip, ..FwRecord::default() }
        };
        if !record.save(&mut store) {
            log::warn!("OTA: no room to record the update");
            return Err(OtaError::FlashError);
        }
        if !plan_request(&mut store, 0, plan.len, plan.old_len) {
            log::warn!("OTA: the install request could not be written");
            return Err(OtaError::FlashError);
        }
        Ok(())
    }
}

/// At start: a request left behind has been carried out (or was never handed over, after a
/// crash): forget it.
fn clear_request(store: &SharedStore<Flash>) {
    if flash_bytes(RECORD, 4) != [0xFF; 4] {
        let _ = NorFlash::erase(store.borrow_mut().flash(), RECORD, RECORD + PAGE);
        log::info!("OTA: install request cleared");
    }
}

/// Hand over to the installer: put it in place if it is not there as this build carries it, save
/// the app's first page for it, point that page at it, reset. Interrupts stay off from here: this
/// firmware is gone once its first page is.
fn hand_over() -> ! {
    // inflate while the heap and allocator are active, before stopping the SoftDevice and IRQs
    let raw_len = u16::from_le_bytes([INSTALLER_DEFLATE[0], INSTALLER_DEFLATE[1]]) as usize;
    let Some(installer) = meshcore::ota::inflate_raw(&INSTALLER_DEFLATE[2..], raw_len)
        .filter(|b| b.len().next_multiple_of(4) <= (INSTALLER_END - INSTALLER) as usize)
    else {
        cortex_m::peripheral::SCB::sys_reset();
    };
    // the flash controller is the SoftDevice's while it runs
    crate::sd::disable();
    cortex_m::interrupt::disable();
    let flash = |addr: u32| unsafe { core::ptr::read_volatile(addr as *const u32) };
    let words = installer.len().div_ceil(4);
    let word = |i: usize| {
        let mut w = [0xFFu8; 4];
        let b = &installer[4 * i..(4 * i + 4).min(installer.len())];
        w[..b.len()].copy_from_slice(b);
        u32::from_le_bytes(w)
    };
    if (0..words).any(|i| flash(INSTALLER + 4 * i as u32) != word(i)) {
        for page in (INSTALLER..INSTALLER + 4 * words as u32).step_by(PAGE as usize) {
            nvmc_erase(page);
        }
        for i in 0..words {
            nvmc_write(INSTALLER + 4 * i as u32, word(i));
        }
        if (0..words).any(|i| flash(INSTALLER + 4 * i as u32) != word(i)) {
            // no installer to hand over to: this firmware starts again (and drops the request)
            cortex_m::peripheral::SCB::sys_reset();
        }
    }
    // the first page waits for the installer where it looks for it
    let first = |i: u32| flash(APP_START + 4 * i);
    if (0..PAGE / 4).any(|i| flash(SAVED_FIRST + 4 * i) != first(i)) {
        nvmc_erase(SAVED_FIRST);
        for i in (0..PAGE / 4).filter(|&i| first(i) != 0xFFFF_FFFF) {
            nvmc_write(SAVED_FIRST + 4 * i, first(i));
        }
        if (0..PAGE / 4).any(|i| flash(SAVED_FIRST + 4 * i) != first(i)) {
            cortex_m::peripheral::SCB::sys_reset();
        }
    }
    // the installer's stack pointer and reset vector; the stack pointer last, as it marks an app.
    // Runs from RAM because APP_START holds `.text` right after the vector table.
    // SAFETY: interrupts are off, SoftDevice is disabled, and `APP_START` is page-aligned.
    unsafe { switch_to_installer(APP_START, word(0), word(1)) }
}

/// Erase `app_start`, write the installer's reset vector and stack pointer (stack pointer last, as
/// it marks a valid app), clear `GPREGRET` and trigger a system reset. Placed in `.data` (RAM) so
/// erasing the app's first page can never erase the instructions currently executing.
#[unsafe(link_section = ".data.switch_to_installer")]
#[inline(never)]
unsafe fn switch_to_installer(app_start: u32, sp: u32, reset: u32) -> ! {
    const NVMC_READY: *const u32 = 0x4001_E400 as *const u32;
    const NVMC_CONFIG: *mut u32 = 0x4001_E504 as *mut u32;
    const NVMC_ERASEPAGE: *mut u32 = 0x4001_E508 as *mut u32;
    const WDT_RR0: *mut u32 = 0x4001_0600 as *mut u32;
    const WDT_RELOAD: u32 = 0x6E52_4635;
    const POWER_GPREGRET: *mut u32 = 0x4000_051C as *mut u32;
    const SCB_AIRCR: *mut u32 = 0xE000_ED0C as *mut u32;
    const AIRCR_RESET: u32 = 0x05FA_0004;

    unsafe {
        core::ptr::write_volatile(WDT_RR0, WDT_RELOAD);
        core::ptr::write_volatile(NVMC_CONFIG, 2); // EEN
        core::ptr::write_volatile(NVMC_ERASEPAGE, app_start);
        while core::ptr::read_volatile(NVMC_READY) & 1 == 0 {}
        core::ptr::write_volatile(NVMC_CONFIG, 1); // WEN
        core::ptr::write_volatile((app_start + 4) as *mut u32, reset);
        while core::ptr::read_volatile(NVMC_READY) & 1 == 0 {}
        core::ptr::write_volatile(app_start as *mut u32, sp);
        while core::ptr::read_volatile(NVMC_READY) & 1 == 0 {}
        core::ptr::write_volatile(NVMC_CONFIG, 0); // REN
        core::ptr::write_volatile(POWER_GPREGRET, 0);
        cortex_m::asm::dsb();
        core::ptr::write_volatile(SCB_AIRCR, AIRCR_RESET);
        loop {
            cortex_m::asm::nop();
        }
    }
}

fn nvmc_erase(addr: u32) {
    feed_watchdog();
    pac::NVMC.config().write(|w| w.set_wen(pac::nvmc::vals::Wen::Een));
    pac::NVMC.erasepage().write_value(addr);
    while !pac::NVMC.ready().read().ready() {}
    pac::NVMC.config().write(|w| w.set_wen(pac::nvmc::vals::Wen::Ren));
}

fn nvmc_write(addr: u32, word: u32) {
    pac::NVMC.config().write(|w| w.set_wen(pac::nvmc::vals::Wen::Wen));
    // SAFETY: a word-aligned address in the app, staging or installer flash, erased just before
    unsafe { core::ptr::write_volatile(addr as *mut u32, word) };
    while !pac::NVMC.ready().read().ready() {}
    pac::NVMC.config().write(|w| w.set_wen(pac::nvmc::vals::Wen::Ren));
}

/// How the repeater and the companion take updates (see the module's top): [`IN_PLACE`] on the
/// T114/T096/MeshPocket, [`IN_PLACE_AFTER_SWAP`] on the Pro Micro.
#[derive(Clone, Copy)]
pub struct InPlace {
    after_swap: bool,
}

/// The T114's (and T096's / MeshPocket's).
pub const IN_PLACE: InPlace = InPlace { after_swap: false };
/// The Pro Micro's: the way back from the first firmware with updates in place is the swap.
pub const IN_PLACE_AFTER_SWAP: InPlace = InPlace { after_swap: true };

impl InPlace {
    /// [`Self::rollback`], also by itself after failed trial boots (`failed`).
    fn go_back(&self, store: &SharedStore<Flash>, failed: bool) -> bool {
        let mut s = store.borrow_mut();
        let Some(way) = way_back(self.after_swap, &FwRecord::load(&mut s)) else {
            return false;
        };
        let own = own();
        if !(FwRecord { failed, ..FwRecord::left(own) }).save(&mut s) {
            return false;
        }
        match way {
            WayBack::Plan(at, back) => plan_request(&mut s, at, back.len, back.old_len),
            WayBack::Swap(len) => swap_request(&mut s, len, own.map_or(0, |(l, _)| l)),
        }
    }

    /// At start: a request left behind has been carried out, or was never handed over.
    pub fn clear_request(&self, store: &SharedStore<Flash>) {
        clear_request(store)
    }

    /// Run at boot, before anything that could hang: `true` while on a trial boot. Never returns
    /// if the trial boots are used up and there is a firmware to go back to.
    pub fn check_trial(&self, store: &SharedStore<Flash>) -> bool {
        let mut s = store.borrow_mut();
        let mut record = FwRecord::load(&mut s);
        let Some(boots) = record.trial else {
            return false;
        };
        if own().is_none_or(|(_, h)| h[..8] != record.trial_hash) {
            // the installer found nothing valid and kept this firmware
            log::warn!("OTA: the update was not installed");
            record.trial = None;
            record.save(&mut s);
            return false;
        }
        if boots >= MAX_TRIAL_BOOTS {
            log::error!("OTA: the update failed {boots} trial boots, going back");
            drop(s);
            if self.go_back(store, true) {
                hand_over();
            }
            log::error!("OTA: no way back, keeping this one");
            let mut s = store.borrow_mut();
            record.trial = None;
            record.save(&mut s);
            return false;
        }
        record.trial = Some(boots + 1);
        record.save(&mut s);
        log::info!("OTA: trial boot {} of {MAX_TRIAL_BOOTS}", boots + 1);
        true
    }

    /// Where an update comes in; `LENDS`: the companion's, its data lent to the update (a const
    /// generic so repeaters never compile `InPlaceTarget<true>` or `Store::lend`, and companions
    /// never compile `InPlaceTarget<false>`).
    pub fn target<const LENDS: bool>(&self, store: SharedStore<Flash>) -> Option<Box<dyn FirmwareTarget>> {
        if !no_app_crc() {
            return None;
        }
        Some(Box::new(InPlaceTarget::<LENDS> { store }))
    }

    /// What `fw` and `fw rollback` know of the firmware to go back to: whether there is a way back
    /// to it, its name, the release rolled back from, and whether it failed its trial boots.
    pub fn previous(&self, store: &SharedStore<Flash>) -> (bool, String, u32, bool) {
        let record = FwRecord::load(&mut store.borrow_mut());
        let kept = way_back(self.after_swap, &record).is_some();
        PREVIOUS_KEPT.store(kept, Ordering::Relaxed);
        if record.failed {
            log::warn!("OTA: rolled back, {} did not start", record.prev);
        }
        (kept, record.prev, record.skip, record.failed)
    }

    /// Go back to the firmware that ran before (`fw rollback`); the restart is the caller's, and
    /// hands over to the installer.
    pub fn rollback(&self, store: &SharedStore<Flash>) -> bool {
        self.go_back(store, false)
    }

    /// The new firmware is healthy: keep it.
    pub fn confirm(&self, store: &SharedStore<Flash>) {
        if INSTALL_PENDING.load(Ordering::Relaxed) {
            return; // the record is the next update's trial already
        }
        let mut s = store.borrow_mut();
        let mut record = FwRecord::load(&mut s);
        record.trial = None;
        record.save(&mut s);
    }

    /// The way back is still there: no update has come in over it.
    pub fn previous_kept(&self) -> bool {
        PREVIOUS_KEPT.load(Ordering::Relaxed)
    }

    /// An update is staged and checked: the reboot hands over to the installer.
    pub fn install_pending(&self) -> bool {
        INSTALL_PENDING.load(Ordering::Relaxed)
    }

    pub fn hand_over(&self) -> ! {
        hand_over()
    }
}

const _: () = assert!(COMPANION_REGION.0 == STAGING && COMPANION_REGION.1 >= meshcore_fw_core::storage::MIN_COMPANION_SIZE);
const _: () = assert!(APP_END - APP_START >= SHIFT + PAGE);
