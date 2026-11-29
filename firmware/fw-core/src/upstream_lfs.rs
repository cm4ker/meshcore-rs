//! Read-only migration from upstream C++ MeshCore's nRF52840 `InternalFS` (Adafruit LittleFS v1,
//! `0xED000..0xF4000`, 128-byte blocks).
//!
//! When a Pro Micro or Heltec T114 is switched from upstream C++ firmware to `meshcore-rs` over
//! BLE DFU (or a plain UF2 without `tools/provision`), our `DATA_REGION` (`0xDA000..0xEA000`) is
//! empty while upstream's LittleFS at `0xED000..0xF4000` still holds `/_main.id`, `/prefs.json`
//! (or legacy `/com_prefs`), and `/s_contacts`. Reading them once on first boot preserves the
//! node's identity, radio settings, passwords, coordinates, ADC calibration, and ACL without
//! modifying `0xED000..0xF4000` (so rolling back to upstream keeps working too).
//!
//! Everything here is cold one-shot boot code: placed in `.mcrs` on ARM with `#[cold]` and
//! `#[inline(never)]` so it does not inflate `repeater_app::run` or shift `.text` addresses.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use meshcore::identity::LocalIdentity;
use meshcore::prefs::NodePrefs;
use meshcore::{PRV_KEY_SIZE, PUB_KEY_SIZE};

const LFS_TYPE_REG: u8 = 0x11;
const LFS_TYPE_SUPERBLOCK: u8 = 0x2E;
const LFS_MAGIC: &[u8; 8] = b"littlefs";
const DEFAULT_BLOCK_SIZE: usize = 128;

/// Repeater state extracted from upstream's `InternalFS`.
#[derive(Debug)]
pub struct UpstreamRepeater {
    pub identity: Option<LocalIdentity>,
    pub prefs: Option<NodePrefs>,
    pub acl: Option<Vec<u8>>,
}

/// Software CRC-32 used by LittleFS v1 (`lfs_util.c`).
#[cold]
#[inline(never)]
#[cfg_attr(target_arch = "arm", unsafe(link_section = ".mcrs"))]
fn lfs_crc(mut crc: u32, data: &[u8]) -> u32 {
    const RTABLE: [u32; 16] = [
        0x0000_0000, 0x1DB7_1064, 0x3B6E_20C8, 0x26D9_30AC,
        0x76DC_4190, 0x6B6B_51F4, 0x4DB2_6158, 0x5005_713C,
        0xEDB8_8320, 0xF00F_9344, 0xD6D6_A3E8, 0xCB61_B38C,
        0x9B64_C2B0, 0x86D3_D2D4, 0xA00A_E278, 0xBDBD_F21C,
    ];
    for &b in data {
        crc = (crc >> 4) ^ RTABLE[((crc ^ (b as u32)) & 0xF) as usize];
        crc = (crc >> 4) ^ RTABLE[((crc ^ ((b >> 4) as u32)) & 0xF) as usize];
    }
    crc
}

#[inline]
fn u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

#[inline]
fn f32_le(b: &[u8], off: usize) -> f32 {
    f32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

#[inline]
fn f64_le(b: &[u8], off: usize) -> f64 {
    f64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

/// Pure-integer finiteness check so Cortex-M4F never pulls in soft-float `__aeabi_dcmpun`.
#[inline]
fn is_finite_f64(v: f64) -> bool {
    (v.to_bits() & 0x7FF0_0000_0000_0000) != 0x7FF0_0000_0000_0000
}

#[inline]
fn is_finite_f32(v: f32) -> bool {
    (v.to_bits() & 0x7F80_0000) != 0x7F80_0000
}

/// Minimal read-only LittleFS v1 reader over a memory-mapped flash slice.
pub struct LfsV1<'a> {
    flash: &'a [u8],
    block_size: usize,
    block_count: usize,
    root: [u32; 2],
}

struct DirBlock<'a> {
    data: &'a [u8],
    size: usize,
    has_tail: bool,
    tail: [u32; 2],
}

