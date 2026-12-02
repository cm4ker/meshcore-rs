use alloc::{rc::Rc, vec::Vec};
use core::cell::{Cell, RefCell};
use core::convert::Infallible;

use embedded_hal::{digital, spi};

use super::*;

struct BrokenSpi;
impl spi::ErrorType for BrokenSpi {
    type Error = spi::ErrorKind;
}
impl SpiBus for BrokenSpi {
    fn read(&mut self, _: &mut [u8]) -> Result<(), Self::Error> { Err(spi::ErrorKind::Other) }
    fn write(&mut self, _: &[u8]) -> Result<(), Self::Error> { Err(spi::ErrorKind::Other) }
    fn transfer(&mut self, _: &mut [u8], _: &[u8]) -> Result<(), Self::Error> { Err(spi::ErrorKind::Other) }
    fn transfer_in_place(&mut self, _: &mut [u8]) -> Result<(), Self::Error> { Err(spi::ErrorKind::Other) }
    fn flush(&mut self) -> Result<(), Self::Error> { Err(spi::ErrorKind::Other) }
}

struct Pin;
impl digital::ErrorType for Pin { type Error = Infallible; }
impl InputPin for Pin {
    fn is_high(&mut self) -> Result<bool, Self::Error> { Ok(false) }
    fn is_low(&mut self) -> Result<bool, Self::Error> { Ok(true) }
}
impl OutputPin for Pin {
    fn set_low(&mut self) -> Result<(), Self::Error> { Ok(()) }
    fn set_high(&mut self) -> Result<(), Self::Error> { Ok(()) }
}
impl IrqPin for Pin {
    async fn wait_high(&mut self) {}
    fn is_high(&mut self) -> bool { false }
}

