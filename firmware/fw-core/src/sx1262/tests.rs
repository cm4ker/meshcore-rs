use alloc::{rc::Rc, vec::Vec};
use core::cell::{Cell, RefCell};
use core::convert::Infallible;

use embassy_futures::block_on;
use embedded_hal::{digital, spi};

use super::*;

#[derive(Default)]
struct TestSpi {
    command: u8,
    bad_sync_reads: usize,
    writes: Vec<Vec<u8>>,
    /// One-shot SPI call that returns an error.
    fail_at: Option<usize>,
    calls: usize,
    events: Rc<RefCell<Vec<&'static str>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SpiFault;

impl spi::Error for SpiFault {
    fn kind(&self) -> spi::ErrorKind {
        spi::ErrorKind::Other
    }
}

impl TestSpi {
    fn sent(&self, command: &[u8], args: &[u8]) -> bool {
        self.writes.windows(2).any(|w| w[0] == command && w[1] == args)
    }

    /// Fail the SPI call `offset` calls from now.
    fn fail_next(&mut self, offset: usize) {
        self.fail_at = Some(self.calls + offset);
    }

    fn step(&mut self) -> Result<(), SpiFault> {
        let call = self.calls;
        self.calls += 1;
        if self.fail_at == Some(call) {
            self.events.borrow_mut().push("error");
            Err(SpiFault)
        } else {
            Ok(())
        }
    }
}

impl spi::ErrorType for TestSpi {
    type Error = SpiFault;
}

impl SpiBus for TestSpi {
    fn read(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        self.step()?;
        words.fill(0);
        Ok(())
    }

    fn write(&mut self, words: &[u8]) -> Result<(), Self::Error> {
        self.step()?;
        if let [opcode] = words {
            self.command = *opcode;
        }
        self.writes.push(words.to_vec());
        Ok(())
    }

    fn transfer(&mut self, read: &mut [u8], _: &[u8]) -> Result<(), Self::Error> {
        self.step()?;
        read.fill(0);
        Ok(())
    }

    fn transfer_in_place(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        self.step()?;
        if self.command == CMD_READ_REGISTER && words.len() == 2 {
            // A missing chip reads as zero. The only two-byte register read in init
            // is the sync word used to check whether the chip responded.
            if self.bad_sync_reads == 0 {
                words.copy_from_slice(&SYNC_WORD_PRIVATE);
            } else {
                self.bad_sync_reads -= 1;
            }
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
struct ModemPins {
    busy: Cell<bool>,
    resets: Cell<usize>,
    nss_selected: Cell<bool>,
    nss_highs: Cell<usize>,
    events: Rc<RefCell<Vec<&'static str>>>,
}

impl ModemPins {
    fn assert_nss_released(&self) {
        assert!(!self.nss_selected.get(), "NSS left asserted");
        assert!(self.nss_highs.get() > 0, "NSS was never released");
    }
}

// NSS, RESET and BUSY use the shared state. DIO1 is inert in these tests.
struct TestPin<'a> {
    pins: Option<&'a ModemPins>,
    nss: bool,
}

impl<'a> TestPin<'a> {
    fn nss(pins: &'a ModemPins) -> Self {
        Self { pins: Some(pins), nss: true }
    }

    fn reset(pins: &'a ModemPins) -> Self {
        Self { pins: Some(pins), nss: false }
    }

    fn busy(pins: &'a ModemPins) -> Self {
        Self { pins: Some(pins), nss: false }
    }

    fn irq() -> Self {
        Self { pins: None, nss: false }
    }
}

impl digital::ErrorType for TestPin<'_> {
    type Error = Infallible;
}

impl InputPin for TestPin<'_> {
    fn is_high(&mut self) -> Result<bool, Self::Error> {
        let nss = self.nss;
        Ok(self.pins.is_some_and(|pins| {
            if nss { pins.nss_selected.get() } else { pins.busy.get() }
        }))
    }

    fn is_low(&mut self) -> Result<bool, Self::Error> {
        Ok(!InputPin::is_high(self)?)
    }
}

impl OutputPin for TestPin<'_> {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        if let Some(pins) = self.pins {
            if self.nss {
                pins.nss_selected.set(true);
            } else {
                pins.resets.set(pins.resets.get() + 1);
                pins.busy.set(false);
            }
        }
        Ok(())
    }

    fn set_high(&mut self) -> Result<(), Self::Error> {
        if let Some(pins) = self.pins {
            if self.nss {
                pins.nss_selected.set(false);
                pins.nss_highs.set(pins.nss_highs.get() + 1);
                pins.events.borrow_mut().push("NSS high");
            }
        }
        Ok(())
    }
}

