//! Battery-backed UTC on a DS3231 or DS3231M at the fixed I²C address 0x68.

use core::ops::RangeInclusive;

use embassy_time::{Duration, with_timeout};
use embedded_hal_async::i2c::I2c;
use meshcore::util::epoch_to_datetime;

const ADDRESS: u8 = 0x68;
const CALENDAR: u8 = 0x00;
const CONTROL: u8 = 0x0E;
const STATUS: u8 = 0x0F;

const EOSC: u8 = 0x80;
const OSF: u8 = 0x80;
const EN_32KHZ: u8 = 0x08;
const ALARM_FLAGS: u8 = 0x03;
const STATUS_RESERVED: u8 = 0x70;
const TEMP_LSB_RESERVED: u8 = 0x3F;
const TIMEOUT: Duration = Duration::from_millis(50);

const SECONDS_PER_DAY: u32 = 86_400;
const EPOCH_2000: u32 = 946_684_800;
const MONTH_STARTS: [u32; 13] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334, 365];

pub struct Rtc<I2C> {
    i2c: I2C,
}

impl<I2C: I2c> Rtc<I2C> {
    /// A recognized register layout keeps the RTC available for later synchronization even when
    /// its clock has stopped or its calendar is invalid. The chips do not have a device ID.
    pub async fn probe(i2c: I2C) -> Option<(Self, Option<u32>)> {
        let mut rtc = Self { i2c };
        // A single burst reads a coherent calendar snapshot; check OSF after it.
        let calendar = rtc.read::<7>(CALENDAR).await?;
        let [status, _, _, temp_lsb] = rtc.read(STATUS).await?;
        // Status and temperature have fixed zero bits. The RTC also resets the date to
        // January 1, so an all-zero, supposedly running clock is not a valid reset signature.
        if !has_calendar_layout(calendar)
            || status & STATUS_RESERVED != 0
            || temp_lsb & TEMP_LSB_RESERVED != 0
            || (calendar == [0; 7] && status & OSF == 0)
        {
            return None;
        }
        let epoch = if status & OSF == 0 { decode_calendar(calendar) } else { None };
        Some((rtc, epoch))
    }

    /// Write trusted UTC (2000–2099) and mark the time valid only after the complete calendar write.
    pub async fn set_time(&mut self, epoch: u32) -> bool {
        let (year, month, day, hour, minute, second) = epoch_to_datetime(epoch);
        if !(2000..=2099).contains(&year) {
            return false;
        }
        let Some([control]) = self.read(CONTROL).await else {
            return false;
        };
        // The oscillator runs on VCC either way. Enable it on VBAT too.
        if control & EOSC != 0 && !self.write(&[CONTROL, control & !EOSC]).await {
            return false;
        }
        // Thursday was day zero of the Unix epoch. Use Sunday = 1.
        let weekday = ((epoch / SECONDS_PER_DAY + 4) % 7 + 1) as u8;
        let calendar = [
            CALENDAR,
            to_bcd(second),
            to_bcd(minute),
            to_bcd(hour),
            weekday,
            to_bcd(day),
            to_bcd(month),
            to_bcd((year - 2000) as u32),
        ];
        // Writing seconds resets the countdown chain. The remaining fields must follow within 1 s.
        if !self.write(&calendar).await {
            return false;
        }
        let Some([status]) = self.read(STATUS).await else {
            return false;
        };
        // Writing 1 to either alarm flag keeps it intact, including an alarm raised since the read.
        status & OSF == 0 || self.write(&[STATUS, (status & EN_32KHZ) | ALARM_FLAGS]).await
    }

    async fn read<const N: usize>(&mut self, register: u8) -> Option<[u8; N]> {
        let mut bytes = [0; N];
        matches!(with_timeout(TIMEOUT, self.i2c.write_read(ADDRESS, &[register], &mut bytes)).await, Ok(Ok(())))
            .then_some(bytes)
    }

    async fn write(&mut self, bytes: &[u8]) -> bool {
        matches!(with_timeout(TIMEOUT, self.i2c.write(ADDRESS, bytes)).await, Ok(Ok(())))
    }
}

fn has_calendar_layout([second, minute, hour, weekday, day, month, _]: [u8; 7]) -> bool {
    (second | minute | hour) & 0x80 == 0 && weekday & 0xF8 == 0 && day & 0xC0 == 0 && month & 0x60 == 0
}

