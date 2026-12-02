//! Companion radio preferences (upstream `examples/companion_radio/NodePrefs.h`) and their
//! persistent text form (`key=value` lines, see [`crate::prefs`]).

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use crate::prefs::{ADVERT_LOC_NONE, NAME_MAX, ScreenMode, escape, unescape};
use crate::radio::RadioParams;
use crate::release::{Fingerprint, join_fingerprints, parse_fingerprints};
use crate::util::{Shortest, atof, atoi, atoi_signed, from_hex, to_hex, truncate_str};

pub const TELEM_MODE_DENY: u8 = 0;
/// Use the contact's flags.
pub const TELEM_MODE_ALLOW_FLAGS: u8 = 1;
pub const TELEM_MODE_ALLOW_ALL: u8 = 2;

/// Auto-add bits: overwrite the oldest non-favourite contact when full, then the contact types to
/// add when `manual_add_contacts` is on.
pub const AUTO_ADD_OVERWRITE_OLDEST: u8 = 1 << 0;
pub const AUTO_ADD_CHAT: u8 = 1 << 1;
pub const AUTO_ADD_REPEATER: u8 = 1 << 2;
pub const AUTO_ADD_ROOM_SERVER: u8 = 1 << 3;
pub const AUTO_ADD_SENSOR: u8 = 1 << 4;

pub const SCOPE_NAME_MAX: usize = 31;

#[derive(Clone, Debug, PartialEq)]
pub struct CompanionPrefs {
    pub airtime_factor: f32,
    pub node_name: String,
    pub node_lat: f64,
    pub node_lon: f64,
    pub radio: RadioParams,
    pub tx_power_dbm: i8,
    pub multi_acks: u8,
    pub manual_add_contacts: u8,
    pub telemetry_mode_base: u8,
    pub telemetry_mode_loc: u8,
    pub telemetry_mode_env: u8,
    pub rx_delay_base: f32,
    pub tx_delay_factor: f32,
    pub direct_tx_delay_factor: f32,
    /// BLE pairing PIN; 0 = the firmware picks one.
    pub ble_pin: u32,
    pub advert_loc_policy: u8,
    pub autoadd_config: u8,
    /// 0 = no limit, 1 = direct (0 hops), N = up to N-1 hops.
    pub autoadd_max_hops: u8,
    pub rx_boosted_gain: bool,
    pub radio_fem_rxgain: bool,
    pub path_hash_mode: u8,
    pub cad_enabled: bool,
    pub interference_threshold: u8,
    /// AGC reset interval in seconds / 4; 0 = off.
    pub agc_reset_interval: u8,
    /// Local (zero-hop) self-advert interval in minutes / 2 (`set advert.interval`, as a
    /// repeater's); 0 = off, the default.
    pub advert_interval: u8,
    /// Flood self-advert interval in hours (`set flood.advert.interval`); 0 = off, the default.
    pub flood_advert_interval: u8,
    /// Client repeat mode off (the default).
    pub disable_fwd: bool,
    pub default_scope_name: String,
    pub default_scope_key: [u8; 16],
    /// The time zone, hours east of UTC, fractions for the half- and quarter-hour zones (upstream
    /// keeps it a float since 1.18): the clock on the screen runs by it. The node's clock and
    /// everything on the air stay UTC.
    pub tz_offset: f32,
    /// The clock on the screen's home page (`set ui.show_clock 1`, as upstream); off by default,
    /// so an e-paper home page never ticks.
    pub ui_show_clock: bool,
    /// Wi-Fi station for the TCP companion interface.
    #[cfg(feature = "net")]
    pub wifi_ssid: String,
    #[cfg(feature = "net")]
    pub wifi_pwd: String,
    #[cfg(feature = "net")]
    pub wifi_enabled: bool,
    /// The GPS receiver on (boards that have one); off by default, as upstream.
    pub gps_enabled: bool,
    /// Seconds between GPS position updates; 0 = every second.
    pub gps_interval: u32,
    /// Battery reading calibration (`set adc.multiplier`, the `adc_multiplier` custom variable,
    /// as a repeater's) on boards that take one; 0 = the board's own.
    pub adc_multiplier: f32,
    /// Round-trip manual paths (`set rtpath on`): a path the app sets for a contact also goes to
    /// the contact, reversed, so its replies come back direct. Off by default.
    pub round_trip_path: bool,
    /// Anti-storm guards (`set flood.guard on`, custom var `flood_guard`): deduplicate incoming
    /// `TXT_TYPE_PEER_DATA` retries, rate-limit flood `PATH+ACK` replies, and protect fresh short
    /// paths from being overwritten by longer detours. Off by default.
    pub flood_guard: bool,
    /// Fingerprints of the root keys whose signed releases this device installs (see
    /// [`crate::release`]); none = unsigned updates are accepted.
    pub ota_roots: Vec<Fingerprint>,
    /// Fingerprints of the owner keys one of which must sign a release too (`fw.owner`, custom
    /// variable `fw_owner`); none = the root's signature is enough.
    pub ota_owners: Vec<Fingerprint>,
    /// What this node does about updates by itself (`fw.auto`, see [`crate::fwshare`] and
    /// `crate::fwstate::mode`): from the release server over Wi-Fi, else from a neighbouring
    /// repeater. Only with a pinned root. Off by default.
    pub fw_mode: u8,
    /// Host of the release server, asked while the node is on Wi-Fi (plain HTTP: what it serves
    /// is signed).
    #[cfg(feature = "net")]
    pub fw_server: String,
    /// Public key prefix of the repeater to ask, over LoRa even with Wi-Fi; empty = the release
    /// server, else the best repeater heard directly.
    pub fw_source: Vec<u8>,
    /// The release channel followed (`release::channel`): stable by default.
    pub fw_channel: u8,
    /// What this node does about network time (`time_sync`, `crate::timesync::Mode`): it takes
    /// beacons by default, and sends nothing.
    pub time_sync: u8,
    /// The time server's keys; none = the built-in ones (`crate::timesync::TIME_KEYS`).
    pub time_keys: Vec<[u8; 32]>,
    /// The gateway that last answered, asked first after a boot.
    pub time_gateway: String,
    /// The speaker is silent (`set buzzer off`, the `buzzer` custom variable): the board still has
    /// it, and marks nothing with it. On by default: a board may have no speaker soldered, and
    /// nobody is woken by a chirp they did not ask for.
    pub buzzer_quiet: bool,
    /// How the screen wakes (`set screen auto|manual|off`, the `screen` custom variable).
    pub screen_mode: u8,
    /// Software-controlled status/TX LEDs enabled (`set led on|off`, the `led` custom variable);
    /// on by default.
    pub led_enabled: bool,
}