#[test]
fn broken_spi_must_not_report_successful_rx_or_sleep() {
    let mut radio = Lr2021::new(BrokenSpi, Pin, Pin, Pin, Pin, 9, None);
    assert!(radio.start_rx().is_err(), "failed SPI must not report RX armed");
    assert!(radio.sleep().is_err(), "failed SPI must not report radio asleep");
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SpiFault;
impl spi::Error for SpiFault {
    fn kind(&self) -> spi::ErrorKind { spi::ErrorKind::Other }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PinFault;

impl digital::Error for PinFault {
    fn kind(&self) -> digital::ErrorKind { digital::ErrorKind::Other }
}

const READ_COMMANDS: [u16; 6] = [
    CMD_GET_ERRORS,
    CMD_GET_VERSION,
    CMD_GET_RANDOM_NUMBER,
    CMD_GET_RX_PKT_LENGTH,
    CMD_GET_RSSI_INST,
    CMD_GET_LORA_PACKET_STATUS,
];

/// One fake SPI bus and the NSS line share an event log. Each SPI call can be made to fail
/// once, and the fake answers the LR2021 read framing (`status` then data) so both the happy
/// path and every transport step can be checked.
struct TestSpi {
    command: u16,
    expect_status: bool,
    expect_data: bool,
    calls: usize,
    fail_at: Option<usize>,
    status: [u8; 2],
    irq: [u8; 6],
    version: [u8; 2],
    packet_len: [u8; 2],
    fifo: Vec<u8>,
    writes: Vec<Vec<u8>>,
    sleeping: Rc<Cell<bool>>,
    events: Rc<RefCell<Vec<&'static str>>>,
}

impl Default for TestSpi {
    fn default() -> Self {
        Self {
            command: 0,
            expect_status: false,
            expect_data: false,
            calls: 0,
            fail_at: None,
            status: [0x12, 0x34],
            irq: [0; 6],
            version: [0x01, 0x02],
            packet_len: [0, 4],
            fifo: Vec::new(),
            writes: Vec::new(),
            sleeping: Rc::default(),
            events: Rc::default(),
        }
    }
}

impl TestSpi {
    fn sent(&self, command: &[u8], args: &[u8]) -> bool {
        self.writes.windows(2).any(|w| w[0] == command && w[1] == args)
    }

    fn fail_next(&mut self, offset: usize) {
        self.fail_at = Some(self.calls + offset);
    }

    fn step(&mut self) -> Result<(), SpiFault> {
        let call = self.calls;
        self.calls += 1;
        if self.fail_at == Some(call) {
            self.events.borrow_mut().push("SPI error");
            Err(SpiFault)
        } else {
            Ok(())
        }
    }

    fn note_command(&mut self, words: &[u8]) {
        if self.expect_status || self.expect_data || words.len() != 2 {
            return;
        }
        let command = u16::from_be_bytes([words[0], words[1]]);
        if command == CMD_READ_RX_FIFO {
            self.command = command;
        } else if READ_COMMANDS.contains(&command) {
            self.command = command;
            self.expect_status = true;
        }
    }

    fn fill_data(&self, words: &mut [u8]) {
        match self.command {
            CMD_GET_VERSION => {
                for (i, byte) in words.iter_mut().enumerate() {
                    *byte = self.version.get(i).copied().unwrap_or(0);
                }
            }
            CMD_GET_ERRORS => words.fill(0),
            CMD_GET_RX_PKT_LENGTH => {
                for (i, byte) in words.iter_mut().enumerate() {
                    *byte = self.packet_len.get(i).copied().unwrap_or(0);
                }
            }
            CMD_GET_RANDOM_NUMBER => {
                for (i, byte) in words.iter_mut().enumerate() {
                    *byte = (i + 1) as u8;
                }
            }
            CMD_GET_RSSI_INST => {
                if words.len() >= 2 {
                    words[0] = 0x40;
                    words[1] = 0;
                }
            }
            CMD_GET_LORA_PACKET_STATUS => {
                let data = [0, 0, 0x08, 0x40, 0, 0];
                for (i, byte) in words.iter_mut().enumerate() {
                    *byte = data.get(i).copied().unwrap_or(0);
                }
            }
            _ => words.fill(0),
        }
    }
}

impl spi::ErrorType for TestSpi {
    type Error = SpiFault;
}

impl SpiBus for TestSpi {
    fn read(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        self.events.borrow_mut().push("read");
        self.step()?;
        words.fill(0);
        Ok(())
    }

    fn write(&mut self, words: &[u8]) -> Result<(), Self::Error> {
        self.events.borrow_mut().push("write");
        self.step()?;
        self.note_command(words);
        if words.len() == 2 && u16::from_be_bytes([words[0], words[1]]) == CMD_SET_SLEEP {
            self.sleeping.set(true);
        }
        self.writes.push(words.to_vec());
        Ok(())
    }

    fn transfer(&mut self, read: &mut [u8], _: &[u8]) -> Result<(), Self::Error> {
        self.events.borrow_mut().push("transfer");
        self.step()?;
        read.fill(0);
        Ok(())
    }

    fn transfer_in_place(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        self.events.borrow_mut().push("transfer");
        self.step()?;
        if self.command == CMD_READ_RX_FIFO {
            for (i, byte) in words.iter_mut().enumerate() {
                *byte = self.fifo.get(i).copied().unwrap_or(0);
            }
            self.command = 0;
        } else if self.expect_status {
            words.copy_from_slice(&self.status[..words.len()]);
            self.expect_status = false;
            self.expect_data = true;
        } else if self.expect_data {
            self.fill_data(words);
            self.expect_data = false;
        } else if words.len() == 6 {
            words.copy_from_slice(&self.irq);
        } else {
            words.fill(0);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.events.borrow_mut().push("flush");
        self.step()?;
        Ok(())
    }
}

#[derive(Default)]
struct TestPins {
    busy: Cell<bool>,
    nss_selected: Cell<bool>,
    nss_lows: Cell<usize>,
    nss_highs: Cell<usize>,
    fail_nss_low_at: Cell<Option<usize>>,
    fail_nss_high_at: Cell<Option<usize>>,
    wake_on_select: Cell<bool>,
    sleeping: Rc<Cell<bool>>,
    events: Rc<RefCell<Vec<&'static str>>>,
}

impl TestPins {
    fn assert_nss_released(&self) {
        assert!(!self.nss_selected.get(), "NSS left asserted");
        assert!(self.nss_highs.get() > 0, "NSS was never released");
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Nss,
    Reset,
    Busy,
    Irq,
}

struct TestPin<'a> {
    pins: Option<&'a TestPins>,
    role: Role,
}

impl<'a> TestPin<'a> {
    fn nss(pins: &'a TestPins) -> Self {
        Self { pins: Some(pins), role: Role::Nss }
    }

    fn reset(pins: &'a TestPins) -> Self {
        Self { pins: Some(pins), role: Role::Reset }
    }

    fn busy(pins: &'a TestPins) -> Self {
        Self { pins: Some(pins), role: Role::Busy }
    }

    fn irq() -> Self {
        Self { pins: None, role: Role::Irq }
    }
}

impl digital::ErrorType for TestPin<'_> {
    type Error = PinFault;
}

impl InputPin for TestPin<'_> {
    fn is_high(&mut self) -> Result<bool, Self::Error> {
        let Some(pins) = self.pins else {
            return Ok(false);
        };
        Ok(match self.role {
            Role::Busy => pins.busy.get() || pins.sleeping.get(),
            Role::Nss => pins.nss_selected.get(),
            _ => false,
        })
    }

    fn is_low(&mut self) -> Result<bool, Self::Error> {
        Ok(!InputPin::is_high(self)?)
    }
}

impl OutputPin for TestPin<'_> {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        let Some(pins) = self.pins else {
            return Ok(());
        };
        match self.role {
            Role::Nss => {
                let attempt = pins.nss_lows.get() + 1;
                pins.nss_lows.set(attempt);
                if pins.fail_nss_low_at.get() == Some(attempt) {
                    pins.events.borrow_mut().push("NSS low error");
                    return Err(PinFault);
                }
                pins.nss_selected.set(true);
                pins.events.borrow_mut().push("NSS low");
                if pins.wake_on_select.get() {
                    pins.busy.set(false);
                }
            }
            Role::Reset => pins.busy.set(false),
            _ => {}
        }
        Ok(())
    }

    fn set_high(&mut self) -> Result<(), Self::Error> {
        let Some(pins) = self.pins else {
            return Ok(());
        };
        if self.role == Role::Nss {
            let attempt = pins.nss_highs.get() + 1;
            pins.nss_highs.set(attempt);
            if pins.fail_nss_high_at.get() == Some(attempt) {
                pins.events.borrow_mut().push("NSS high error");
                return Err(PinFault);
            }
            pins.nss_selected.set(false);
            pins.events.borrow_mut().push("NSS high");
        }
        Ok(())
    }
}