fn decode_calendar([second, minute, hour, weekday, day, month, year]: [u8; 7]) -> Option<u32> {
    // The century bit distinguishes 2100–2199 from the range this driver represents.
    if month & 0x80 != 0 || !(1..=7).contains(&weekday) {
        return None;
    }
    let year = from_bcd(year, 0..=99)?;
    let month = from_bcd(month, 1..=12)? as usize;
    let leap = year.is_multiple_of(4);
    let month_start = MONTH_STARTS[month - 1];
    let month_length = MONTH_STARTS[month] - month_start + u32::from(leap && month == 2);
    let day = from_bcd(day, 1..=month_length)?;
    let hour = if hour & 0x40 == 0 {
        from_bcd(hour, 0..=23)?
    } else {
        from_bcd(hour & 0x1F, 1..=12)? % 12 + 12 * u32::from(hour & 0x20 != 0)
    };
    let minute = from_bcd(minute, 0..=59)?;
    let second = from_bcd(second, 0..=59)?;
    let days = year * 365 + year.div_ceil(4) + month_start + u32::from(leap && month > 2) + day - 1;
    Some(EPOCH_2000 + days * SECONDS_PER_DAY + hour * 3600 + minute * 60 + second)
}

fn from_bcd(raw: u8, range: RangeInclusive<u32>) -> Option<u32> {
    let (tens, units) = (raw >> 4, raw & 0x0F);
    let value = u32::from(tens) * 10 + u32::from(units);
    (tens < 10 && units < 10 && range.contains(&value)).then_some(value)
}