impl Default for CompanionPrefs {
    /// Defaults of upstream `companion_radio` built for Heltec V4.
    fn default() -> Self {
        Self {
            airtime_factor: 1.0,
            node_name: String::new(), // the key prefix in hex, set at start-up
            node_lat: 0.0,
            node_lon: 0.0,
            radio: RadioParams::default(),
            tx_power_dbm: 10, // Heltec V4: SX1262 at 10 dBm -> ~22 dBm after the FEM PA
            multi_acks: 0,
            manual_add_contacts: 0,
            telemetry_mode_base: TELEM_MODE_DENY,
            telemetry_mode_loc: TELEM_MODE_DENY,
            telemetry_mode_env: TELEM_MODE_DENY,
            rx_delay_base: 0.0,
            tx_delay_factor: 0.5,
            direct_tx_delay_factor: 0.2,
            ble_pin: 0,
            advert_loc_policy: ADVERT_LOC_NONE,
            autoadd_config: 0,
            autoadd_max_hops: 0,
            rx_boosted_gain: true,
            radio_fem_rxgain: false, // the V4.3 KCT8103L LNA hears better bypassed (#6); upstream: on
            path_hash_mode: 0,
            cad_enabled: false,
            interference_threshold: 0,
            agc_reset_interval: 0,
            advert_interval: 0,
            flood_advert_interval: 0,
            disable_fwd: true,
            default_scope_name: String::new(),
            default_scope_key: [0; 16],
            tz_offset: 0.0,
            ui_show_clock: false,
            #[cfg(feature = "net")]
            wifi_ssid: String::new(),
            #[cfg(feature = "net")]
            wifi_pwd: String::new(),
            #[cfg(feature = "net")]
            wifi_enabled: true,
            gps_enabled: false,
            gps_interval: 0,
            adc_multiplier: 0.0,
            round_trip_path: false,
            flood_guard: false,
            ota_roots: crate::release::default_roots(),
            ota_owners: Vec::new(),
            fw_mode: crate::fwstate::mode::OFF,
            #[cfg(feature = "net")]
            fw_server: "nw.ommesh.ru".into(),
            fw_source: Vec::new(),
            fw_channel: 0,
            time_sync: crate::timesync::Mode::Listen.code(),
            time_keys: Vec::new(),
            time_gateway: String::new(),
            buzzer_quiet: true, // a board may have no speaker soldered: silent until asked
            screen_mode: ScreenMode::Auto.code(),
            led_enabled: true,
        }
    }
}