impl IrqPin for TestPin<'_> {
    async fn wait_high(&mut self) {
        unreachable!("tests must not wait for DIO")
    }

    fn is_high(&mut self) -> bool {
        false
    }
}

fn radio<'a>(pins: &'a TestPins) -> Lr2021<TestSpi, TestPin<'a>, TestPin<'a>, TestPin<'a>> {
    Lr2021::new(
        TestSpi {
            sleeping: Rc::clone(&pins.sleeping),
            events: Rc::clone(&pins.events),
            ..TestSpi::default()
        },
        TestPin::nss(pins),
        TestPin::reset(pins),
        TestPin::busy(pins),
        TestPin::irq(),
        9,
        None,
    )
}

fn assert_flushed_before_release(pins: &TestPins) {
    let events = pins.events.borrow();
    let flush = events.iter().rposition(|e| *e == "flush").expect("SPI was not flushed");
    let release = events.iter().rposition(|e| *e == "NSS high").expect("NSS was not released");
    assert!(flush < release, "flush must happen before NSS high: {events:?}");
}

fn rx_irq() -> [u8; 6] {
    let irq = (IRQ_RX_DONE | IRQ_LORA_HEADER_VALID).to_be_bytes();
    [0, 0, irq[0], irq[1], irq[2], irq[3]]
}

#[test]
fn write_propagates_failure_at_every_spi_step() {
    for (fail_at, stage) in [(0, "command"), (1, "args"), (2, "flush")] {
        let pins = TestPins::default();
        let mut radio = radio(&pins);
        radio.spi.fail_next(fail_at);

        assert_eq!(
            radio.write(CMD_SET_STANDBY, &[STANDBY_RC]),
            Err(Error::Spi),
            "write {stage} failure"
        );
        pins.assert_nss_released();
        assert_flushed_before_release(&pins);
    }
}