impl<'a> LfsV1<'a> {
    #[cold]
    #[inline(never)]
    #[cfg_attr(target_arch = "arm", unsafe(link_section = ".mcrs"))]
    pub fn mount(flash: &'a [u8]) -> Option<Self> {
        let mut fs = Self {
            flash,
            block_size: DEFAULT_BLOCK_SIZE,
            block_count: flash.len() / DEFAULT_BLOCK_SIZE,
            root: [0, 0],
        };
        if fs.block_count < 4 {
            return None;
        }
        let sb = fs.fetch_dir([0, 1])?;
        // Superblock entry sits immediately after the 16-byte dir header:
        // [type 1][elen 1][alen 1][nlen 1][root 8][block_size 4][block_count 4][version 4][magic 8]
        if sb.size < 16 + 32 + 4 {
            return None;
        }
        let e = &sb.data[16..];
        if (e[0] & 0x7F) != LFS_TYPE_SUPERBLOCK || &e[24..32] != LFS_MAGIC {
            return None;
        }
        let root = [u32_le(e, 4), u32_le(e, 8)];
        let block_size = u32_le(e, 12) as usize;
        let block_count = u32_le(e, 16) as usize;
        let version = u32_le(e, 20);
        if (version >> 16) != 1 || block_size < 64 || block_size > 4096 || !block_size.is_power_of_two() {
            return None;
        }
        if block_count < 4 || block_size.checked_mul(block_count)? > flash.len() {
            return None;
        }
        fs.block_size = block_size;
        fs.block_count = block_count;
        fs.root = root;
        Some(fs)
    }

    #[cold]
    #[cfg_attr(target_arch = "arm", unsafe(link_section = ".mcrs"))]
    fn block(&self, idx: u32) -> Option<&'a [u8]> {
        let i = idx as usize;
        if i >= self.block_count {
            return None;
        }
        let off = i * self.block_size;
        self.flash.get(off..off + self.block_size)
    }

    #[cold]
    #[inline(never)]
    #[cfg_attr(target_arch = "arm", unsafe(link_section = ".mcrs"))]
    fn fetch_dir(&self, pair: [u32; 2]) -> Option<DirBlock<'a>> {
        let mut best: Option<(u32, DirBlock<'a>)> = None;
        for b in pair {
            let Some(data) = self.block(b) else { continue };
            let rev = u32_le(data, 0);
            let raw_size = u32_le(data, 4);
            let tail = [u32_le(data, 8), u32_le(data, 12)];
            let size = (raw_size & 0x7FFF_FFFF) as usize;
            if size < 20 || size > self.block_size {
                continue;
            }
            if lfs_crc(0xFFFF_FFFF, &data[..size]) != 0 {
                continue;
            }
            if let Some((best_rev, _)) = &best
                && (rev.wrapping_sub(*best_rev) as i32) < 0
            {
                continue;
            }
            best = Some((rev, DirBlock { data, size, has_tail: (raw_size & 0x8000_0000) != 0, tail }));
        }
        best.map(|(_, d)| d)
    }

    /// Read a file from the root directory (`name` without leading `/`).
    #[cold]
    #[inline(never)]
    #[cfg_attr(target_arch = "arm", unsafe(link_section = ".mcrs"))]
    pub fn read_file(&self, name: &str) -> Option<Vec<u8>> {
        let target = name.trim_start_matches('/').as_bytes();
        let mut pair = self.root;
        for _ in 0..self.block_count {
            let dir = self.fetch_dir(pair)?;
            let limit = dir.size - 4;
            let mut off = 16usize;
            while off + 12 <= limit {
                let etype = dir.data[off];
                let elen = dir.data[off + 1] as usize;
                let alen = dir.data[off + 2] as usize;
                let nlen = dir.data[off + 3] as usize;
                let entry_size = 4 + elen + alen + nlen;
                if entry_size < 12 || off + entry_size > limit {
                    break;
                }
                let name_start = off + 4 + elen + alen;
                let ename = &dir.data[name_start..name_start + nlen];
                if (etype & 0x7F) == LFS_TYPE_REG && ename == target {
                    let head = u32_le(dir.data, off + 4);
                    let size = u32_le(dir.data, off + 8);
                    return self.read_ctz(head, size);
                }
                off += entry_size;
            }
            if !dir.has_tail {
                break;
            }
            pair = dir.tail;
        }
        None
    }

    #[cold]
    #[inline(never)]
    #[cfg_attr(target_arch = "arm", unsafe(link_section = ".mcrs"))]
    fn read_ctz(&self, head: u32, size: u32) -> Option<Vec<u8>> {
        if size == 0 {
            return Some(Vec::new());
        }
        if size as usize > self.flash.len() {
            return None;
        }
        let max_idx = ctz_index(self.block_size as u32, size - 1);
        if max_idx as usize >= self.block_count {
            return None;
        }
        // Walk backwards from the head block (max_idx) to block 0 using pointer[0] (always prev).
        let mut blocks = vec![0u32; max_idx as usize + 1];
        let mut cur = head;
        for k in (0..=max_idx as usize).rev() {
            let blk = self.block(cur)?;
            blocks[k] = cur;
            if k > 0 {
                cur = u32_le(blk, 0);
            }
        }
        let mut out = Vec::with_capacity(size as usize);
        let mut left = size as usize;
        for (k, &b) in blocks.iter().enumerate() {
            let blk = self.block(b)?;
            let skip = if k == 0 { 0 } else { 4 * (k.trailing_zeros() as usize + 1) };
            if skip >= self.block_size {
                return None;
            }
            let payload = &blk[skip..self.block_size];
            let take = left.min(payload.len());
            out.extend_from_slice(&payload[..take]);
            left -= take;
        }
        (left == 0).then_some(out)
    }
}

