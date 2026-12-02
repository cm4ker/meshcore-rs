//! The companion radio firmware's main loop, for any chip and board.
//!
//! An app (MeshCore for Android/iOS, meshcore-cli, the Python `meshcore` library) talks to the
//! node over BLE (pairing PIN on the screen, if any) and USB serial, and on chips with Wi-Fi over
//! TCP port 5000. Its data (identity, contacts, channels, paired phones) lives in the store's
//! companion region.
//!
//! The board crate creates the radio driver, the [`Platform`] (the chip: links, watchdog,
//! firmware slots) and a [`Board`] (front end, LED, screen, button, battery), then hands over to
//! [`run`].

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use embassy_executor::Spawner;
use embassy_futures::select::{Either3, select3};
use embassy_time::{Instant, Timer};
use embedded_storage::nor_flash::NorFlash;
use log::{error, info, warn};
use meshcore::companion::{BlobStore, Board as BoardInfo, Companion, CompanionPrefs, RecentMessage};
use meshcore::fwshare::FwStore;
use meshcore::fwstate::FwState;
use meshcore::crypto;
use meshcore::identity::LocalIdentity;
use meshcore::mesh::{Mesh, MeshCtx};
use meshcore::ota::FirmwareTarget;
use meshcore::prefs::{NodePrefs, ScreenMode};
use meshcore::radio::RadioParams;
use meshcore::timesync::{Clock, Source};
use meshcore::util::to_hex;
use meshcore::{PRV_KEY_SIZE, PUB_KEY_SIZE};

use crate::frames::{FRAMES_IN, Link, TCP_CONNECTED, TCP_OUT};
use crate::gps;
use crate::links::{BLE_CONNECTED, BLE_ENABLED, BLE_OUT, BLE_PASSKEY, BONDS_CHANGED};
use crate::noise::NoiseFloor;
use crate::radio::{LoraRadio, RxEvent, with_tx_watchdog};
use crate::storage::{Blob, CompBlob, SharedStore};
use meshcore_ui::{self as ui, Action, Alert, Bar, BleState, Body, Button, GpsInfo, Node, Page, PullInfo, RadioInfo, Ui, View};

/// The firmware's GPS fix as the core's board-level reading (`gps` CLI).
fn gps_reading(f: gps::Fix) -> meshcore::gps::GpsReading {
    meshcore::gps::GpsReading {
        valid: f.valid,
        lat: f.lat,
        lon: f.lon,
        alt_mm: f.alt_mm,
        satellites: f.satellites,
        in_view: f.in_view,
        heard: f.heard,
        best_snr: f.best_snr,
        time: f.time,
    }
}

const SCREEN_ON_MS: u64 = 60_000;
const TRIAL_HEALTHY_MS: u64 = 120_000;
const CLOCK_SAVE_INTERVAL_MS: u64 = 30 * 60 * 1000;
/// Contact lists are written at most this often (each write appends a snapshot to the log).
const CONTACTS_SAVE_INTERVAL_MS: u64 = 30_000;
/// The companion TCP port (upstream `SerialWifiInterface`).
pub const TCP_PORT: u16 = 5000;
/// A button press this long sends a zero-hop advert.
const ADVERT_PRESS_MS: u64 = 1500;
/// `poweroff` or a long press on the home page: the "off" page stays up this long first.
const OFF_PAGE_MS: u64 = 2000;
/// Static BLE PIN of boards without a screen when none is set (upstream `BLE_PIN_CODE`).
const DEFAULT_BLE_PIN: u32 = 123_456;
/// The clock follows the GPS this often (upstream `TIME_SYNC_INTERVAL`).
const GPS_TIME_SYNC_MS: u64 = 30 * 60 * 1000;
/// Telemetry answers with sensor readings at most this old.
pub const SENSOR_INTERVAL_MS: u64 = 15_000;

/// A failed contact snapshot stays pending, with the same write interval as normal saves.
#[derive(Default)]
struct ContactSave {
    pending: bool,
    last_attempt: u64,
}

impl ContactSave {
    fn poll(&mut self, now: u64, force: bool, save: impl FnOnce() -> bool) {
        if self.pending && (now >= self.last_attempt.saturating_add(CONTACTS_SAVE_INTERVAL_MS) || force) {
            self.last_attempt = now;
            self.pending = !save();
        }
    }
}

#[cfg(test)]
#[path = "companion/contact_save_tests.rs"]
mod contact_save_tests;