impl CompanionPrefs {
    /// Clamp values into the ranges upstream accepts (`MyMesh::begin`).
    pub fn sanitize(&mut self, max_tx_power: i8) {
        self.rx_delay_base = self.rx_delay_base.clamp(0.0, 20.0);
        self.tx_delay_factor = self.tx_delay_factor.clamp(0.0, 2.0);
        self.direct_tx_delay_factor = self.direct_tx_delay_factor.clamp(0.0, 2.0);
        // `set dutycycle 1` stores an airtime factor of 99.
        self.airtime_factor = self.airtime_factor.clamp(0.0, 99.0);
        self.radio.freq_mhz = self.radio.freq_mhz.clamp(150.0, 2500.0);
        self.radio.bw_khz = self.radio.bw_khz.clamp(7.8, 500.0);
        self.radio.sf = self.radio.sf.clamp(5, 12);
        self.radio.cr = self.radio.cr.clamp(5, 8);
        self.tx_power_dbm = self.tx_power_dbm.clamp(-9, max_tx_power);
        self.path_hash_mode = self.path_hash_mode.min(2);
        self.autoadd_max_hops = self.autoadd_max_hops.min(64);
        self.node_name = truncate_str(&self.node_name, NAME_MAX);
        self.default_scope_name = truncate_str(&self.default_scope_name, SCOPE_NAME_MAX);
        self.gps_interval = self.gps_interval.min(86_400);
        self.adc_multiplier = self.adc_multiplier.clamp(0.0, 10.0);
        self.advert_interval = self.advert_interval.min(120); // 240 minutes / 2
        self.flood_advert_interval = self.flood_advert_interval.min(168);
    }

    pub fn is_repeat_enabled(&self) -> bool {
        !self.disable_fwd
    }