impl IrqPin for TestPin<'_> {
    async fn wait_high(&mut self) {
        unreachable!("init and RX recovery must not wait for DIO1");
    }

    fn is_high(&mut self) -> bool {
        false
    }
}

fn radio(pins: &ModemPins) -> Sx1262<TestSpi, TestPin<'_>, TestPin<'_>, TestPin<'_>> {
    Sx1262::new(
        TestSpi { events: Rc::clone(&pins.events), ..TestSpi::default() },
        TestPin::nss(pins),
        TestPin::reset(pins),
        TestPin::busy(pins),
        TestPin::irq(),
    )
}

#[test]
fn init_retries_transient_failures() {
    let pins = ModemPins::default();
    let mut radio = radio(&pins);
    radio.spi.bad_sync_reads = 2;

    assert_eq!(block_on(radio.init_with_retry(RadioParams::default(), 22, true)), Ok(()));
    assert_eq!(pins.resets.get(), 3);
    assert!(radio.spi.sent(&[CMD_SET_RX], &[0xFF; 3]));
}

#[test]
fn init_returns_error_after_three_attempts() {
    let pins = ModemPins::default();
    let mut radio = radio(&pins);
    radio.spi.bad_sync_reads = 3;

    assert_eq!(block_on(radio.init_with_retry(RadioParams::default(), 22, true)), Err(Error::NotFound));
    assert_eq!(pins.resets.get(), 3);
    assert!(!radio.spi.sent(&[CMD_SET_RX], &[0xFF; 3]));
}

#[test]
fn post_tx_restores_cr_and_rx_without_reset() {
    let pins = ModemPins::default();
    let mut radio = radio(&pins);
    let params = RadioParams { cr: 7, ..RadioParams::default() };
    block_on(radio.init(params, 17, false)).unwrap();
    radio.set_frame_cr(Some(8)).unwrap();
    radio.spi.writes.clear();

    assert_eq!(block_on(radio.resume_rx_after_tx(true)), Ok(()));
    assert_eq!(pins.resets.get(), 1);
    assert!(radio.spi.sent(&[CMD_SET_MODULATION_PARAMS], &[8, 3, 3, 0]));
    assert!(radio.spi.sent(&[CMD_SET_RX], &[0xFF; 3]));
}

#[test]
fn post_tx_retries_reinitialisation_with_active_settings() {
    for restore_cr in [false, true] {
        let pins = ModemPins::default();
        let mut radio = radio(&pins);
        let params = RadioParams { freq_mhz: 868.25, bw_khz: 125.0, sf: 9, cr: 7 };
        block_on(radio.init(RadioParams::default(), 22, true)).unwrap();
        radio.apply_params(params).unwrap();
        radio.set_tx_power(17).unwrap();
        radio.set_rx_boosted_gain(false).unwrap();
        if restore_cr {
            radio.set_frame_cr(Some(8)).unwrap();
        }
        radio.spi.writes.clear();
        pins.busy.set(true); // RX or CR restore fails until the modem is reset.
        radio.spi.bad_sync_reads = 1; // The first full reinit fails too.

        assert_eq!(block_on(radio.resume_rx_after_tx(restore_cr)), Ok(()));
        assert_eq!(pins.resets.get(), 3);
        assert!(radio.spi.sent(&[CMD_SET_RF_FREQUENCY], &[0x36, 0x44, 0, 0]));
        assert!(radio.spi.sent(&[CMD_SET_MODULATION_PARAMS], &[9, 4, 3, 0]));
        assert!(radio.spi.sent(&[CMD_SET_TX_PARAMS], &[17, PA_RAMP_200U]));
        let [hi, lo] = REG_RX_GAIN.to_be_bytes();
        assert!(radio.spi.sent(&[CMD_WRITE_REGISTER, hi, lo], &[RX_GAIN_POWER_SAVING]));
        assert!(radio.spi.sent(&[CMD_SET_RX], &[0xFF; 3]));
    }
}