/// Board-specific hardware around the radio.
// Only used generically (never as `dyn`), so the futures' `Send`-ness does not matter.
#[allow(async_fn_in_trait)]
pub trait Board {
    /// Shown to apps (device info, `board`).
    fn manufacturer(&self) -> &str;
    /// The board a signed release must name (`meshcore::release::board`).
    fn release_board(&self) -> u8;
    fn max_tx_power_dbm(&self) -> i8;
    /// Around each transmission: front-end module.
    fn on_tx_start(&mut self) {}
    fn on_tx_end(&mut self) {}
    /// Software-controlled status/TX LED (`set led`, the `led` custom variable).
    fn has_led(&self) -> bool {
        true
    }
    /// Drive the status/TX LED when `prefs.led_enabled` is on.
    fn tx_led(&mut self, _on: bool) {}
    /// The front end has a switchable LNA (`set radio.fem.rxgain`).
    fn lna_controllable(&self) -> bool {
        false
    }
    /// External LNA (if the front end has a switchable one).
    fn set_lna(&mut self, _on: bool) {}
    /// Off until the button is pressed (the radio sleeps already, the button is up). May return:
    /// the loop then waits for nothing.
    fn power_off(&mut self) {}
    async fn battery_mv(&mut self) -> u16 {
        0
    }
    /// The board's own battery multiplier (upstream `ADC_MULTIPLIER`) if `set adc.multiplier`
    /// calibrates its reading: [`Self::battery_mv`] is then scaled by the one set over this one.
    fn adc_multiplier(&self) -> Option<f32> {
        None
    }
    /// The chip's own temperature (°C) for telemetry, if the board reads it.
    async fn mcu_temp_c(&mut self) -> Option<f32> {
        None
    }
    /// The environment sensors' readings for telemetry, Cayenne LPP from channel 2 up; asked
    /// every [`SENSOR_INTERVAL_MS`].
    async fn sensor_lpp(&mut self) -> Vec<u8> {
        Vec::new()
    }
    /// What the scan of the sensor bus found at boot (`sensor scan`); empty without such a bus.
    fn sensor_scan(&self) -> String {
        String::new()
    }
    /// The log this boot has written so far (`log`): a boot's own lines outlive it, which is how
    /// the boot after a failed update says what the installer left behind.
    fn boot_log(&self) -> String {
        String::new()
    }
    fn button_down(&mut self) -> bool {
        false
    }
    /// A screen that can show the random BLE pairing PIN.
    fn has_screen(&self) -> bool {
        false
    }
    /// The screen went dark (a minute after the last press, unless it keeps its image).
    fn screen_off(&mut self) {}
    /// A screen that keeps its image unpowered (e-paper): it never goes dark, and the board
    /// decides when to redraw.
    fn always_on(&self) -> bool {
        false
    }
    /// The pages of the on-device interface ([`meshcore_ui`]), the home page first; none = no
    /// interface (a press of the button sends an advert).
    fn ui_pages(&self) -> &'static [Page] {
        &[]
    }
    /// The interface's page while the screen is lit, about once a second and right after a
    /// press: the board renders it and decides when to redraw.
    fn show_view(&mut self, _view: &View) {}
    /// A GPS receiver, whose readings the board's serial task hands to [`gps::publish`].
    fn has_gps(&self) -> bool {
        false
    }
    /// The GPS on or off: the board powers it, sets it up and reads it.
    fn set_gps(&mut self, _on: bool) {}
    /// A speaker the firmware marks events with (`set buzzer`): a new message, a finished action.
    fn has_buzzer(&self) -> bool {
        false
    }
    /// One of those events, when the node is not muted (`prefs.buzzer_quiet`).
    fn notify(&mut self, _kind: Notify) {}
}

/// What a board's speaker marks, if it has one ([`Board::has_buzzer`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Notify {
    /// The firmware started (only when the node is not muted).
    Boot,
    /// A new message came in.
    Message,
    /// Something the user asked for was done (an advert sent, the update window opened).
    Done,
}

/// What a platform needs to bring BLE up.
pub struct BleSetup {
    /// Advertised name: `MeshCore-<node name>`.
    pub name: String,
    /// Serialized bonds from the store.
    pub bonds: Vec<u8>,
    /// Fixed pairing PIN; `None` = a random one per pairing (shown on the screen).
    pub pin: Option<u32>,
}

/// The app links a platform started (USB is always there).
#[derive(Clone, Copy, Default)]
pub struct Links {
    pub ble: bool,
    pub tcp: bool,
}

/// The chip under the companion loop.
pub trait Platform {
    type Flash: NorFlash + 'static;

    /// Called on every loop pass.
    fn feed_watchdog(&mut self) {}
    /// Reboot like a cold start.
    fn reboot(&mut self) -> !;
    /// A hardware random number.
    fn random(&mut self) -> u32;
    /// The wall clock kept in RAM across resets, if the chip has such RAM.
    fn ram_clock(&self) -> Option<u32> {
        None
    }
    fn set_ram_clock(&mut self, _epoch: u32) {}
    /// The inactive firmware slot, for updates over the app link.
    fn ota_target(&mut self) -> Option<Box<dyn FirmwareTarget>> {
        None
    }
    /// A fresh update runs on trial; [`Self::confirm_trial`] keeps it.
    fn in_trial(&self) -> bool {
        false
    }
    fn confirm_trial(&mut self) {}
    /// The other firmware slot: whether it holds a firmware to go back to, that firmware's name,
    /// and the release rolled back from (0 = none).
    fn other_slot(&mut self) -> (bool, String, u32) {
        (false, String::new(), 0)
    }
    /// Go back to the firmware in the other slot (`fw rollback`); the restart follows.
    fn rollback(&mut self) -> bool {
        false
    }
    /// Every few seconds: whether an update session holds the slot (`update`). A platform whose
    /// slot is the companion's storage, lent ([`crate::storage::Store::lend`]), takes it back once
    /// no update needs it; `true` then (the contact list is written again from RAM).
    fn poll_slot(&mut self, _update: bool) -> bool {
        false
    }
    /// Start the app links besides USB (BLE, Wi-Fi/TCP) from the stored settings. From here on
    /// the USB port carries companion frames only.
    fn start_links(&mut self, spawner: &Spawner, prefs: &CompanionPrefs, ble: BleSetup) -> Links;
    /// A frame for the USB host (dropped if nobody reads the port).
    fn usb_write(&mut self, frame: &[u8]);
    /// Room for another frame towards the USB host: a port whose writes queue up (rather than
    /// block) paces the frames for the app, like the BLE and TCP queues do.
    fn usb_has_room(&self) -> bool {
        true
    }
    /// Updates from the release server, on a platform whose network is up after
    /// [`Self::start_links`]: their bytes as they come, fed to the update session as pieces
    /// over LoRa are.
    fn fw_store(&mut self, _spawner: &Spawner) -> Option<Box<dyn FwStore>> {
        None
    }
    /// Network time (SNTP) and the LAN address, if the platform has a network; `fw_server` is
    /// the release server its update store asks.
    fn poll_network(&mut self, _fw_server: &str) -> (Option<u32>, Option<String>) {
        (None, None)
    }
    /// What the release server last said, for `fw` (see [`Self::fw_store`]), when it changed.
    fn fw_status(&mut self) -> Option<String> {
        None
    }
    /// Silence text log lines on USB once companion frames take the port over. Platforms with an
    /// in-RAM log ring (`Board::boot_log`) override this to keep recording into the ring while
    /// stopping USB text output.
    fn quiet_usb_log(&mut self) {
        log::set_max_level(log::LevelFilter::Off);
    }
}

