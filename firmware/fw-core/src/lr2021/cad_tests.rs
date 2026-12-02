use alloc::vec::Vec;
use core::cell::Cell;
use core::convert::Infallible;

use embassy_futures::block_on;
use embedded_hal::{digital, spi};

use super::*;

#[derive(Default)]
struct State {
    flags: Cell<u32>,
    completed: Cell<bool>,
}

struct TestSpi<'a> {
    state: &'a State,
    writes: Vec<Vec<u8>>,
}

impl spi::ErrorType for TestSpi<'_> {
    type Error = Infallible;
}

impl SpiBus for TestSpi<'_> {
    fn read(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        words.fill(0);
        if words.len() == 6 {
            words[2..].copy_from_slice(&self.state.flags.get().to_be_bytes());
        }
        Ok(())
    }

    fn write(&mut self, words: &[u8]) -> Result<(), Self::Error> {
        self.writes.push(words.to_vec());
        Ok(())
    }

    fn transfer(&mut self, read: &mut [u8], _: &[u8]) -> Result<(), Self::Error> {
        self.read(read)
    }

    fn transfer_in_place(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        self.read(words)
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

struct TestPin;

impl digital::ErrorType for TestPin {
    type Error = Infallible;
}

impl InputPin for TestPin {
    fn is_high(&mut self) -> Result<bool, Self::Error> { Ok(false) }
    fn is_low(&mut self) -> Result<bool, Self::Error> { Ok(true) }
}

impl OutputPin for TestPin {
    fn set_low(&mut self) -> Result<(), Self::Error> { Ok(()) }
    fn set_high(&mut self) -> Result<(), Self::Error> { Ok(()) }
}

struct TestIrq<'a> {
    state: &'a State,
    delay_ms: Option<u64>,
    flags: u32,
}

impl IrqPin for TestIrq<'_> {
    async fn wait_high(&mut self) {
        match self.delay_ms {
            Some(ms) => Timer::after_millis(ms).await,
            None => core::future::pending::<()>().await,
        }
        self.state.flags.set(self.flags);
        self.state.completed.set(true);
    }

    fn is_high(&mut self) -> bool {
        self.state.completed.get()
    }
}

fn radio(state: &State, delay_ms: Option<u64>, flags: u32) -> Lr2021<TestSpi<'_>, TestPin, TestPin, TestIrq<'_>> {
    Lr2021::new(
        TestSpi { state, writes: Vec::new() }, TestPin, TestPin, TestPin,
        TestIrq { state, delay_ms, flags }, 9, None,
    )
}

fn assert_rx_restarted(radio: &Lr2021<TestSpi<'_>, TestPin, TestPin, TestIrq<'_>>) {
    assert!(radio.spi.writes.windows(2).any(|w| w[0] == CMD_SET_RX.to_be_bytes() && w[1] == [0xFF; 3]));
}

#[test]
fn slow_two_symbol_cad_is_allowed_to_finish_before_rx_restarts() {
    let state = State::default();
    let params = RadioParams { sf: 12, bw_khz: 31.25, ..RadioParams::default() };
    let two_symbols_ms = (2.0 * params.symbol_ms()) as u64 + 1;
    assert!(two_symbols_ms > 200);
    let mut radio = radio(&state, Some(two_symbols_ms), IRQ_CAD_DONE | IRQ_CAD_DETECTED);
    radio.params = params;

    assert_eq!(block_on(radio.channel_activity()), Ok(true));
    assert!(state.completed.get(), "CAD must complete before restarting RX");
    assert_rx_restarted(&radio);
}

#[test]
fn only_done_without_detection_reports_a_clear_channel() {
    for (flags, busy) in [(0, true), (IRQ_CAD_DETECTED, true), (IRQ_CAD_DONE, false), (IRQ_CAD_DONE | IRQ_CAD_DETECTED, true)] {
        let state = State::default();
        let mut radio = radio(&state, Some(0), flags);
        assert_eq!(block_on(radio.channel_activity()), Ok(busy), "IRQ flags {flags:#x}");
        assert_rx_restarted(&radio);
    }
}

#[test]
fn cad_timeout_reports_busy_and_restores_continuous_rx() {
    let state = State::default();
    let mut radio = radio(&state, None, 0);
    assert_eq!(block_on(radio.channel_activity()), Ok(true));
    assert!(!state.completed.get());
    assert_rx_restarted(&radio);
}
