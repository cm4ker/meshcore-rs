//! GPS receivers that report NMEA 0183 sentences over a serial line (the T-Echo's L76K, most
//! modules on other boards): the sentences' parser, and the latest reading, which the board's
//! serial task publishes and the companion reads.

use core::cell::Cell;

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::Instant;
use meshcore::gps::GpsReading;
use meshcore::rtc::DEFAULT_EPOCH;
use meshcore::util::epoch_to_datetime;

/// A reading older than this is stale: the receiver stopped talking.
const FRESH_MS: u64 = 5000;
/// Longest sentence kept (upstream's MicroNMEA buffer); NMEA's own limit is 82 characters.
const LINE_MAX: usize = 100;

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Fix {
    /// The receiver has a position (the latest GGA or RMC said so).
    pub valid: bool,
    /// Millionths of a degree.
    pub lat: i32,
    pub lon: i32,
    /// Millimetres above sea level.
    pub alt_mm: i32,
    /// Used for the position.
    pub satellites: u8,
    /// Seen, of all constellations.
    pub in_view: u8,
    /// In view and heard: the receiver reports a signal-to-noise ratio for them.
    pub heard: u8,
    /// The strongest of those signals, in dB-Hz (0: none heard).
    pub best_snr: u8,
    /// UTC in seconds since 1970. The parser supplies it only from a complete valid RMC;
    /// [`latest`] keeps that coherent UTC available until the RMC's own freshness deadline.
    pub time: Option<u32>,
}

/// The latest diagnostic sample and the position confirmed by a completed GPS acquisition.
#[derive(Clone, Copy)]
pub struct PeriodicFix {
    latest: Option<GpsReading>,
    confirmed_position: Option<(i32, i32)>,
}

impl PeriodicFix {
    pub const EMPTY: Self = Self { latest: None, confirmed_position: None };

    pub fn record(&mut self, reading: GpsReading) {
        self.latest = Some(reading);
        if reading.valid {
            self.confirmed_position = Some((reading.lat, reading.lon));
        }
    }

    pub fn latest(&self) -> Option<GpsReading> {
        self.latest
    }

    pub fn confirmed_position(&self) -> Option<(i32, i32)> {
        self.confirmed_position
    }
}

/// One constellation's satellites, from its GSV sentences.
#[derive(Clone, Copy)]
struct Sky {
    talker: [u8; 2],
    in_view: u8,
    /// Heard, and the strongest signal, over the latest complete round of sentences.
    heard: u8,
    best_snr: u8,
    /// The round under way: GSV lists four satellites a sentence.
    heard_now: u8,
    best_now: u8,
}

/// Turns the receiver's bytes into readings, from the sentences that carry the position and
/// time (GGA, RMC) and the satellites in view (GSV), of any constellation (`$GP`, `$GN`, `$BD`...).
pub struct Nmea {
    line: [u8; LINE_MAX],
    len: usize,
    fix: Fix,
    last_rmc: Option<Option<u32>>,
    /// Satellites by constellation (talker), from the GSV sentences of each.
    sky: [Sky; 6],
}

impl Default for Nmea {
    fn default() -> Self {
        Self::new()
    }
}

impl Nmea {
    pub const fn new() -> Self {
        Self {
            line: [0; LINE_MAX],
            len: 0,
            fix: Fix { valid: false, lat: 0, lon: 0, alt_mm: 0, satellites: 0, in_view: 0, heard: 0, best_snr: 0, time: None },
            last_rmc: None,
            sky: [Sky { talker: [0; 2], in_view: 0, heard: 0, best_snr: 0, heard_now: 0, best_now: 0 }; 6],
        }
    }

    /// The most recent reading returned by [`Self::push`] was a valid RMC with UTC, an invalid
    /// RMC, or another sentence (`Some(Some(epoch))`, `Some(None)`, or `None` respectively).
    pub fn last_rmc(&self) -> Option<Option<u32>> {
        self.last_rmc
    }

    /// One byte from the receiver; an intact GGA, RMC or GSV sentence ending with it updates the
    /// reading, and returns it.
    pub fn push(&mut self, b: u8) -> Option<Fix> {
        match b {
            b'$' => {
                self.line[0] = b;
                self.len = 1;
            }
            b'\r' | b'\n' => {
                let len = core::mem::take(&mut self.len);
                if len > 0 && self.sentence(len) {
                    return Some(self.fix);
                }
            }
            _ if self.len > 0 && self.len < LINE_MAX => {
                self.line[self.len] = b;
                self.len += 1;
            }
            _ => self.len = 0, // too long: drop it
        }
        None
    }