/// LittleFS v1 `lfs_ctz_index`: index of the CTZ block holding byte `off`.
#[inline]
fn ctz_index(block_size: u32, off: u32) -> u32 {
    let b = block_size - 8;
    let i = off / b;
    if i == 0 {
        return 0;
    }
    (off - 4 * ((i - 1).count_ones() + 2)) / b
}

/// Extract repeater identity, prefs, and ACL from an upstream LittleFS v1 flash image.
/// Returns `None` if no valid LittleFS v1 filesystem (or none of the expected files) is present.
#[cold]
#[inline(never)]
#[cfg_attr(target_arch = "arm", unsafe(link_section = ".mcrs"))]
pub fn migrate_repeater(flash: &[u8], default_tx_dbm: i8) -> Option<UpstreamRepeater> {
    let fs = LfsV1::mount(flash)?;
    let identity = fs.read_file("_main.id").and_then(|d| parse_identity(&d));
    let prefs = fs
        .read_file("prefs.json")
        .and_then(|d| parse_prefs_json(&d, default_tx_dbm))
        .or_else(|| fs.read_file("com_prefs").and_then(|d| parse_com_prefs(&d, default_tx_dbm)));
    let acl = fs.read_file("s_contacts").filter(|d| !d.is_empty() && d.len() % 136 == 0);
    if identity.is_none() && prefs.is_none() && acl.is_none() {
        return None;
    }
    Some(UpstreamRepeater { identity, prefs, acl })
}

#[cold]
#[inline(never)]
#[cfg_attr(target_arch = "arm", unsafe(link_section = ".mcrs"))]
fn parse_identity(data: &[u8]) -> Option<LocalIdentity> {
    // Upstream `LocalIdentity::writeTo(Stream&)` writes `[pub_key 32][prv_key 64]`.
    if data.len() < PUB_KEY_SIZE + PRV_KEY_SIZE {
        return None;
    }
    let pub_key = &data[..PUB_KEY_SIZE];
    let prv: [u8; PRV_KEY_SIZE] = data[PUB_KEY_SIZE..PUB_KEY_SIZE + PRV_KEY_SIZE].try_into().ok()?;
    if !LocalIdentity::validate_private_key(&prv) {
        return None;
    }
    let id = LocalIdentity::from_private_key(&prv);
    (id.pub_key()[..] == *pub_key).then_some(id)
}

#[cold]
#[inline(never)]
#[cfg_attr(target_arch = "arm", unsafe(link_section = ".mcrs"))]
fn skip_ws(bytes: &[u8], i: &mut usize) {
    while *i < bytes.len() && matches!(bytes[*i], b' ' | b'\t' | b'\r' | b'\n') {
        *i += 1;
    }
}

/// Scan a quoted JSON string starting at `bytes[*i] == b'"'`, appending unescaped bytes to `out`.
#[cold]
#[inline(never)]
#[cfg_attr(target_arch = "arm", unsafe(link_section = ".mcrs"))]
fn scan_json_string(bytes: &[u8], i: &mut usize, out: &mut Vec<u8>) -> bool {
    out.clear();
    if bytes.get(*i) != Some(&b'"') {
        return false;
    }
    *i += 1;
    while *i < bytes.len() {
        let c = bytes[*i];
        *i += 1;
        if c == b'"' {
            return true;
        }
        if c == b'\\' {
            let Some(&esc) = bytes.get(*i) else { return false };
            *i += 1;
            out.push(match esc {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                other => other,
            });
        } else {
            out.push(c);
        }
    }
    false
}