/// Defaults of this board build and the build stamp.
pub struct Config {
    /// Radio settings until the app sets others (or the repeater firmware's, if any).
    pub radio: RadioParams,
    pub tx_power_dbm: i8,
    pub build_epoch: u32,
    pub build_date: &'static str,
}

/// Raw adverts of the contacts, in the companion region's advert table.
struct FlashBlobs<F>(SharedStore<F>);

impl<F: NorFlash> BlobStore for FlashBlobs<F> {
    fn get(&self, key: &[u8; PUB_KEY_SIZE]) -> Option<Vec<u8>> {
        self.0.borrow_mut().advert_get(key)
    }

    fn put(&mut self, key: &[u8; PUB_KEY_SIZE], data: &[u8]) -> bool {
        self.0.borrow_mut().advert_put(key, data)
    }

    fn delete(&mut self, key: &[u8; PUB_KEY_SIZE]) {
        self.0.borrow_mut().advert_delete(key)
    }

    fn usage_kb(&self) -> (u32, u32) {
        self.0.borrow_mut().comp_usage_kb()
    }
}

fn now_ms() -> u64 {
    Instant::now().as_millis()
}

/// The board's battery reading, scaled by the multiplier `set` with `set adc.multiplier` (0 =
/// none) over the board's own.
async fn battery_mv<B: Board>(board: &mut B, set: f32) -> u16 {
    let mv = board.battery_mv().await;
    match board.adc_multiplier() {
        Some(own) if set > 0.0 => (mv as f32 * set / own) as u16,
        _ => mv,
    }
}

/// Sound the speaker once when the message count changed, with or without a screen. A muted node
/// and a board without a buzzer stay silent, but the counter still advances, so unmuting later
/// does not replay messages that arrived while muted. Returns whether there are new messages.
fn notify_new_messages<B: Board>(board: &mut B, received: u32, lit: &mut u32, quiet: bool) -> bool {
    if received == *lit {
        return false;
    }
    *lit = received;
    if board.has_buzzer() && !quiet {
        board.notify(Notify::Message);
    }
    true
}

/// The update page: where pulling an update from the release server or a neighbouring repeater
/// stands, in the same words as `fw` (in Russian).
fn pull_info(app: &Companion, now: u64) -> PullInfo {
    let version = meshcore::release::running_label(&app.board.build_date);
    let state = app.fw_state();
    let trial = app.board.fw_trial_until.filter(|&t| t > now).map(|t| ((t - now) / 1000, app.board.fw_prev.as_str()));
    let text = crate::fwtext::fw_text(&state, trial, true);
    let hold = match state {
        FwState::Ready { .. } => Some("Установить"),
        FwState::NoRoot | FwState::NoSlot | FwState::Asking { .. } | FwState::Downloading { .. } | FwState::Installing { .. } => None,
        _ => Some("Проверить"),
    };
    PullInfo { state: text.state, detail: text.detail, progress: text.progress, hold, version }
}

/// The interface's current page with what it shows; `unread`: messages since the messages page
/// was last open.
fn build_view(
    ui: &mut Ui, mesh: &Mesh<Companion>, ble: BleState, fixed_pin: Option<u32>, pin: u32, unread: u32, now: u64,
) -> View {
    let app = &mesh.app;
    let clock = mesh.ctx.current_time();
    let batt_mv = ui.battery_mv(app.board.batt_mv);
    let message = |m: &RecentMessage| ui::Message {
        from: m.from.clone(),
        text: m.text.clone(),
        age_min: ui::coarse_minutes(clock.saturating_sub(m.received)),
    };
    let body = match ui.page() {
        Page::Home => Body::Home { name: app.prefs.node_name.clone(), unread, clock: app.screen_clock(&mesh.ctx) },
        Page::Messages => Body::Messages(app.recent.iter().rev().map(message).collect()),
        Page::Nearby => Body::Nearby(
            app.heard
                .iter()
                .map(|h| Node {
                    name: h.name.clone(),
                    hops: h.hops,
                    age_min: ui::coarse_minutes(clock.saturating_sub(h.heard)),
                })
                .collect(),
        ),
        Page::Radio => {
            let (s, r) = (&mesh.ctx.stats, &app.prefs.radio);
            Body::Radio(RadioInfo {
                freq_mhz: r.freq_mhz,
                bw_khz: r.bw_khz,
                sf: r.sf,
                cr: r.cr,
                tx_dbm: app.prefs.tx_power_dbm,
                noise_dbm: s.noise_floor,
                last_rssi: s.last_rssi as i16,
                last_snr: (s.last_snr * 4.0) as i16,
                rx: s.n_packets_recv,
                tx: s.n_packets_sent,
                tx_air_min: (s.total_air_time_ms / 60_000) as u32,
                rx_air_min: (s.rx_air_time_ms / 60_000) as u32,
                uptime_min: (now / 60_000) as u32,
                batt_mv: app.board.batt_mv,
            })
        }
        Page::Bluetooth => Body::Bluetooth {
            state: ble,
            name: alloc::format!("MeshCore-{}", app.prefs.node_name),
            pin: fixed_pin,
        },
        Page::Gps => {
            let fix = gps::latest();
            Body::Gps(GpsInfo {
                on: app.gps_active(),
                receiving: fix.is_some(),
                fix: fix.filter(|f| f.valid).map(|f| (f.lat, f.lon)),
                satellites: fix.map_or(0, |f| f.satellites),
                in_view: fix.map_or(0, |f| f.in_view),
            })
        }
        Page::Advert => Body::Advert { flood: false },
        Page::PowerOff => Body::PowerOff,
        Page::Pull => Body::Pull(pull_info(app, now)),
        // repeater pages
        _ => Body::Home { name: app.prefs.node_name.clone(), unread, clock: app.screen_clock(&mesh.ctx) },
    };
    let (page_idx, pages, alert) = ui.view_frame();
    View {
        page: ui.page(),
        page_idx,
        pages,
        bar: Bar { ble: Some(ble), batt_mv: (batt_mv > 0).then_some(batt_mv) },
        body,
        alert,
        pin: (pin != 0).then_some(pin),
    }
}