    /// `$<talker><type>,<fields>*<checksum>` in `line[..len]`: true if it updated the reading.
    fn sentence(&mut self, len: usize) -> bool {
        let copy = self.line;
        let line = &copy[..len];
        let Some(star) = line.iter().rposition(|&c| c == b'*') else {
            return false;
        };
        let body = &line[1..star];
        let sum = body.iter().fold(0u8, |a, c| a ^ c);
        if hex_byte(&line[star + 1..]) != Some(sum) || body.len() < 5 {
            return false;
        }
        let mut fields = body.split(|&c| c == b',');
        let id = fields.next().unwrap_or_default();
        let (talker, kind) = id.split_at(id.len().saturating_sub(3));
        let mut f: [&[u8]; 20] = [&[]; 20];
        for (slot, field) in f.iter_mut().zip(fields) {
            *slot = field;
        }
        self.last_rmc = match kind {
            // time, lat, N/S, lon, E/W, quality, satellites, HDOP, altitude, M, ...
            b"GGA" => {
                self.fix.valid = matches!(f[5], [b'1'..=b'5', ..]);
                self.position(f[1], f[2], f[3], f[4]);
                if let Some(n) = number(f[6], 0) {
                    self.fix.satellites = n.clamp(0, 255) as u8;
                }
                if let Some(mm) = number(f[8], 3) {
                    self.fix.alt_mm = mm.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
                }
                None
            }
            // time, status, lat, N/S, lon, E/W, speed, course, date, ...
            b"RMC" => {
                self.fix.valid = f[1] == b"A";
                self.position(f[2], f[3], f[4], f[5]);
                let utc = if self.fix.valid && talker.len() == 2 && line[star + 1..].len() == 2 {
                    rmc_utc(f[0], f[8])
                } else {
                    None
                };
                Some(utc)
            }
            // messages, this message, satellites in view, then per satellite: id, elevation,
            // azimuth, SNR (empty while not heard); NMEA 4.1 adds a signal id at the end
            b"GSV" => {
                let (Ok(talker), Some(n)) = (<[u8; 2]>::try_from(talker), number(f[2], 0)) else {
                    return false;
                };
                let slot = match self.sky.iter().position(|s| s.talker == talker) {
                    Some(i) => Some(i),
                    None => self.sky.iter().position(|s| s.talker == [0; 2]),
                };
                if let Some(i) = slot {
                    let s = &mut self.sky[i];
                    s.talker = talker;
                    s.in_view = n.clamp(0, 255) as u8;
                    if f[1] == b"1" {
                        (s.heard_now, s.best_now) = (0, 0);
                    }
                    for snr in f[3..].chunks(4).filter_map(|sat| number(sat.get(3)?, 0)).filter(|&snr| snr > 0) {
                        s.heard_now = s.heard_now.saturating_add(1);
                        s.best_now = s.best_now.max(snr.min(99) as u8);
                    }
                    if f[1] == f[0] {
                        (s.heard, s.best_snr) = (s.heard_now, s.best_now);
                    }
                }
                let sum = |by: fn(&Sky) -> u8| self.sky.iter().map(|s| by(s) as u32).sum::<u32>().min(255) as u8;
                self.fix.in_view = sum(|s| s.in_view);
                self.fix.heard = sum(|s| s.heard);
                self.fix.best_snr = self.sky.iter().map(|s| s.best_snr).max().unwrap_or(0);
                None
            }
            _ => return false,
        };
        // UTC comes only from the RMC that carried both its time and date. A GGA has no date, so
        // pairing it with a date cached from an earlier RMC would mix sentences (and at midnight
        // report the previous day); keeping the cached time would also let later GGA/GSV updates
        // re-report it as fresh.
        self.fix.time = self.last_rmc.flatten();
        true
    }

    fn position(&mut self, lat: &[u8], ns: &[u8], lon: &[u8], ew: &[u8]) {
        if let (Some(lat), Some(lon)) = (degrees(lat), degrees(lon)) {
            self.fix.lat = if ns == b"S" { -lat } else { lat };
            self.fix.lon = if ew == b"W" { -lon } else { lon };
        }
    }
}

fn hex_byte(s: &[u8]) -> Option<u8> {
    let digit = |c: u8| (c as char).to_digit(16);
    match s {
        [h, l, ..] => Some((digit(*h)? * 16 + digit(*l)?) as u8),
        _ => None,
    }
}