const SEC_ROOT: u8 = 0;
const SEC_RADIO: u8 = 1;
const SEC_GPS: u8 = 2;
const SEC_POWER: u8 = 3;
const SEC_REPEAT: u8 = 4;
const SEC_ROOM: u8 = 5;
const SEC_SKIP: u8 = 0xFF;

/// Map `(section_id, upstream_json_key)` -> `NodePrefs::deserialize` key.
/// Reuses `NodePrefs::deserialize` (already in the firmware) instead of duplicating 34 parsers.
#[cold]
#[cfg_attr(target_arch = "arm", unsafe(link_section = ".mcrs"))]
fn map_json_key(sec: u8, key: &str) -> Option<&'static str> {
    const TABLE: &[(u8, &str, &str)] = &[
        (SEC_ROOT, "name", "name"),
        (SEC_ROOT, "pass", "password"),
        (SEC_ROOT, "guest", "guest_password"),
        (SEC_ROOT, "owner", "owner_info"),
        (SEC_ROOT, "adv_int", "advert_interval"),
        (SEC_ROOT, "f_adv_int", "flood_advert_interval"),
        (SEC_ROOT, "lat", "lat"),
        (SEC_ROOT, "lon", "lon"),
        (SEC_RADIO, "freq", "freq"),
        (SEC_RADIO, "bw", "bw"),
        (SEC_RADIO, "sf", "sf"),
        (SEC_RADIO, "cr", "cr"),
        (SEC_RADIO, "cad", "cad"),
        (SEC_RADIO, "int_thr", "int_thr"),
        (SEC_RADIO, "rxgain", "rxgain"),
        (SEC_RADIO, "fem_rxgain", "fem_rxgain"),
        (SEC_RADIO, "tx", "tx"),
        (SEC_RADIO, "af", "af"),
        (SEC_RADIO, "rxdelay", "rxdelay"),
        (SEC_RADIO, "f_txdelay", "f_txdelay"),
        (SEC_RADIO, "d_txdelay", "d_txdelay"),
        (SEC_RADIO, "agc_int", "agc_int"),
        (SEC_RADIO, "hash_mode", "hash_mode"),
        (SEC_RADIO, "multi_ack", "multi_ack"),
        (SEC_GPS, "en", "gps"),
        (SEC_GPS, "adv_loc", "advert_loc_policy"),
        (SEC_POWER, "adc_mult", "adc_mult"),
        (SEC_POWER, "pwr_sav_en", "powersaving"),
        (SEC_REPEAT, "disable", "disable_fwd"),
        (SEC_REPEAT, "f_max", "flood_max"),
        (SEC_REPEAT, "f_max_uns", "flood_max_unscoped"),
        (SEC_REPEAT, "f_max_adv", "flood_max_advert"),
        (SEC_REPEAT, "loop", "loop_detect"),
        (SEC_ROOM, "rd_only", "allow_read_only"),
    ];
    TABLE.iter().find(|&&(s, k, _)| s == sec && k == key).map(|&(_, _, dst)| dst)
}