fn comp_load<F: NorFlash>(store: &Option<SharedStore<F>>, blob: CompBlob) -> Option<Vec<u8>> {
    store.as_ref()?.borrow_mut().comp_load(blob)
}

fn comp_save<F: NorFlash>(store: &Option<SharedStore<F>>, blob: CompBlob, data: &[u8]) -> bool {
    store.as_ref().is_some_and(|s| s.borrow_mut().comp_save(blob, data))
}

fn load_identity<F: NorFlash>(store: &Option<SharedStore<F>>) -> Option<LocalIdentity> {
    let data = comp_load(store, CompBlob::Identity)?;
    let prv: [u8; PRV_KEY_SIZE] = data.get(..PRV_KEY_SIZE)?.try_into().ok()?;
    let id = LocalIdentity::from_private_key(&prv);
    (data.get(PRV_KEY_SIZE..) == Some(&id.pub_key()[..])).then_some(id)
}

fn save_identity<F: NorFlash>(store: &Option<SharedStore<F>>, prv: &[u8; PRV_KEY_SIZE]) -> bool {
    let id = LocalIdentity::from_private_key(prv);
    let mut blob = prv.to_vec();
    blob.extend_from_slice(id.pub_key());
    comp_save(store, CompBlob::Identity, &blob)
}