/// A decimal number with `scale` digits kept after the point, as an integer: "120.5" with
/// scale 3 is 120500.
fn number(s: &[u8], scale: u32) -> Option<i64> {
    let (neg, s) = match s {
        [b'-', rest @ ..] => (true, rest),
        _ => (false, s),
    };
    let (int, frac) = match s.iter().position(|&c| c == b'.') {
        Some(p) => (&s[..p], &s[p + 1..]),
        None => (s, &[][..]),
    };
    if int.is_empty() || !int.iter().chain(frac).all(u8::is_ascii_digit) || int.len() > 12 {
        return None;
    }
    let mut v = int.iter().fold(0i64, |a, c| a * 10 + (c - b'0') as i64);
    for k in 0..scale as usize {
        v = v * 10 + frac.get(k).map_or(0, |c| (c - b'0') as i64);
    }
    Some(if neg { -v } else { v })
}

/// `ddmm.mmmm` or `dddmm.mmmm` in millionths of a degree.
fn degrees(s: &[u8]) -> Option<i32> {
    let v = number(s, 6)?; // minutes x 10^6, with the degrees x 100 above them
    let (deg, min) = (v / 100_000_000, v % 100_000_000);
    (deg <= 180 && min < 60_000_000).then(|| (deg * 1_000_000 + min / 60) as i32)
}

/// `hhmmss.ss` in seconds since midnight.
fn time_of_day(s: &[u8]) -> Option<u32> {
    let v = number(s, 0)? as u32;
    let (h, m, sec) = (v / 10_000, v / 100 % 100, v % 100);
    (s.len() >= 6 && h < 24 && m < 60 && sec < 61).then_some(h * 3600 + m * 60 + sec)
}