/// Parse upstream `ConfigSerializer` `/prefs.json` (unquoted or quoted keys, nested `{...}`).
#[cold]
#[inline(never)]
#[cfg_attr(target_arch = "arm", unsafe(link_section = ".mcrs"))]
pub fn parse_prefs_json(data: &[u8], default_tx_dbm: i8) -> Option<NodePrefs> {
    let text = core::str::from_utf8(data).ok()?;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    skip_ws(bytes, &mut i);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;

    let mut kv = String::new();
    let mut depth: u8 = 0;
    let mut sec: u8 = SEC_ROOT;
    let mut any = false;
    let mut saw_tx = false;
    let mut key_buf = Vec::new();
    let mut val_buf = Vec::new();

    while i < bytes.len() {
        skip_ws(bytes, &mut i);
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b',' => {
                i += 1;
                continue;
            }
            b'}' => {
                i += 1;
                if depth == 0 {
                    break;
                }
                depth -= 1;
                if depth == 0 {
                    sec = SEC_ROOT;
                }
                continue;
            }
            _ => {}
        }

        let key: &str = if bytes[i] == b'"' {
            if !scan_json_string(bytes, &mut i, &mut key_buf) {
                return None;
            }
            core::str::from_utf8(&key_buf).ok()?
        } else {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if i == start {
                return None;
            }
            &text[start..i]
        };

        skip_ws(bytes, &mut i);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        i += 1;
        skip_ws(bytes, &mut i);
        if i >= bytes.len() {
            return None;
        }

        if bytes[i] == b'{' {
            i += 1;
            if depth >= 4 {
                return None;
            }
            if depth == 0 {
                sec = match key {
                    "radio" => SEC_RADIO,
                    "gps" => SEC_GPS,
                    "power" => SEC_POWER,
                    "repeat" => SEC_REPEAT,
                    "room" => SEC_ROOM,
                    _ => SEC_SKIP,
                };
            }
            depth += 1;
            continue;
        }

        let quoted = bytes[i] == b'"';
        let val: &str = if quoted {
            if !scan_json_string(bytes, &mut i, &mut val_buf) {
                return None;
            }
            core::str::from_utf8(&val_buf).unwrap_or("")
        } else {
            let start = i;
            while i < bytes.len() && !matches!(bytes[i], b',' | b'}' | b' ' | b'\t' | b'\r' | b'\n') {
                i += 1;
            }
            &text[start..i]
        };

        if depth <= 1
            && let Some(dst) = map_json_key(sec, key)
        {
            if dst == "tx" {
                saw_tx = true;
            }
            kv.push_str(dst);
            kv.push('=');
            if !quoted && val == "true" {
                kv.push('1');
            } else if !quoted && val == "false" {
                kv.push('0');
            } else {
                for ch in val.chars() {
                    match ch {
                        '\\' => kv.push_str("\\\\"),
                        '\n' => kv.push_str("\\n"),
                        '\r' => kv.push_str("\\r"),
                        _ => kv.push(ch),
                    }
                }
            }
            kv.push('\n');
        }
        any = true;
    }

    if !any {
        return None;
    }
    let mut prefs = NodePrefs::deserialize(&kv);
    if !saw_tx {
        prefs.tx_power_dbm = default_tx_dbm;
    }
    Some(prefs)
}