#[test]
fn read_propagates_failure_at_every_spi_step() {
    for (fail_at, stage) in [
        (0, "command"),
        (1, "args"),
        (2, "command flush"),
        (3, "response status"),
        (4, "response data"),
        (5, "response flush"),
    ] {
        let pins = TestPins::default();
        let mut radio = radio(&pins);
        radio.spi.fail_next(fail_at);
        let mut out = [0u8; 2];

        assert_eq!(
            radio.read(CMD_GET_VERSION, &[], &mut out),
            Err(Error::Spi),
            "read {stage} failure"
        );
        pins.assert_nss_released();
        assert_flushed_before_release(&pins);
    }
}

#[test]
fn response_status_failure_stops_before_data_transfer() {
    let pins = TestPins::default();
    let mut radio = radio(&pins);
    // The command write, args write and command flush precede the status transfer.
    radio.spi.fail_next(3);
    let mut out = [0u8; 2];

    assert_eq!(radio.read(CMD_GET_VERSION, &[], &mut out), Err(Error::Spi));
    let events = pins.events.borrow();
    assert_eq!(
        events.iter().filter(|event| **event == "transfer").count(),
        1,
        "response data must not be clocked after a status failure: {events:?}"
    );
    assert_flushed_before_release(&pins);
}

#[test]
fn read_keeps_status_framing_and_not_found_check() {
    let pins = TestPins::default();
    let mut radio = radio(&pins);
    assert_eq!(radio.version(), Ok((0x01, 0x02)));

    for bad_status in [0x00, 0xFF] {
        radio.spi.status = [bad_status, 0x00];
        let mut out = [0u8; 2];
        assert_eq!(radio.read(CMD_GET_VERSION, &[], &mut out), Err(Error::NotFound));
        // The original framing still clocks the data before rejecting the status bytes.
        assert_eq!(out, [0x01, 0x02]);
        pins.assert_nss_released();
    }
}

#[test]
fn response_nss_select_failure_does_not_clock_data() {
    let pins = TestPins::default();
    // The first select frames the command; the second select starts the response.
    pins.fail_nss_low_at.set(Some(2));
    let mut radio = radio(&pins);
    let mut out = [0u8; 2];

    assert_eq!(radio.read(CMD_GET_VERSION, &[], &mut out), Err(Error::Spi));
    assert_eq!(radio.spi.calls, 3, "only the command transaction may run");
    let events = pins.events.borrow();
    assert!(
        !events.contains(&"transfer"),
        "response data must not be clocked when NSS select failed: {events:?}"
    );
    assert_eq!(events.last(), Some(&"NSS high"));
}

#[test]
fn nss_release_failure_is_propagated() {
    let pins = TestPins::default();
    pins.fail_nss_high_at.set(Some(1));
    let mut radio = radio(&pins);

    assert_eq!(radio.write(CMD_SET_STANDBY, &[STANDBY_RC]), Err(Error::Spi));
    assert_eq!(
        &*pins.events.borrow(),
        &["NSS low", "write", "write", "flush", "NSS high error"]
    );
}

#[test]
fn irq_status_propagates_transfer_and_flush_failures() {
    for (fail_at, stage) in [(0, "transfer"), (1, "flush")] {
        let pins = TestPins::default();
        let mut radio = radio(&pins);
        radio.spi.fail_next(fail_at);

        assert_eq!(radio.irq_status(), Err(Error::Spi), "IRQ {stage} failure");
        pins.assert_nss_released();
        assert_flushed_before_release(&pins);
    }
}

#[test]
fn standby_wake_nop_propagates_failure_at_every_spi_step() {
    for (fail_at, stage) in [
        (0, "wake NOP"),
        (1, "wake flush"),
        (2, "standby command"),
        (3, "standby args"),
        (4, "standby flush"),
    ] {
        let pins = TestPins::default();
        let mut radio = radio(&pins);
        radio.spi.fail_next(fail_at);

        assert_eq!(radio.standby(), Err(Error::Spi), "{stage} failure");
        pins.assert_nss_released();
        assert_flushed_before_release(&pins);
    }
}