/// `ddmmyy` (21st century) in days since 1970.
fn date(s: &[u8]) -> Option<u32> {
    if s.len() != 6 {
        return None;
    }
    let v = number(s, 0)? as u32;
    let (d, m, y) = (v / 10_000, v / 100 % 100, 2000 + v % 100);
    if !(1..=31).contains(&d) || !(1..=12).contains(&m) {
        return None;
    }
    // days from the civil date (H. Hinnant's algorithm), years counted from March
    let y = if m <= 2 { y - 1 } else { y };
    let (era, yoe) = (y / 400, y % 400);
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Parse UTC only from the time and date in a single RMC.
fn rmc_utc(time: &[u8], day: &[u8]) -> Option<u32> {
    let (hms, suffix) = time.split_at_checked(6)?;
    let fraction_valid = match suffix {
        [] => true,
        [b'.', digits @ ..] => !digits.is_empty() && digits.iter().all(u8::is_ascii_digit),
        _ => false,
    };
    if !fraction_valid || !hms.iter().all(u8::is_ascii_digit) || &hms[4..] == b"60" || !day.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let epoch = date(day)? * 86_400 + time_of_day(hms)?;
    // The loose date parser normalizes dates such as April 31 into the following month.
    let (_, _, actual_day, _, _, _) = epoch_to_datetime(epoch);
    (number(&day[..2], 0)? as u32 == actual_day).then_some(epoch)
}

/// Acquire trusted GPS time once per receive session.
#[derive(Default)]
pub struct RmcLock {
    candidate: Option<RmcRun>,
    locked: bool,
}

struct RmcRun {
    first_epoch: u32,
    last_epoch: u32,
    first_ms: u64,
    last_ms: u64,
}

impl RmcLock {
    /// Consume the latest RMC update and return the UTC epoch on acquisition.
    pub fn observe(&mut self, update: Option<Option<u32>>, now_ms: u64) -> Option<u32> {
        const MAX_GAP_MS: u64 = 2_500;
        const STABLE_SECS: u32 = 3;

        if self.locked {
            return None;
        }
        let sample = update?;
        let Some(epoch) = sample.filter(|&t| t >= DEFAULT_EPOCH) else {
            self.candidate = None;
            return None;
        };
        if let Some(run) = &mut self.candidate {
            if epoch == run.last_epoch {
                return None; // A duplicate confirms no passage of time.
            }
            if now_ms.checked_sub(run.last_ms).is_some_and(|gap| gap <= MAX_GAP_MS)
                && (1..=2).contains(&epoch.saturating_sub(run.last_epoch))
            {
                run.last_epoch = epoch;
                run.last_ms = now_ms;
                if now_ms - run.first_ms >= u64::from(STABLE_SECS) * 1_000 && epoch - run.first_epoch >= STABLE_SECS {
                    self.locked = true;
                    return Some(epoch);
                }
                return None;
            }
        }
        self.candidate = Some(RmcRun { first_epoch: epoch, last_epoch: epoch, first_ms: now_ms, last_ms: now_ms });
        None
    }
}

/// Diagnostics and coherent RMC time have independent freshness deadlines. A GGA/GSV burst
/// must neither hide a recent RMC from the main loop nor make an old RMC look fresh again.
#[derive(Clone, Copy)]
struct LatestFix {
    reading: Option<(Fix, u64)>,
    rmc: Option<(u32, u64)>,
}

impl LatestFix {
    const EMPTY: Self = Self { reading: None, rmc: None };

    fn publish_at(&mut self, fix: Fix, rmc: Option<Option<u32>>, now: u64) {
        self.reading = Some((fix, now));
        if let Some(utc) = rmc {
            // An invalid RMC clears UTC, including status A with malformed time/date.
            self.rmc = utc.map(|utc| (utc, now));
        }
    }

    fn latest_at(&self, now: u64) -> Option<Fix> {
        let (mut fix, _) = self.reading.filter(|(_, at)| now.saturating_sub(*at) < FRESH_MS)?;
        fix.time = self.rmc.filter(|(_, at)| now.saturating_sub(*at) < FRESH_MS).map(|(utc, _)| utc);
        Some(fix)
    }

    fn clear(&mut self) {
        *self = Self::EMPTY;
    }
}

static LATEST: Mutex<CriticalSectionRawMutex, Cell<LatestFix>> = Mutex::new(Cell::new(LatestFix::EMPTY));

/// From the board's serial task: a new reading and its [`Nmea::last_rmc`] classification.
pub fn publish(fix: Fix, rmc: Option<Option<u32>>) {
    let now = Instant::now().as_millis();
    LATEST.lock(|l| {
        let mut latest = l.get();
        latest.publish_at(fix, rmc, now);
        l.set(latest);
    });
}

/// The receiver went off: forget its readings.
pub fn clear() {
    LATEST.lock(|l| {
        let mut latest = l.get();
        latest.clear();
        l.set(latest);
    });
}

/// The latest reading, if the receiver is talking. A recent RMC's UTC stays available through
/// later GGA/GSV readings, then expires with the RMC rather than with the diagnostics.
pub fn latest() -> Option<Fix> {
    let now = Instant::now().as_millis();
    LATEST.lock(|l| l.get().latest_at(now))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsuccessful_periodic_search_keeps_the_last_confirmed_position() {
        let mut fixes = PeriodicFix::EMPTY;
        let searching = GpsReading { lat: 12, lon: 34, in_view: 3, ..Default::default() };
        fixes.record(searching);
        assert_eq!(fixes.confirmed_position(), None);
        assert_eq!(fixes.latest(), Some(searching));

        let first = GpsReading { valid: true, lat: 55_021_000, lon: 73_409_000, ..Default::default() };
        fixes.record(first);
        assert_eq!(fixes.confirmed_position(), Some((first.lat, first.lon)));

        // A later acquisition publishes diagnostics but times out without a confirmed reading.
        fixes.record(searching);
        assert_eq!(fixes.latest(), Some(searching));
        assert_eq!(fixes.confirmed_position(), Some((first.lat, first.lon)));

        let second = GpsReading { lat: -33_500_000, lon: -58_500_000, ..first };
        fixes.record(second);
        assert_eq!(fixes.confirmed_position(), Some((second.lat, second.lon)));
    }

    fn feed(nmea: &mut Nmea, text: &str) -> Option<Fix> {
        text.bytes().fold(None, |last, b| nmea.push(b).or(last))
    }

    #[test]
    fn position_time_and_satellites() {
        let mut n = Nmea::new();
        let rmc = "$GNRMC,123519.00,A,5501.2345,N,07324.5678,E,0.02,,231026,,,A*5A\r\n";
        let fix = feed(&mut n, rmc).unwrap();
        assert!(fix.valid);
        assert_eq!((fix.lat, fix.lon), (55_020_575, 73_409_463));
        assert_eq!(fix.time, Some(1_792_758_919));
        let gga = "$GNGGA,123519.00,5501.2345,N,07324.5678,E,1,08,0.9,120.5,M,46.9,M,,*7C\r\n";
        let fix = feed(&mut n, gga).unwrap();
        assert_eq!((fix.satellites, fix.alt_mm), (8, 120_500));

        let south_west = "$GNRMC,000001.00,A,3330.0000,S,05830.0000,W,0.0,,010125,,,A*6A\r\n";
        let fix = feed(&mut n, south_west).unwrap();
        assert_eq!((fix.lat, fix.lon), (-33_500_000, -58_500_000));
        assert_eq!(fix.time, Some(1_735_689_601));
    }

    fn rmc(n: &mut Nmea, time: &str, status: &str, date: &str) -> Fix {
        let line = format!("$GNRMC,{time},{status},5501.2345,N,07324.5678,E,0.02,,{date},,,A*00");
        feed(n, &with_checksum(&line)).unwrap()
    }

    #[test]
    fn rmc_time_requires_a_valid_status_and_both_fields_on_the_same_sentence() {
        let mut n = Nmea::new();
        let valid = rmc(&mut n, "123519.00", "A", "231026");
        assert_eq!(n.last_rmc(), Some(valid.time));
        for (time, status, date) in [
            ("123520", "V", "231026"),
            ("123520", "A", ""),
            ("", "A", "231026"),
            ("123520", "A", "230026"),
            ("123520", "A", "310426"),
            ("123520", "A", "290225"),
            ("123520", "A", "001026"),
            ("250520", "A", "231026"),
            ("125960", "A", "231026"),
            ("123520.", "A", "231026"),
            ("123520.1x", "A", "231026"),
            ("0123520", "A", "231026"),
        ] {
            rmc(&mut n, time, status, date);
            assert_eq!(n.last_rmc(), Some(None), "{time},{status},{date}");
        }
        let leap_day = rmc(&mut n, "000000", "A", "290224");
        assert_eq!(n.last_rmc(), Some(Some(1_709_164_800)));
        assert_eq!(leap_day.time, Some(1_709_164_800));
    }

    #[test]
    fn only_rmc_updates_report_utc_and_their_own_date_at_midnight() {
        let mut n = Nmea::new();
        let last = rmc(&mut n, "235959.50", "A", "311226").time.unwrap();
        assert_eq!(n.last_rmc(), Some(Some(last)));

        let gsv = with_checksum("$GPGSV,1,1,01,01,40,083,46*00");
        assert_eq!(feed(&mut n, &gsv).unwrap().time, None);
        assert_eq!(n.last_rmc(), None);
        let gga = with_checksum("$GNGGA,000000,5501.2345,N,07324.5678,E,1,08,0.9,120.5,M,46.9,M,,*00");
        assert_eq!(feed(&mut n, &gga).unwrap().time, None);
        assert_eq!(n.last_rmc(), None);

        rmc(&mut n, "000000", "A", "010127");
        assert_eq!(n.last_rmc(), Some(Some(last + 1)));
    }

    #[test]
    fn midnight_rmc_followed_by_gga_does_not_mix_dates() {
        let mut n = Nmea::new();
        // 2026-11-30 23:59:59 UTC.
        let last = rmc(&mut n, "235959.00", "A", "301126");
        assert!(last.valid);
        assert_eq!(last.time, Some(1_796_083_199));

        // The next second arrives in a GGA, which has no date: it must not be dated with the
        // previous RMC's date (that used to report 2026-11-30 00:00:00, 86_399 s in the past).
        let gga = with_checksum("$GNGGA,000000,5501.2345,N,07324.5678,E,1,09,0.8,130.5,M,46.9,M,,*00");
        let fix = feed(&mut n, &gga).unwrap();
        assert!(fix.valid);
        assert_eq!(fix.time, None);
        assert_eq!((fix.lat, fix.lon), (55_020_575, 73_409_463));
        assert_eq!((fix.alt_mm, fix.satellites), (130_500, 9));

        // The next RMC carries its own date, so midnight advances by exactly one second.
        let next = rmc(&mut n, "000000.00", "A", "011226");
        assert_eq!(next.time, Some(1_796_083_200));
    }

    #[test]
    fn gga_time_without_a_date_never_becomes_utc() {
        let mut n = Nmea::new();
        let gga = with_checksum("$GNGGA,000000,5501.2345,N,07324.5678,E,1,07,0.9,120.5,M,46.9,M,,*00");
        let fix = feed(&mut n, &gga).unwrap();
        assert!(fix.valid);
        assert_eq!(fix.time, None);
        assert_eq!((fix.alt_mm, fix.satellites), (120_500, 7));

        // The RMC that follows supplies both its own time and date.
        let first_rmc = rmc(&mut n, "235959.00", "A", "301126");
        assert_eq!(first_rmc.time, Some(1_796_083_199));
    }

    #[test]
    fn invalid_or_incomplete_rmc_clears_the_reported_time() {
        let mut n = Nmea::new();
        let valid = rmc(&mut n, "235959.00", "A", "301126");
        assert_eq!(valid.time, Some(1_796_083_199));
        assert_eq!(n.last_rmc(), Some(Some(1_796_083_199)));

        for (time, status, date) in [
            ("235959.00", "V", "301126"), // invalid status
            ("235959.00", "A", ""),       // no date
            ("", "A", "301126"),          // no time
            ("235959.00", "A", "311126"), // April/November 31 normalizes: rejected
            ("235960.00", "A", "301126"), // leap-second form rejected
            ("235959.00", "A", "30112"),  // truncated date
        ] {
            let fix = rmc(&mut n, time, status, date);
            assert_eq!(fix.time, None, "{time},{status},{date}");
            assert_eq!(n.last_rmc(), Some(None), "{time},{status},{date}");
        }

        // A later valid RMC reports a fresh time instead of reviving the old one.
        let next = rmc(&mut n, "000000.00", "A", "011226");
        assert_eq!(next.time, Some(1_796_083_200));
    }

    #[test]
    fn gga_and_gsv_diagnostics_do_not_refresh_an_old_rmc_time() {
        let mut n = Nmea::new();
        let first_rmc = rmc(&mut n, "235959.00", "A", "301126");
        assert!(first_rmc.time.is_some());

        let gga = with_checksum("$GNGGA,000000,5501.2345,N,07324.5678,E,1,08,0.9,120.5,M,46.9,M,,*00");
        let fix = feed(&mut n, &gga).unwrap();
        assert_eq!(fix.time, None);
        assert!(fix.valid);
        assert_eq!((fix.lat, fix.lon, fix.alt_mm, fix.satellites), (55_020_575, 73_409_463, 120_500, 8));

        let gsv = with_checksum("$GPGSV,1,1,02,01,40,083,46,05,54,157,30*00");
        let fix = feed(&mut n, &gsv).unwrap();
        assert_eq!(fix.time, None);
        assert_eq!((fix.in_view, fix.heard, fix.best_snr), (2, 2, 46));
        // Position, altitude, satellite counts and fix validity survive the diagnostics.
        assert!(fix.valid);
        assert_eq!((fix.lat, fix.lon, fix.alt_mm, fix.satellites), (55_020_575, 73_409_463, 120_500, 8));
        assert_eq!(n.last_rmc(), None);
    }

    #[test]
    fn latest_keeps_a_recent_rmc_time_through_diagnostics_and_expires_it() {
        let mut latest = LatestFix::EMPTY;
        let mut n = Nmea::new();
        let rmc_fix = rmc(&mut n, "235959.00", "A", "301126");
        latest.publish_at(rmc_fix, n.last_rmc(), 0);

        let gga = with_checksum("$GNGGA,000000,5501.2345,N,07324.5678,E,1,08,0.9,120.5,M,46.9,M,,*00");
        let gga_fix = feed(&mut n, &gga).unwrap();
        latest.publish_at(gga_fix, n.last_rmc(), 10);
        let gsv = with_checksum("$GPGSV,1,1,02,01,40,083,46,05,54,157,30*00");
        latest.publish_at(feed(&mut n, &gsv).unwrap(), n.last_rmc(), 20);
        let fix = latest.latest_at(30).unwrap();
        assert_eq!(fix.time, Some(1_796_083_199), "RMC survives the UART burst before the main loop polls");
        assert_eq!((fix.alt_mm, fix.satellites, fix.in_view, fix.heard), (120_500, 8, 2, 2));

        // Fresh diagnostics must not extend the RMC's deadline, including its exact boundary.
        latest.publish_at(gga_fix, None, FRESH_MS - 1);
        assert_eq!(latest.latest_at(FRESH_MS - 1).unwrap().time, Some(1_796_083_199));
        latest.publish_at(gga_fix, None, FRESH_MS);
        assert_eq!(latest.latest_at(FRESH_MS).unwrap().time, None);

        // A new coherent RMC renews UTC; silence then expires the entire reading.
        let next = rmc(&mut n, "000004.00", "A", "011226");
        latest.publish_at(next, n.last_rmc(), FRESH_MS);
        assert_eq!(latest.latest_at(FRESH_MS).unwrap().time, Some(1_796_083_204));
        assert!(latest.latest_at(2 * FRESH_MS).is_none());
    }

    #[test]
    fn invalid_and_malformed_rmc_clear_cached_utc_immediately() {
        for (time, status, date) in [("000000", "V", "011226"), ("000000", "A", "01122"), ("", "A", "011226")] {
            let mut latest = LatestFix::EMPTY;
            let mut n = Nmea::new();
            let good = rmc(&mut n, "235959", "A", "301126");
            latest.publish_at(good, n.last_rmc(), 0);
            assert!(latest.latest_at(0).unwrap().time.is_some());

            let bad = rmc(&mut n, time, status, date);
            assert_eq!(n.last_rmc(), Some(None));
            latest.publish_at(bad, n.last_rmc(), 1);
            assert_eq!(latest.latest_at(1).unwrap().time, None, "{time},{status},{date}");

            // A valid GGA cannot revive the time rejected by the RMC.
            let gga = with_checksum("$GNGGA,000000,5501.2345,N,07324.5678,E,1,08,0.9,120.5,M,46.9,M,,*00");
            latest.publish_at(feed(&mut n, &gga).unwrap(), n.last_rmc(), 2);
            assert!(latest.latest_at(2).unwrap().valid);
            assert_eq!(latest.latest_at(2).unwrap().time, None);
        }
    }

    #[test]
    fn clearing_latest_drops_both_diagnostics_and_rmc_time() {
        let mut latest = LatestFix::EMPTY;
        let mut n = Nmea::new();
        let good = rmc(&mut n, "235959", "A", "301126");
        latest.publish_at(good, n.last_rmc(), 0);
        assert!(latest.latest_at(0).unwrap().time.is_some());
        latest.clear();
        assert!(latest.latest_at(1).is_none());

        let gga = with_checksum("$GNGGA,000000,5501.2345,N,07324.5678,E,1,08,0.9,120.5,M,46.9,M,,*00");
        latest.publish_at(feed(&mut n, &gga).unwrap(), n.last_rmc(), 2);
        assert!(latest.latest_at(2).unwrap().valid);
        assert_eq!(latest.latest_at(2).unwrap().time, None);
    }

    #[test]
    fn rmc_lock_needs_three_seconds_and_emits_once() {
        let mut lock = RmcLock::default();
        let t = DEFAULT_EPOCH;
        assert_eq!(lock.observe(Some(Some(t)), 0), None);
        assert_eq!(lock.observe(Some(Some(t + 1)), 1_000), None);
        assert_eq!(lock.observe(None, 1_600), None); // unrelated GGA/GSV
        assert_eq!(lock.observe(Some(Some(t + 1)), 1_700), None);
        assert_eq!(lock.observe(Some(Some(t + 2)), 2_000), None);
        assert_eq!(lock.observe(Some(Some(t + 3)), 3_000), Some(t + 3));
        assert_eq!(lock.observe(Some(None), 4_000), None);
        assert_eq!(lock.observe(Some(Some(t + 5)), 5_000), None);

        let mut lock = RmcLock::default();
        assert_eq!(lock.observe(Some(Some(t)), 0), None);
        assert_eq!(lock.observe(Some(Some(t + 2)), 2_500), None);
        assert_eq!(lock.observe(Some(Some(t + 3)), 3_500), Some(t + 3));
    }

    #[test]
    fn rmc_lock_does_not_count_repeated_fixes_or_clock_jumps_as_stability() {
        let mut lock = RmcLock::default();
        let t = DEFAULT_EPOCH;
        assert_eq!(lock.observe(Some(Some(t)), 0), None);
        assert_eq!(lock.observe(Some(Some(t)), 2_400), None);
        assert_eq!(lock.observe(Some(Some(t + 1)), 2_600), None); // stale despite duplicate
        assert_eq!(lock.observe(Some(Some(t + 2)), 3_600), None);
        assert_eq!(lock.observe(Some(Some(t + 3)), 4_600), None);
        assert_eq!(lock.observe(Some(Some(t + 4)), 5_600), Some(t + 4));

        for samples in [
            [(None, 1_500), (Some(t + 2), 2_000), (Some(t + 3), 3_000)], // invalid RMC
            [(Some(t), 1_500), (Some(t + 1), 2_000), (Some(t + 3), 3_000)], // backstep
            [(Some(t + 5), 1_500), (Some(t + 6), 2_500), (Some(t + 7), 3_000)], // jump in UTC
            [(Some(t + 2), 3_501), (Some(t + 3), 4_500), (Some(t + 4), 5_500)], // gap in arrivals
        ] {
            let mut lock = RmcLock::default();
            assert_eq!(lock.observe(Some(Some(t)), 0), None);
            assert_eq!(lock.observe(Some(Some(t + 1)), 1_000), None);
            for (utc, at) in samples {
                assert_eq!(lock.observe(Some(utc), at), None, "{samples:?}");
            }
        }
        let mut lock = RmcLock::default();
        for i in 0..4 {
            assert_eq!(lock.observe(Some(Some(t - 4 + i)), u64::from(i) * 1_000), None);
        }
        for i in 0..4 {
            assert_eq!(lock.observe(Some(Some(t + i)), 4_000 + u64::from(i) * 100), None);
        }
    }

    #[test]
    fn satellites_in_view_add_up_over_constellations() {
        let mut n = Nmea::new();
        let gps = "$GPGSV,3,1,11,10,63,137,17,07,61,098,15,05,59,290,20,08,54,157,30*70
";
        let beidou = "$BDGSV,1,1,03,01,45,120,30,02,30,200,25,03,10,300,20*60
";
        feed(&mut n, &with_checksum(gps));
        assert_eq!(feed(&mut n, &with_checksum(beidou)).map(|f| f.in_view), Some(14));
        // a newer count for GPS replaces the old one
        let gps = "$GPGSV,1,1,04,10,63,137,17,07,61,098,15,05,59,290,20,08,54,157,30*70
";
        assert_eq!(feed(&mut n, &with_checksum(gps)).map(|f| f.in_view), Some(7));
    }

    #[test]
    fn heard_satellites_count_once_a_round_is_complete() {
        let mut n = Nmea::new();
        // in view but not heard: no SNR
        let fix = feed(&mut n, &with_checksum("$GLGSV,1,1,02,65,40,083,,66,17,308,*00")).unwrap();
        assert_eq!((fix.in_view, fix.heard, fix.best_snr), (2, 0, 0));
        // two sentences, the second with NMEA 4.1's signal id after the satellites
        let first = with_checksum("$GPGSV,2,1,07,01,40,083,46,02,17,308,,03,07,344,,04,22,228,*00");
        let fix = feed(&mut n, &first).unwrap();
        assert_eq!((fix.in_view, fix.heard), (9, 0), "a round half read counts nothing yet");
        let fix = feed(&mut n, &with_checksum("$GPGSV,2,2,07,05,54,157,30,06,10,100,,07,05,050,,1*00")).unwrap();
        assert_eq!((fix.in_view, fix.heard, fix.best_snr), (9, 2, 46));
        // the next round starts afresh
        feed(&mut n, &with_checksum("$GPGSV,1,1,02,01,40,083,21,05,54,157,*00"));
        assert_eq!(n.fix.heard, 1);
        assert_eq!(n.fix.best_snr, 21);
    }

    /// The sentence with its checksum recomputed.
    fn with_checksum(s: &str) -> String {
        let body = &s[1..s.find('*').unwrap()];
        let sum = body.bytes().fold(0u8, |a, c| a ^ c);
        format!("${body}*{sum:02X}
")
    }

    #[test]
    fn no_fix_bad_checksum_and_noise() {
        let mut n = Nmea::new();
        let fix = feed(&mut n, "$GPGGA,,,,,,0,00,99.99,,,,,,*48\r\n").unwrap();
        assert!(!fix.valid);
        assert_eq!(fix.time, None);
        assert_eq!(feed(&mut n, "$GNGGA,123519.00,5501.2345,N,07324.5678,E,1,08,0.9,120.5,M,46.9,M,,*7D\r\n"), None);
        assert_eq!(feed(&mut n, "$PCAS04,7*1E\r\n"), None);
        assert_eq!(feed(&mut n, "garbage\r\n$GNRMC,12"), None);
        // a sentence cut short by a new one
        let rmc = "$GNRMC,123519.00,A,5501.2345,N,07324.5678,E,0.02,,231026,,,A*5A\r\n";
        assert!(feed(&mut n, rmc).is_some_and(|f| f.valid));
    }
}