    pub fn serialize(&self) -> String {
        let mut s = String::new();
        let b = |v: bool| if v { 1 } else { 0 };
        let _ = writeln!(s, "af={}", Shortest(self.airtime_factor));
        let _ = writeln!(s, "name={}", escape(&self.node_name));
        let _ = writeln!(s, "lat={}", Shortest(self.node_lat));
        let _ = writeln!(s, "lon={}", Shortest(self.node_lon));
        let _ = writeln!(s, "freq={}", Shortest(self.radio.freq_mhz));
        let _ = writeln!(s, "bw={}", Shortest(self.radio.bw_khz));
        let _ = writeln!(s, "sf={}", self.radio.sf);
        let _ = writeln!(s, "cr={}", self.radio.cr);
        let _ = writeln!(s, "tx={}", self.tx_power_dbm);
        let _ = writeln!(s, "multi_ack={}", self.multi_acks);
        let _ = writeln!(s, "man_add={}", self.manual_add_contacts);
        let _ = writeln!(s, "tel_base={}", self.telemetry_mode_base);
        let _ = writeln!(s, "tel_loc={}", self.telemetry_mode_loc);
        let _ = writeln!(s, "tel_env={}", self.telemetry_mode_env);
        let _ = writeln!(s, "rxdelay={}", Shortest(self.rx_delay_base));
        let _ = writeln!(s, "f_txdelay={}", Shortest(self.tx_delay_factor));
        let _ = writeln!(s, "d_txdelay={}", Shortest(self.direct_tx_delay_factor));
        let _ = writeln!(s, "pin={}", self.ble_pin);
        let _ = writeln!(s, "adv_loc={}", self.advert_loc_policy);
        let _ = writeln!(s, "auto_add={}", self.autoadd_config);
        let _ = writeln!(s, "auto_max={}", self.autoadd_max_hops);
        let _ = writeln!(s, "rxgain={}", b(self.rx_boosted_gain));
        let _ = writeln!(s, "fem_rxgain={}", b(self.radio_fem_rxgain));
        let _ = writeln!(s, "hash_mode={}", self.path_hash_mode);
        let _ = writeln!(s, "cad={}", b(self.cad_enabled));
        let _ = writeln!(s, "int_thr={}", self.interference_threshold);
        let _ = writeln!(s, "agc_int={}", self.agc_reset_interval);
        let _ = writeln!(s, "adv_int={}", self.advert_interval);
        let _ = writeln!(s, "f_adv_int={}", self.flood_advert_interval);
        let _ = writeln!(s, "disable_fwd={}", b(self.disable_fwd));
        let _ = writeln!(s, "defs_nm={}", escape(&self.default_scope_name));
        let _ = writeln!(s, "defs_key={}", to_hex(&self.default_scope_key));
        let _ = writeln!(s, "tz_offset={}", Shortest(self.tz_offset));
        let _ = writeln!(s, "ui_show_clock={}", b(self.ui_show_clock));
        #[cfg(feature = "net")]
        {
            let _ = writeln!(s, "wifi_ssid={}", escape(&self.wifi_ssid));
            let _ = writeln!(s, "wifi_pwd={}", escape(&self.wifi_pwd));
            let _ = writeln!(s, "wifi_enabled={}", b(self.wifi_enabled));
            let _ = writeln!(s, "fw_server={}", escape(&self.fw_server));
        }
        let _ = writeln!(s, "gps={}", b(self.gps_enabled));
        let _ = writeln!(s, "gps_int={}", self.gps_interval);
        let _ = writeln!(s, "adc_mult={}", Shortest(self.adc_multiplier));
        let _ = writeln!(s, "rt_path={}", b(self.round_trip_path));
        let _ = writeln!(s, "flood_guard={}", b(self.flood_guard));
        let _ = writeln!(s, "ota_root={}", join_fingerprints(&self.ota_roots, ","));
        let _ = writeln!(s, "ota_owner={}", join_fingerprints(&self.ota_owners, ","));
        let _ = writeln!(s, "fw_mode={}", self.fw_mode);
        let _ = writeln!(s, "fw_source={}", crate::util::to_hex(&self.fw_source));
        let _ = writeln!(s, "fw_channel={}", self.fw_channel);
        let _ = writeln!(s, "time_sync={}", self.time_sync);
        let _ = writeln!(s, "time_keys={}", crate::prefs::join_keys(&self.time_keys));
        let _ = writeln!(s, "time_gateway={}", self.time_gateway);
        let _ = writeln!(s, "buzzer_quiet={}", b(self.buzzer_quiet));
        let _ = writeln!(s, "screen={}", self.screen_mode);
        let _ = writeln!(s, "led={}", b(self.led_enabled));
        s
    }