fn to_bcd(value: u32) -> u8 {
    ((value / 10) << 4 | value % 10) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};
    use embedded_hal_async::i2c::{ErrorKind, ErrorType, Operation};

    const LEAP_DAY: [u8; 7] = [0x59, 0x59, 0x23, 5, 0x29, 0x02, 0x24];
    const LEAP_EPOCH: u32 = 1_709_251_199; // 2024-02-29 23:59:59 UTC

    struct FakeI2c {
        registers: [u8; 0x13],
        writes: Vec<Vec<u8>>,
        unreadable: bool,
        fail_write: Option<u8>,
    }

    impl FakeI2c {
        fn new(calendar: [u8; 7], status: u8) -> Self {
            let mut registers = [0; 0x13];
            registers[..7].copy_from_slice(&calendar);
            registers[STATUS as usize] = status;
            Self { registers, writes: Vec::new(), unreadable: false, fail_write: None }
        }
    }

    impl ErrorType for FakeI2c {
        type Error = ErrorKind;
    }

    impl I2c for FakeI2c {
        async fn transaction(&mut self, address: u8, operations: &mut [Operation<'_>]) -> Result<(), Self::Error> {
            assert_eq!(address, ADDRESS);
            match operations {
                [Operation::Write([reg]), Operation::Read(buf)] if !self.unreadable => {
                    let start = usize::from(*reg);
                    buf.copy_from_slice(&self.registers[start..start + buf.len()]);
                }
                [Operation::Write([_]), Operation::Read(_)] => return Err(ErrorKind::Bus),
                [Operation::Write(frame)] if frame.len() >= 2 => {
                    let (reg, value) = (frame[0], frame[1]);
                    self.writes.push(frame.to_vec());
                    if self.fail_write == Some(reg) {
                        return Err(ErrorKind::Bus);
                    }
                    let start = usize::from(reg);
                    if reg == STATUS {
                        let old = self.registers[start];
                        self.registers[start] = (value & EN_32KHZ) | (old & 0x04) | (old & value & ALARM_FLAGS);
                    } else {
                        self.registers[start..start + frame.len() - 1].copy_from_slice(&frame[1..]);
                    }
                }
                _ => panic!("unexpected I2C transaction"),
            }
            Ok(())
        }
    }

    fn run<T>(future: impl Future<Output = T>) -> T {
        match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(result) => result,
            Poll::Pending => panic!("fake I2C operations should finish in one poll"),
        }
    }

    #[test]
    fn probe_reads_24_and_12_hour_calendars_without_writing() {
        let (rtc, time) = run(Rtc::probe(FakeI2c::new(LEAP_DAY, 0))).unwrap();
        assert_eq!(time, Some(LEAP_EPOCH));
        assert!(rtc.i2c.writes.is_empty());

        for (hour, seconds) in [(0x52, 0), (0x72, 43_200), (0x61, 46_800)] {
            let mut noon = LEAP_DAY;
            noon[..3].copy_from_slice(&[0, 0, hour]);
            let (_, time) = run(Rtc::probe(FakeI2c::new(noon, 0))).unwrap();
            assert_eq!(time, Some(LEAP_EPOCH - 86_399 + seconds));
        }
    }

    #[test]
    fn stopped_and_malformed_calendars_are_available_for_synchronization() {
        let (rtc, time) = run(Rtc::probe(FakeI2c::new(LEAP_DAY, OSF))).unwrap();
        assert_eq!(time, None);
        assert_eq!(rtc.i2c.registers[STATUS as usize], OSF);
        assert!(rtc.i2c.writes.is_empty());

        for (index, raw) in [(0, 0x5A), (1, 0x60), (2, 0x40), (3, 0), (4, 0x30), (5, 0x82), (6, 0x23)] {
            let mut invalid = LEAP_DAY;
            invalid[index] = raw;
            let (_, time) = run(Rtc::probe(FakeI2c::new(invalid, 0))).unwrap();
            assert_eq!(time, None, "accepted calendar {invalid:02x?}");
        }
    }

    #[test]
    fn missing_device_and_incompatible_layout_are_rejected() {
        let mut missing = FakeI2c::new(LEAP_DAY, 0);
        missing.unreadable = true;
        assert!(run(Rtc::probe(missing)).is_none());
        assert!(run(Rtc::probe(FakeI2c::new(LEAP_DAY, 0x10))).is_none());
        assert!(run(Rtc::probe(FakeI2c::new([0xFF; 7], 0))).is_none());
        assert!(run(Rtc::probe(FakeI2c::new([0; 7], 0))).is_none());
        let mut bad_temperature_layout = FakeI2c::new(LEAP_DAY, 0);
        bad_temperature_layout.registers[0x12] = 0x41;
        assert!(run(Rtc::probe(bad_temperature_layout)).is_none());
    }

    #[test]
    fn successful_write_enables_battery_timekeeping_and_clears_only_osf() {
        let mut bus = FakeI2c::new([0; 7], OSF | EN_32KHZ | 0x04 | 0x02);
        bus.registers[CONTROL as usize] = EOSC | 0x5E;
        let (mut rtc, _) = run(Rtc::probe(bus)).unwrap();

        assert!(run(rtc.set_time(LEAP_EPOCH)));
        assert_eq!(rtc.i2c.writes, [&[CONTROL, 0x5E][..], &[CALENDAR, 0x59, 0x59, 0x23, 5, 0x29, 0x02, 0x24], &[STATUS, 0x0B]]);
        assert_eq!(rtc.i2c.registers[STATUS as usize], EN_32KHZ | 0x04 | 0x02);
        let (_, time) = run(Rtc::probe(rtc.i2c)).unwrap();
        assert_eq!(time, Some(LEAP_EPOCH));
    }

    #[test]
    fn failed_calendar_write_leaves_osf_set() {
        let mut bus = FakeI2c::new(LEAP_DAY, OSF);
        bus.fail_write = Some(CALENDAR);
        let (mut rtc, _) = run(Rtc::probe(bus)).unwrap();

        assert!(!run(rtc.set_time(LEAP_EPOCH)));
        assert_eq!(rtc.i2c.writes.len(), 1);
        assert_eq!(rtc.i2c.writes[0][0], CALENDAR);
        assert_eq!(rtc.i2c.registers[STATUS as usize], OSF);
    }

    #[test]
    fn writes_only_the_supported_century() {
        let (mut rtc, _) = run(Rtc::probe(FakeI2c::new(LEAP_DAY, 0))).unwrap();
        for invalid in [EPOCH_2000 - 1, 4_102_444_800, u32::MAX] {
            assert!(!run(rtc.set_time(invalid)));
        }
        assert!(rtc.i2c.writes.is_empty());
        for boundary in [EPOCH_2000, 4_102_444_799] {
            assert!(run(rtc.set_time(boundary)));
            let calendar = rtc.i2c.registers[..7].try_into().unwrap();
            assert_eq!(decode_calendar(calendar), Some(boundary));
        }
    }
}