/// Run the companion: `radio` not initialised yet (configured from the stored settings), `trng`
/// from the chip's random number generator (mixed with the radio's own random numbers).
pub async fn run<P: Platform, R: LoraRadio, B: Board>(
    spawner: Spawner, mut platform: P, mut radio: R, store: Option<SharedStore<P::Flash>>, trng: [u8; 32],
    mut board: B, cfg: Config,
) -> ! {
    if !store.as_ref().is_some_and(|s| s.borrow().has_companion_partition()) {
        warn!("no companion storage: contacts and settings will not persist");
    }
    let mut in_trial = platform.in_trial();

    let max_tx = board.max_tx_power_dbm();
    let mut prefs = match comp_load(&store, CompBlob::Prefs) {
        Some(d) => CompanionPrefs::deserialize(&String::from_utf8_lossy(&d), max_tx),
        None => {
            let mut p = CompanionPrefs { radio: cfg.radio, tx_power_dbm: cfg.tx_power_dbm, ..Default::default() };
            // first start after the repeater firmware: join the mesh it was set up for
            if let Some(d) = store.as_ref().and_then(|s| s.borrow_mut().load(Blob::Prefs)) {
                let rp = NodePrefs::radio_settings(&String::from_utf8_lossy(&d));
                p.radio = rp.radio;
                p.tx_power_dbm = rp.tx_power_dbm;
                p.rx_boosted_gain = rp.rx_boosted_gain;
                p.radio_fem_rxgain = rp.radio_fem_rxgain;
            }
            p
        }
    };
    prefs.sanitize(max_tx);
    board.set_lna(prefs.radio_fem_rxgain);

    // a radio that does not answer: blink, say why on USB, and try again every 5 s (a module can
    // come up late; RadioLib retries its reset too)
    while let Err(e) = radio.init(prefs.radio, prefs.tx_power_dbm, prefs.rx_boosted_gain).await {
        error!("radio init failed: {e:?}");
        for _ in 0..12 {
            if prefs.led_enabled {
                board.tx_led(true);
            }
            Timer::after_millis(200).await;
            board.tx_led(false);
            Timer::after_millis(200).await;
            platform.feed_watchdog();
        }
    }
    let mut entropy = [0u8; 64];
    entropy[..32].copy_from_slice(&trng);
    let _ = radio.random_bytes(&mut entropy[32..]).await;

    // ---- identity (its own, not the repeater's)
    let self_id = load_identity(&store).unwrap_or_else(|| {
        let mut counter = 0u8;
        let id = loop {
            let mut seed = [0u8; 32];
            crypto::sha256(&mut seed, &[&entropy, b"companion", &[counter]]);
            let id = LocalIdentity::from_seed(&seed);
            counter = counter.wrapping_add(1);
            if ![0x00, 0xFF].contains(&id.pub_key()[0]) || counter > 10 {
                break id;
            }
        };
        if !save_identity(&store, id.private_key()) {
            warn!("identity save failed");
        }
        id
    });
    info!("Companion ID: {}", to_hex(self_id.pub_key()));
    let batt_mv = battery_mv(&mut board, prefs.adc_multiplier).await;
    platform.feed_watchdog();

    // ---- mesh
    let mut rng_seed = [0u8; 16];
    for (k, s) in rng_seed.iter_mut().enumerate() {
        *s = (platform.random() >> (8 * (k % 4))) as u8 ^ entropy[32 + k];
    }
    let ram_epoch = platform.ram_clock().map(|t| t.saturating_add(2)).unwrap_or(0);
    let saved_epoch = comp_load(&store, CompBlob::Clock)
        .and_then(|d| d.get(..4).map(|b| u32::from_le_bytes(b.try_into().unwrap())))
        .unwrap_or(0);
    let epoch = cfg.build_epoch.max(saved_epoch.saturating_add(1)).max(ram_epoch);
    platform.set_ram_clock(epoch);

    let ctx = MeshCtx::new(self_id.clone(), rng_seed, radio.params(), epoch);
    let info = BoardInfo {
        manufacturer: board.manufacturer().into(),
        build_date: cfg.build_date.into(),
        batt_mv,
        mcu_temp_c: board.mcu_temp_c().await,
        max_tx_power_dbm: max_tx,
        has_gps: board.has_gps(),
        has_buzzer: board.has_buzzer(),
        has_screen: board.has_screen(),
        has_led: board.has_led(),
        adc_multiplier: board.adc_multiplier(),
        fem_lna_controllable: board.lna_controllable(),
        sensor_scan: board.sensor_scan(),
        ..Default::default()
    };
    let blobs: Box<dyn BlobStore> = match &store {
        Some(s) => Box::new(FlashBlobs(s.clone())),
        None => Box::new(meshcore::companion::NoopBlobStore),
    };
    let mut mesh = Mesh::new(ctx, Companion::with_blobs(prefs, info, blobs));
    (mesh.app.board.fw_rollback, mesh.app.board.fw_prev, mesh.app.board.fw_skip) = platform.other_slot();
    if let Some(s) = &store
        && let Some(contacts) = s.borrow_mut().comp_log_latest()
    {
        mesh.app.contacts_load(&contacts);
    }
    if let Some(channels) = comp_load(&store, CompBlob::Channels) {
        mesh.app.channels_load(&channels);
    }
    // firmware updates over the app link
    mesh.app.ota.target = platform.ota_target();
    mesh.app.ota.build.board = board.release_board();
    mesh.begin(now_ms());
    mesh.app.start(&mut mesh.ctx);
    info!("{} contacts", mesh.app.num_contacts());
    // the speaker sounds only if the node asked for it: a board may have none soldered
    if board.has_buzzer() && !mesh.app.prefs.buzzer_quiet {
        board.notify(Notify::Boot);
    }
    if board.has_gps() {
        board.set_gps(mesh.app.prefs.gps_enabled);
    }

    // ---- the app links
    let ble = BleSetup {
        name: alloc::format!("MeshCore-{}", mesh.app.prefs.node_name),
        bonds: comp_load(&store, CompBlob::Bonds).unwrap_or_default(),
        // the PIN set by the app; else a random one on the screen, or upstream's default
        pin: match mesh.app.prefs.ble_pin {
            0 if board.has_screen() => None,
            0 => Some(DEFAULT_BLE_PIN),
            pin => Some(pin),
        },
    };
    let fixed_pin = ble.pin;
    let links = platform.start_links(&spawner, &mesh.app.prefs, ble);
    info!(
        "Ready: companion frames on USB{}{}",
        if links.ble { ", BLE" } else { "" },
        if links.tcp { ", TCP 5000" } else { "" }
    );
    // on Wi-Fi, updates come from the release server rather than over the air
    #[cfg(feature = "net")]
    if links.tcp {
        mesh.app.fw_store = platform.fw_store(&spawner);
    }
    // from here on the USB port carries companion frames only; a diagnostic build (MCFW_USB_LOG
    // set when it is built) goes on logging among them
    if option_env!("MCFW_USB_LOG").is_none() {
        platform.quiet_usb_log();
    }

    let mut noise = NoiseFloor::new();
    let mut next_noise = 0u64;
    let mut next_batt = now_ms() + 60_000;
    let mut next_sensors = 0u64;
    let mut next_clock_save = now_ms() + CLOCK_SAVE_INTERVAL_MS;
    let mut last_clock = mesh.ctx.current_time();
    let mut contact_save = ContactSave::default();
    let mut reboot_at: Option<u64> = None;
    let confirm_at = now_ms() + TRIAL_HEALTHY_MS;
    mesh.app.board.fw_trial_until = in_trial.then_some(confirm_at);
    let mut button_down_at: Option<u64> = None;
    // where replies go: the link of the latest request
    let mut reply_to = Link::Usb;
    let mut next_screen = 0u64;
    let mut screen_mode = ScreenMode::from_code(mesh.app.prefs.screen_mode);
    // a long press on the home page turns the board off, as on the repeater
    let mut ui = Ui::new(board.ui_pages()).with_home_action(Action::PowerOff);
    if !board.always_on() {
        ui = ui.with_screen_timeout(SCREEN_ON_MS, now_ms());
        if screen_mode != ScreenMode::Auto {
            ui.sleep();
        }
    }
    let mut screen_lit = true;
    let mut manual_until = 0u64;
    // a button down at boot is the press that turned the board on: it must not turn it off again
    let mut button = if board.button_down() { Button::held() } else { Button::default() };
    let mut next_gps = 0u64;
    let mut next_gps_position = 0u64;
    let mut next_gps_time = 0u64;
    let mut gps_fix_secs = 0u32;
    let mut messages_seen = 0u32;
    let mut messages_lit = 0u32;
    let mut next_slot_poll = 0u64;
    loop {
        platform.feed_watchdog();
        let now = now_ms();

        // transmit if something is due and the channel is clear
        if mesh.tx_pending(now) {
            let thr = mesh.app.prefs.interference_threshold as i16;
            let mut busy = radio.is_receiving().unwrap_or(false);
            if !busy && thr != 0 {
                busy = radio.rssi_inst().is_ok_and(|r| r > noise.floor + thr);
            }
            if !busy && mesh.app.prefs.cad_enabled {
                busy = radio.channel_activity().await.unwrap_or(false);
            }
            let now = now_ms();
            if !(busy && mesh.tx_defer_busy(now))
                && let Some(frame) = mesh.tx_take(now)
            {
                board.on_tx_start();
                if mesh.app.prefs.led_enabled {
                    board.tx_led(true);
                }
                let res = with_tx_watchdog(radio.transmit(frame.bytes(), frame.timeout_ms), || platform.feed_watchdog()).await;
                board.tx_led(false);
                board.on_tx_end();
                let _ = radio.start_rx();
                match res {
                    Ok(()) => mesh.tx_done(now_ms()),
                    Err(_) => mesh.tx_failed(now_ms()),
                }
                continue;
            }
        }

        let wake = mesh.next_wakeup().min(now + 50).max(now + 1);
        match select3(radio.wait_irq(), FRAMES_IN.receive(), Timer::at(Instant::from_millis(wake))).await {
            Either3::First(()) => match radio.read_rx() {
                Ok(RxEvent::Frame(f)) => mesh.on_rx_frame(now_ms(), &f.data[..f.len], f.snr, f.rssi),
                Ok(RxEvent::CrcError) => mesh.ctx.stats.n_recv_errors += 1,
                _ => {}
            },
            Either3::Second((link, frame)) => {
                reply_to = link;
                mesh.ctx.now = now_ms();
                // fetch the in-RAM boot/runtime log only when a CLI command may be asking for `log`
                let cli = frame.first() == Some(&meshcore::companion::CMD_RUN_CLI_COMMAND);
                if cli {
                    mesh.app.board.boot_log = board.boot_log();
                }
                // USB is at hand and BLE paired with a passkey; anyone on the LAN reaches TCP
                match link {
                    Link::Tcp => mesh.app.handle_open_frame(&mut mesh.ctx, &frame),
                    _ => mesh.app.handle_frame(&mut mesh.ctx, &frame),
                }
                if cli {
                    mesh.app.board.boot_log = String::new();
                }
            }
            Either3::Third(()) => {}
        }

        let now = now_ms();
        mesh.poll(now);

        // frames for the app: to every interface, no faster than the slowest one takes them (the
        // rest wait in the companion; the contact list is only produced as it drains)
        let tcp = TCP_CONNECTED.load(Ordering::Relaxed);
        let ble_app = BLE_CONNECTED.load(Ordering::Relaxed);
        while platform.usb_has_room()
            && (!ble_app || BLE_OUT.free_capacity() > 0)
            && (!tcp || TCP_OUT.free_capacity() > 0)
            && let Some(f) = mesh.app.take_frame()
        {
            // pushes (codes from 0x80) go to every app; replies (and a contact list in progress)
            // to the link of the latest request, so two apps do not see each other's answers
            let push = f.first().is_some_and(|c| *c >= 0x80);
            if push || reply_to == Link::Usb {
                platform.usb_write(&f);
            }
            if ble_app && (push || reply_to == Link::Ble) {
                let _ = BLE_OUT.try_send(f.clone());
            }
            if tcp && (push || reply_to == Link::Tcp) {
                let _ = TCP_OUT.try_send(f);
            }
        }
        if let Some(bonds) = BONDS_CHANGED.try_take() {
            comp_save(&store, CompBlob::Bonds, &bonds);
        }
        let pin = BLE_PASSKEY.load(Ordering::Relaxed);
        if pin != 0 {
            // the phone asks for the PIN on the screen: keep it lit while pairing, even in Manual/Off
            if !ui.screen_on(now) || !screen_lit {
                next_screen = 0;
            }
            ui.wake(now);
            manual_until = manual_until.max(now + SCREEN_ON_MS);
        }

        // a burst every 2 s; one cut short by a packet goes on in the next one
        if now >= next_noise {
            next_noise = now + NoiseFloor::INTERVAL_MS;
            if noise.measure(|| if radio.is_receiving().unwrap_or(true) { None } else { radio.rssi_inst().ok() }) {
                mesh.ctx.stats.noise_floor = noise.floor;
            }
        }
        if now >= next_batt {
            next_batt = now + 60_000;
            mesh.app.board.batt_mv = battery_mv(&mut board, mesh.app.prefs.adc_multiplier).await;
            mesh.app.board.mcu_temp_c = board.mcu_temp_c().await;
        }
        if now >= next_sensors {
            next_sensors = now + SENSOR_INTERVAL_MS;
            mesh.app.board.sensor_lpp = board.sensor_lpp().await;
        }

        let ble_state = match (links.ble && BLE_ENABLED.load(Ordering::Relaxed), ble_app) {
            (false, _) => BleState::Off,
            (true, false) => BleState::Waiting,
            (true, true) => BleState::Connected,
        };
        // the speaker sounds with or without a screen; the interface below only lights it
        let new_message = notify_new_messages(
            &mut board,
            mesh.app.messages_received,
            &mut messages_lit,
            mesh.app.prefs.buzzer_quiet,
        );
        if ui.enabled() {
            let new_mode = ScreenMode::from_code(mesh.app.prefs.screen_mode);
            if new_mode != screen_mode {
                screen_mode = new_mode;
                match screen_mode {
                    ScreenMode::Off => {
                        ui.sleep();
                        manual_until = 0;
                    }
                    ScreenMode::Auto => {
                        ui.wake(now);
                        next_screen = 0;
                    }
                    ScreenMode::Manual => {}
                }
            }
            ui.tick(now);
            let down = board.button_down();
            if screen_mode != ScreenMode::Off {
                if down && !button.is_down() {
                    ui.button_down(now);
                    manual_until = now + SCREEN_ON_MS;
                    next_screen = 0;
                }
                if let Some(intent) = button.poll(down, now) {
                    manual_until = now + SCREEN_ON_MS;
                    next_screen = 0;
                    match ui.press(intent, now) {
                        Some(Action::Advert) => {
                            let sent = mesh.app.advert(&mut mesh.ctx);
                            ui.alert(if sent { Alert::AdvertSent } else { Alert::AdvertFailed }, now);
                        }
                        Some(Action::ToggleBle) => {
                            let on = !BLE_ENABLED.load(Ordering::Relaxed);
                            BLE_ENABLED.store(on, Ordering::Relaxed);
                            ui.alert(if on { Alert::BleOn } else { Alert::BleOff }, now);
                        }
                        Some(Action::ToggleGps) => {
                            let on = !mesh.app.prefs.gps_enabled;
                            mesh.app.prefs.gps_enabled = on;
                            (mesh.app.effects.gps, mesh.app.effects.save_prefs) = (true, true);
                            ui.alert(if on { Alert::GpsOn } else { Alert::GpsOff }, now);
                        }
                        Some(Action::PowerOff) => mesh.app.effects.power_off = true,
                        Some(Action::Pull) => {
                            let done = if matches!(mesh.app.fw_state(), FwState::Ready { .. }) {
                                mesh.app.fw_install()
                            } else {
                                mesh.app.fw_check_now(&mesh.ctx, false)
                            };
                            if let Err(e) = done {
                                warn!("update: {e}");
                            }
                        }
                        Some(Action::ToggleUpdate) | None => {}
                    }
                }
            } else if matches!(button.poll(down, now), Some(ui::Intent::Act)) {
                // screen is off: do not turn unseen pages; a long press sends a zero-hop advert
                let _ = mesh.app.advert(&mut mesh.ctx);
            }
            if ui.page() == Page::Messages {
                messages_seen = mesh.app.messages_received;
            }
            // a new message lights a dark screen only in Auto mode
            if new_message {
                match screen_mode {
                    ScreenMode::Auto => {
                        ui.wake(now);
                        next_screen = 0;
                    }
                    ScreenMode::Manual => {
                        if (!board.always_on() && ui.screen_on(now)) || (board.always_on() && now < manual_until) {
                            next_screen = 0;
                        }
                    }
                    ScreenMode::Off => {}
                }
            }
            let show = match screen_mode {
                ScreenMode::Auto => ui.screen_on(now),
                ScreenMode::Manual => {
                    if board.always_on() {
                        now < manual_until || pin != 0
                    } else {
                        ui.screen_on(now)
                    }
                }
                ScreenMode::Off => pin != 0,
            };
            if !show {
                if screen_lit && (!board.always_on() || screen_mode == ScreenMode::Off) {
                    board.screen_off();
                    screen_lit = false;
                }
            } else if now >= next_screen {
                next_screen = now + 1000;
                let unread = mesh.app.messages_received.wrapping_sub(messages_seen);
                let view = build_view(&mut ui, &mesh, ble_state, fixed_pin, pin, unread, now);
                board.show_view(&view);
                screen_lit = true;
            }
        } else {
            // no interface: a long press of the button sends a zero-hop advert
            match (board.button_down(), button_down_at) {
                (true, None) => button_down_at = Some(now),
                (false, Some(t)) => {
                    button_down_at = None;
                    if now - t >= ADVERT_PRESS_MS {
                        mesh.app.advert(&mut mesh.ctx);
                    }
                }
                _ => {}
            }
        }

        // network: SNTP time, address for `get wifi.*`, the release server for the update store
        #[cfg(feature = "net")]
        {
            let (time, ip) = platform.poll_network(&mesh.app.prefs.fw_server);
            if let Some(t) = time {
                if t.abs_diff(mesh.ctx.current_time()) > 2 {
                    mesh.ctx.set_current_time(t);
                    mesh.app.timesync.note_set(&mesh.ctx, Clock::Approx, None);
                } else if mesh.app.timesync.clock() == Clock::Unknown {
                    // the clock kept across a reset was right: as good as SNTP's
                    mesh.app.timesync.note_set(&mesh.ctx, Clock::Approx, None);
                }
            }
            if links.tcp {
                mesh.app.board.wifi_ip = ip;
            }
            if let Some(s) = platform.fw_status() {
                mesh.app.board.fw_store = s;
            }
        }

        // GPS: the node's position, and now and then the clock, once the fix has held for a few
        // seconds (upstream `EnvironmentSensorManager`, `MicroNMEALocationProvider`)
        if mesh.app.gps_active() && now >= next_gps {
            next_gps = now + 1000;
            // the `gps` CLI reads the latest reading (fix or not) back off the board
            mesh.app.board.gps = gps::latest().map(gps_reading);
            match gps::latest().filter(|f| f.valid) {
                Some(fix) => {
                    gps_fix_secs += 1;
                    if now >= next_gps_position {
                        next_gps_position = now + mesh.app.prefs.gps_interval.max(1) as u64 * 1000;
                        mesh.app.set_gps_position(fix.lat, fix.lon, fix.alt_mm);
                    }
                    if gps_fix_secs > 2
                        && now >= next_gps_time
                        && let Some(t) = fix.time
                    {
                        next_gps_time = now + GPS_TIME_SYNC_MS;
                        mesh.ctx.set_current_time(t);
                        mesh.app.timesync.note_set(&mesh.ctx, Clock::Trusted, Some(Source::Gps));
                    }
                }
                None => gps_fix_secs = 0,
            }
        }

        // clock persistence
        let clock = mesh.ctx.current_time();
        let jumped = clock.abs_diff(last_clock) > 120;
        if clock != last_clock {
            platform.set_ram_clock(clock);
        }
        last_clock = clock;
        if now >= next_clock_save || jumped {
            next_clock_save = now + CLOCK_SAVE_INTERVAL_MS;
            comp_save(&store, CompBlob::Clock, &clock.to_le_bytes());
        }

        // side effects
        let fx = mesh.app.take_effects();
        if fx.save_prefs {
            comp_save(&store, CompBlob::Prefs, mesh.app.prefs.serialize().as_bytes());
        }
        if fx.save_channels {
            comp_save(&store, CompBlob::Channels, &mesh.app.channels_serialize());
        }
        if let Some(prv) = fx.save_identity {
            save_identity(&store, &prv);
        }
        contact_save.pending |= fx.save_contacts;
        contact_save.poll(now, fx.reboot || fx.power_off, || {
            store.as_ref().is_none_or(|s| s.borrow_mut().comp_log_append(&mesh.app.contacts_serialize()))
        });
        if let Some(params) = fx.apply_radio
            && radio.apply_params(params).is_ok()
        {
            mesh.ctx.radio = radio.params();
            let _ = radio.start_rx();
        }
        if let Some(dbm) = fx.tx_power {
            let _ = radio.set_tx_power(dbm);
        }
        if let Some(on) = fx.rx_boosted_gain {
            let _ = radio.set_rx_boosted_gain(on);
        }
        if let Some(on) = fx.fem_lna {
            board.set_lna(on);
        }
        if fx.gps {
            board.set_gps(mesh.app.gps_active());
            gps::clear();
            mesh.app.board.gps = None;
            gps_fix_secs = 0;
        }
        if fx.factory_reset
            && let Some(s) = &store
        {
            s.borrow_mut().comp_erase();
        }
        if fx.reboot {
            reboot_at = Some(now + 1000);
        }
        if fx.fw_rollback {
            if platform.rollback() {
                reboot_at = Some(now + 1000);
            } else {
                warn!("fw rollback: could not select the other slot");
            }
        }
        if fx.power_off {
            // Let the GNSS task stop its UART DMA while the power-off page is showing.
            board.set_gps(false);
            let _ = radio.sleep();
            comp_save(&store, CompBlob::Clock, &mesh.ctx.current_time().to_le_bytes());
            if ui.enabled() && (board.always_on() || screen_mode != ScreenMode::Off) {
                let mut view = build_view(&mut ui, &mesh, BleState::Off, None, 0, 0, now);
                view.body = Body::Off { name: mesh.app.prefs.node_name.clone() };
                (view.alert, view.pin) = (None, None);
                board.show_view(&view);
                Timer::after_millis(OFF_PAGE_MS).await;
            }
            // a button still down would turn the board on again at once
            while board.button_down() {
                platform.feed_watchdog();
                Timer::after_millis(50).await;
            }
            board.power_off();
            loop {
                Timer::after_secs(3600).await;
            }
        }
        if in_trial && now >= confirm_at {
            platform.confirm_trial();
            in_trial = false;
            mesh.app.board.fw_trial_until = None;
        }
        if now >= next_slot_poll {
            next_slot_poll = now + 5000;
            // the storage back in the slot: the firmware to go back to is gone
            if platform.poll_slot(mesh.app.ota.busy()) {
                contact_save.pending = true;
                mesh.app.board.fw_rollback = false;
            }
        }
        if reboot_at.is_some_and(|t| now >= t) {
            comp_save(&store, CompBlob::Clock, &mesh.ctx.current_time().to_le_bytes());
            platform.reboot();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A headless board: no interface (`ui_pages` is empty), buzzer optional.
    struct FakeBoard {
        buzzer: bool,
        beeps: u32,
    }

    impl FakeBoard {
        fn new(buzzer: bool) -> Self {
            Self { buzzer, beeps: 0 }
        }
    }

    impl Board for FakeBoard {
        fn manufacturer(&self) -> &str {
            "test"
        }

        fn release_board(&self) -> u8 {
            0
        }

        fn max_tx_power_dbm(&self) -> i8 {
            0
        }

        fn has_buzzer(&self) -> bool {
            self.buzzer
        }

        fn notify(&mut self, kind: Notify) {
            if kind == Notify::Message {
                self.beeps += 1;
            }
        }
    }

    #[test]
    fn headless_board_sounds_once_per_message_count_change() {
        let mut board = FakeBoard::new(true);
        let mut lit = 0;
        assert!(board.ui_pages().is_empty());

        assert!(!notify_new_messages(&mut board, 0, &mut lit, false));
        assert_eq!(board.beeps, 0);

        assert!(notify_new_messages(&mut board, 1, &mut lit, false));
        assert_eq!((board.beeps, lit), (1, 1));

        // polling again without a new message must not sound it twice
        assert!(!notify_new_messages(&mut board, 1, &mut lit, false));
        assert_eq!((board.beeps, lit), (1, 1));

        // several messages between polls: one alert, and the counter catches up
        assert!(notify_new_messages(&mut board, 3, &mut lit, false));
        assert_eq!((board.beeps, lit), (2, 3));
    }

    #[test]
    fn muted_messages_advance_without_sound_and_do_not_replay() {
        let mut board = FakeBoard::new(true);
        let mut lit = 0;

        assert!(notify_new_messages(&mut board, 2, &mut lit, true));
        assert_eq!((board.beeps, lit), (0, 2));

        // unmuting with no new message leaves the old ones silent
        assert!(!notify_new_messages(&mut board, 2, &mut lit, false));
        assert_eq!((board.beeps, lit), (0, 2));

        assert!(notify_new_messages(&mut board, 3, &mut lit, false));
        assert_eq!((board.beeps, lit), (1, 3));
    }

    #[test]
    fn board_without_buzzer_stays_quiet_but_counts() {
        let mut board = FakeBoard::new(false);
        let mut lit = 0;

        assert!(notify_new_messages(&mut board, 4, &mut lit, false));
        assert_eq!((board.beeps, lit), (0, 4));
    }
}