#[test]
fn standby_wakes_before_checking_busy() {
    let pins = TestPins::default();
    pins.busy.set(true);
    pins.wake_on_select.set(true);
    let mut radio = radio(&pins);

    assert_eq!(radio.standby(), Ok(()));
    assert!(radio.spi.sent(&CMD_SET_STANDBY.to_be_bytes(), &[STANDBY_RC]));
}

#[test]
fn start_rx_propagates_failure_at_every_spi_step() {
    let pins = TestPins::default();
    let mut working = radio(&pins);
    assert_eq!(working.start_rx(), Ok(()));
    assert!(working.spi.sent(&CMD_SET_RX.to_be_bytes(), &[0xFF; 3]));
    let steps = working.spi.calls;
    assert_eq!(steps, 20);

    for fail_at in 0..steps {
        let pins = TestPins::default();
        let mut radio = radio(&pins);
        radio.spi.fail_next(fail_at);

        assert_eq!(radio.start_rx(), Err(Error::Spi), "start_rx step {fail_at}");
        pins.assert_nss_released();
        assert_flushed_before_release(&pins);
    }
}

#[test]
fn sleep_propagates_failure_at_every_spi_step() {
    let pins = TestPins::default();
    let mut working = radio(&pins);
    assert_eq!(working.sleep(), Ok(()));
    assert!(working.spi.sent(&CMD_SET_SLEEP.to_be_bytes(), &[0x02, 0, 0, 0, 0]));
    let steps = working.spi.calls;
    assert_eq!(steps, 8);

    for fail_at in 0..steps {
        let pins = TestPins::default();
        let mut radio = radio(&pins);
        radio.spi.fail_next(fail_at);

        assert_eq!(radio.sleep(), Err(Error::Spi), "sleep step {fail_at}");
        pins.assert_nss_released();
        assert_flushed_before_release(&pins);
    }
}

#[test]
fn sleep_returns_without_waiting_for_busy() {
    let pins = TestPins::default();
    let mut radio = radio(&pins);

    assert_eq!(radio.sleep(), Ok(()));
    assert!(pins.sleeping.get(), "SET_SLEEP was not sent");
    assert!(radio.spi.sent(&CMD_SET_SLEEP.to_be_bytes(), &[0x02, 0, 0, 0, 0]));
}

#[test]
fn read_rx_propagates_failure_at_every_spi_step_including_fifo() {
    let pins = TestPins::default();
    let mut working = radio(&pins);
    working.spi.irq = rx_irq();
    working.spi.fifo = Vec::from([0xAA, 0xBB, 0xCC, 0xDD]);
    match working.read_rx().unwrap() {
        RxEvent::Frame(frame) => {
            assert_eq!(frame.len, 4);
            assert_eq!(&frame.data[..4], &[0xAA, 0xBB, 0xCC, 0xDD]);
            assert_eq!(frame.snr, 2.0);
            assert_eq!(frame.rssi, -64.0);
        }
        _ => panic!("expected a received frame"),
    }
    assert!(working.spi.sent(&CMD_SET_RX.to_be_bytes(), &[0xFF; 3]));
    let steps = working.spi.calls;
    assert_eq!(steps, 40);

    for fail_at in 0..steps {
        let pins = TestPins::default();
        let mut radio = radio(&pins);
        radio.spi.irq = rx_irq();
        radio.spi.fifo = Vec::from([0xAA, 0xBB, 0xCC, 0xDD]);
        radio.spi.fail_next(fail_at);

        assert!(
            matches!(radio.read_rx(), Err(Error::Spi)),
            "read_rx step {fail_at} must propagate the SPI failure"
        );
        pins.assert_nss_released();
        assert_flushed_before_release(&pins);
    }
}

#[test]
fn valid_transactions_succeed() {
    let pins = TestPins::default();
    let mut radio = radio(&pins);

    assert_eq!(radio.version(), Ok((0x01, 0x02)));
    assert_eq!(radio.errors(), Ok(0));
    radio.spi.irq = rx_irq();
    assert_eq!(radio.irq_status(), Ok(IRQ_RX_DONE | IRQ_LORA_HEADER_VALID));
    let mut random = [0u8; 4];
    assert_eq!(radio.read(CMD_GET_RANDOM_NUMBER, &[], &mut random), Ok(()));
    assert_eq!(random, [1, 2, 3, 4]);
    pins.assert_nss_released();
}