#[test]
fn failed_transfers_flush_before_releasing_nss() {
    // Fail each write or transfer in a read transaction. Even if a prior operation
    // is still in flight, it must be flushed before the chip is deselected.
    for fail_at in 0..4 {
        let pins = ModemPins::default();
        let mut radio = radio(&pins);
        radio.spi.fail_next(fail_at);

        assert_eq!(radio.command_read(CMD_GET_IRQ_STATUS, &[], &mut [0; 2]), Err(Error::Spi));
        assert_eq!(&*pins.events.borrow(), &["error", "flush", "NSS high"]);
        pins.assert_nss_released();
    }
}

#[test]
fn command_propagates_failure_at_every_spi_step() {
    for fail_at in 0..3 {
        let pins = ModemPins::default();
        let mut radio = radio(&pins);
        radio.spi.fail_next(fail_at);

        assert_eq!(radio.command(CMD_SET_STANDBY, &[STDBY_RC]), Err(Error::Spi));
        pins.assert_nss_released();
    }
}

#[test]
fn command_read_propagates_failure_at_every_spi_step() {
    for fail_at in 0..5 {
        let pins = ModemPins::default();
        let mut radio = radio(&pins);
        radio.spi.fail_next(fail_at);
        let mut out = [0u8; 2];

        assert_eq!(
            radio.command_read(CMD_GET_IRQ_STATUS, &[], &mut out),
            Err(Error::Spi)
        );
        pins.assert_nss_released();
    }
}

#[test]
fn write_register_propagates_failure_at_every_spi_step() {
    for fail_at in 0..3 {
        let pins = ModemPins::default();
        let mut radio = radio(&pins);
        radio.spi.fail_next(fail_at);

        assert_eq!(radio.write_register(REG_OCP, &[OCP_140MA]), Err(Error::Spi));
        pins.assert_nss_released();
    }
}

#[test]
fn transmit_buffer_propagates_failure_at_every_spi_step() {
    for fail_at in 0..3 {
        let pins = ModemPins::default();
        let mut radio = radio(&pins);
        // Two three-write commands precede the buffer transaction.
        radio.spi.fail_next(6 + fail_at);

        assert_eq!(block_on(radio.transmit(&[0xAA; 4], 100)), Err(Error::Spi));
        pins.assert_nss_released();
    }
}

#[test]
fn reset_agc_propagates_wake_flush_failure() {
    let pins = ModemPins::default();
    let mut radio = radio(&pins);
    // The standby and sleep commands precede the wake-up flush.
    radio.spi.fail_next(6);

    assert_eq!(block_on(radio.reset_agc()), Err(Error::Spi));
    pins.assert_nss_released();
}

#[test]
fn start_rx_propagates_failure_at_every_spi_step() {
    let pins = ModemPins::default();
    let mut working = radio(&pins);
    working.start_rx().unwrap();
    let steps = working.spi.calls;

    for fail_at in 0..steps {
        let pins = ModemPins::default();
        let mut radio = radio(&pins);
        radio.spi.fail_next(fail_at);

        assert_eq!(radio.start_rx(), Err(Error::Spi), "start_rx step {fail_at}");
        pins.assert_nss_released();
    }
}

#[test]
fn post_tx_recovers_from_transient_spi_failures() {
    // One run fails while restoring CR, the other while arming RX. Both must
    // reinitialise the modem instead of reporting success.
    for (restore_cr, fail_at) in [(false, 2), (true, 3)] {
        let pins = ModemPins::default();
        let mut radio = radio(&pins);
        block_on(radio.init(RadioParams::default(), 22, true)).unwrap();
        radio.spi.writes.clear();
        let resets = pins.resets.get();

        radio.spi.fail_next(fail_at);
        assert_eq!(block_on(radio.resume_rx_after_tx(restore_cr)), Ok(()));
        assert_eq!(pins.resets.get(), resets + 1);
        assert!(radio.spi.sent(&[CMD_SET_RX], &[0xFF; 3]));
        pins.assert_nss_released();
    }
}

#[test]
fn post_tx_returns_error_when_rx_cannot_be_recovered() {
    let pins = ModemPins::default();
    let mut radio = radio(&pins);
    block_on(radio.init(RadioParams::default(), 22, true)).unwrap();
    radio.spi.writes.clear();
    pins.busy.set(true);
    radio.spi.bad_sync_reads = 3;

    assert_eq!(block_on(radio.resume_rx_after_tx(false)), Err(Error::NotFound));
    assert_eq!(pins.resets.get(), 4);
    assert!(!radio.spi.sent(&[CMD_SET_RX], &[0xFF; 3]));
}