#[cold]
#[inline(never)]
#[cfg_attr(target_arch = "arm", unsafe(link_section = ".mcrs"))]
fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// Fallback parser for legacy binary `/com_prefs` (`CommonCLI::loadPrefsInt`).
#[cold]
#[inline(never)]
#[cfg_attr(target_arch = "arm", unsafe(link_section = ".mcrs"))]
pub fn parse_com_prefs(d: &[u8], default_tx_dbm: i8) -> Option<NodePrefs> {
    if d.len() < 120 {
        return None;
    }
    let mut p = NodePrefs { tx_power_dbm: default_tx_dbm, ..Default::default() };
    let af = f32_le(d, 0);
    if is_finite_f32(af) {
        p.airtime_factor = af;
    }
    p.node_name = cstr(&d[4..36]);
    let lat = f64_le(d, 40);
    let lon = f64_le(d, 48);
    if is_finite_f64(lat) && is_finite_f64(lon) {
        p.node_lat = lat;
        p.node_lon = lon;
    }
    p.password = cstr(&d[56..72]);
    let freq = f32_le(d, 72);
    if is_finite_f32(freq) {
        p.radio.freq_mhz = freq;
    }
    p.tx_power_dbm = d[76] as i8;
    p.disable_fwd = d[77] != 0;
    p.advert_interval = d[78];
    let rx_delay = f32_le(d, 80);
    if is_finite_f32(rx_delay) {
        p.rx_delay_base = rx_delay;
    }
    let tx_delay = f32_le(d, 84);
    if is_finite_f32(tx_delay) {
        p.tx_delay_factor = tx_delay;
    }
    p.guest_password = cstr(&d[88..104]);
    let d_tx_delay = f32_le(d, 104);
    if is_finite_f32(d_tx_delay) {
        p.direct_tx_delay_factor = d_tx_delay;
    }
    p.radio.sf = d[112];
    p.radio.cr = d[113];
    p.allow_read_only = d[114] != 0;
    p.multi_acks = d[115];
    let bw = f32_le(d, 116);
    if is_finite_f32(bw) {
        p.radio.bw_khz = bw;
    }
    if d.len() >= 127 {
        p.agc_reset_interval = d[120];
        p.path_hash_mode = d[121];
        p.loop_detect = d[122];
        p.flood_max = d[124];
        p.flood_advert_interval = d[125];
        p.interference_threshold = d[126];
    }
    if d.len() >= 170 {
        p.powersaving_enabled = d[152] != 0;
        p.gps_enabled = d[156] != 0;
        p.advert_loc_policy = d[161];
        p.discovery_mod_timestamp = u32_le(d, 162);
        let mult = f32_le(d, 166);
        if is_finite_f32(mult) && (0.0..=10.0).contains(&mult) {
            p.adc_multiplier = mult;
        }
    }
    if d.len() >= 290 {
        p.owner_info = cstr(&d[170..290]);
    }
    if d.len() >= 295 {
        p.rx_boosted_gain = d[290] != 0;
        p.flood_max_unscoped = d[291];
        p.flood_max_advert = d[292];
        p.radio_fem_rxgain = d[293] != 0;
        p.cad_enabled = d[294] != 0;
    }
    p.sanitize();
    Some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_upstream_prefs_json() {
        let json = br#"{name:"Test-Bogoslovka",pass:"bogtest123",guest:"guest456",owner:"TestOwner",adv_int:60,f_adv_int:6,lat:55.123456,lon:73.654321,radio:{freq:869.525,bw:62.5,sf:7,cr:5,cad:0,int_thr:0,rxgain:1,fem_rxgain:0,fem_txgain:0,tx:18,af:1.0,rxdelay:0.0,f_txdelay:0.5,d_txdelay:0.3,agc_int:0,hash_mode:0,multi_ack:0},bridge:{en:0,delay:500,src:0,baud:115200,ch:1,secret:""},gps:{en:0,int:0,adv_loc:2},repeat:{disable:0,f_max:64,f_max_uns:64,f_max_adv:8,loop:1},room:{rd_only:0},power:{adc_mult:1.789,pwr_sav_en:0}}"#;
        let p = parse_prefs_json(json, 22).unwrap();
        assert_eq!(p.node_name, "Test-Bogoslovka");
        assert_eq!(p.password, "bogtest123");
        assert_eq!(p.guest_password, "guest456");
        assert_eq!(p.owner_info, "TestOwner");
        assert_eq!(p.advert_interval, 60);
        assert_eq!(p.flood_advert_interval, 6);
        assert!((p.node_lat - 55.123456).abs() < 1e-6);
        assert!((p.node_lon - 73.654321).abs() < 1e-6);
        assert!((p.radio.freq_mhz - 869.525).abs() < 1e-4);
        assert!((p.radio.bw_khz - 62.5).abs() < 1e-4);
        assert_eq!(p.radio.sf, 7);
        assert_eq!(p.radio.cr, 5);
        assert_eq!(p.tx_power_dbm, 18);
        assert!((p.adc_multiplier - 1.789).abs() < 1e-4);
        assert_eq!(p.advert_loc_policy, 2);
    }

    #[test]
    fn empty_erased_flash_returns_none() {
        let erased = vec![0xFFu8; 0x7000];
        assert!(LfsV1::mount(&erased).is_none());
        assert!(migrate_repeater(&erased, 22).is_none());
    }

    #[test]
    fn real_upstream_lfs_dump_if_present() {
        // Optional local fixture from backups/promicro-wan10-2026-11-01 (not committed to git).
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../backups/promicro-wan10-2026-11-01");
        let dump_path = dir.join("upstream-lfs-0xED000.bin");
        let Ok(dump) = std::fs::read(&dump_path) else {
            return;
        };
        let fs = LfsV1::mount(&dump).expect("mount real upstream InternalFS dump");
        for (lfs_name, ref_file) in [
            ("_main.id", "lfs__main.id"),
            ("prefs.json", "lfs_prefs.json"),
            ("com_prefs", "lfs_com_prefs"),
            ("s_contacts", "lfs_s_contacts"),
        ] {
            if let Ok(expected) = std::fs::read(dir.join(ref_file)) {
                let actual = fs.read_file(lfs_name).expect(lfs_name);
                assert_eq!(actual, expected, "mismatch on {lfs_name}");
            }
        }
        let mig = migrate_repeater(&dump, 22).expect("migrate real dump");
        assert!(mig.identity.is_some());
        assert!(mig.prefs.is_some());
        assert!(mig.acl.is_some());
    }
}