    pub fn deserialize(text: &str, max_tx_power: i8) -> Self {
        let mut p = Self::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let u8v = || atoi(v).min(255) as u8;
            let flag = || atoi(v) != 0;
            match k {
                "af" => p.airtime_factor = atof(v) as f32,
                "name" => p.node_name = unescape(v),
                "lat" => p.node_lat = atof(v),
                "lon" => p.node_lon = atof(v),
                "freq" => p.radio.freq_mhz = atof(v) as f32,
                "bw" => p.radio.bw_khz = atof(v) as f32,
                "sf" => p.radio.sf = u8v(),
                "cr" => p.radio.cr = u8v(),
                "tx" => p.tx_power_dbm = atoi_signed(v).clamp(-128, 127) as i8,
                "multi_ack" => p.multi_acks = u8v(),
                "man_add" => p.manual_add_contacts = u8v(),
                "tel_base" => p.telemetry_mode_base = u8v(),
                "tel_loc" => p.telemetry_mode_loc = u8v(),
                "tel_env" => p.telemetry_mode_env = u8v(),
                "rxdelay" => p.rx_delay_base = atof(v) as f32,
                "f_txdelay" => p.tx_delay_factor = atof(v) as f32,
                "d_txdelay" => p.direct_tx_delay_factor = atof(v) as f32,
                "pin" => p.ble_pin = atoi(v),
                "adv_loc" => p.advert_loc_policy = u8v(),
                "auto_add" => p.autoadd_config = u8v(),
                "auto_max" => p.autoadd_max_hops = u8v(),
                "rxgain" => p.rx_boosted_gain = flag(),
                "fem_rxgain" => p.radio_fem_rxgain = flag(),
                "hash_mode" => p.path_hash_mode = u8v(),
                "cad" => p.cad_enabled = flag(),
                "int_thr" => p.interference_threshold = u8v(),
                "agc_int" => p.agc_reset_interval = u8v(),
                "adv_int" => p.advert_interval = u8v(),
                "f_adv_int" => p.flood_advert_interval = u8v(),
                "disable_fwd" => p.disable_fwd = flag(),
                "defs_nm" => p.default_scope_name = unescape(v),
                "defs_key" => {
                    let mut key = [0u8; 16];
                    if from_hex(&mut key, v) {
                        p.default_scope_key = key;
                    }
                }
                "tz_offset" => p.tz_offset = (atof(v) as f32).clamp(-12.0, 14.0),
                "ui_show_clock" => p.ui_show_clock = atoi(v) != 0,
                #[cfg(feature = "net")]
                "wifi_ssid" => p.wifi_ssid = unescape(v),
                #[cfg(feature = "net")]
                "wifi_pwd" => p.wifi_pwd = unescape(v),
                #[cfg(feature = "net")]
                "wifi_enabled" => p.wifi_enabled = flag(),
                "gps" => p.gps_enabled = flag(),
                "gps_int" => p.gps_interval = atoi(v),
                "adc_mult" => p.adc_multiplier = atof(v) as f32,
                "rt_path" => p.round_trip_path = flag(),
                "flood_guard" => p.flood_guard = flag(),
                "ota_root" => p.ota_roots = parse_fingerprints(v).unwrap_or_default(),
                "ota_owner" => p.ota_owners = parse_fingerprints(v).unwrap_or_default(),
                // `fw_pull` before the rename, with the same numbers (on = download, auto = install)
                "fw_mode" | "fw_pull" => p.fw_mode = u8v().min(crate::fwstate::mode::INSTALL),
                "fw_channel" => p.fw_channel = u8v().min(1),
                #[cfg(feature = "net")]
                "fw_server" => p.fw_server = unescape(v),
                "fw_source" => {
                    let mut key = alloc::vec![0u8; (v.len() / 2).min(32)];
                    let hex = &v[..key.len() * 2];
                    if from_hex(&mut key, hex) {
                        p.fw_source = key;
                    }
                }
                "time_sync" => p.time_sync = crate::timesync::Mode::from_code(u8v()).code(),
                "time_keys" => p.time_keys = crate::prefs::parse_keys(v).unwrap_or_default(),
                "time_gateway" => p.time_gateway = v.into(),
                "buzzer_quiet" => p.buzzer_quiet = flag(),
                "screen" => p.screen_mode = ScreenMode::from_code(u8v()).code(),
                "led" => p.led_enabled = flag(),
                _ => {}
            }
        }
        p.sanitize(max_tx_power);
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut p = CompanionPrefs {
            node_name: "Карман \\ 2".into(),
            default_scope_name: "omsk".into(),
            default_scope_key: [7; 16],
            tz_offset: -5.75,
            ui_show_clock: true,
            fw_server: "server.lan:8095".into(),
            screen_mode: ScreenMode::Manual.code(),
            led_enabled: false,
            flood_guard: true,
            ..Default::default()
        };
        p.radio.freq_mhz = 869.525;
        p.tx_power_dbm = -3;
        assert_eq!(p, CompanionPrefs::deserialize(&p.serialize(), 22));
    }
}
