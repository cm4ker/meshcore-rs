//! The MeshRepeater L76K on the Pro Micro's UARTE0 at 9600 baud.

use core::cell::Cell;
use core::pin::pin;

use embassy_futures::select::{Either, select};
use embassy_nrf::gpio::Output;
use embassy_nrf::peripherals::{P0_20, P0_22, UARTE0};
use embassy_nrf::uarte::{self, Baudrate, Uarte};
use embassy_nrf::{Peri, bind_interrupts};
use embassy_sync::blocking_mutex::{Mutex, raw::CriticalSectionRawMutex};
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use log::info;
use meshcore::gps::GpsReading;
use meshcore_fw_core::gps::{Fix, Nmea, PeriodicFix, RmcLock};

const ACQUISITION_LIMIT: Duration = Duration::from_secs(180);

bind_interrupts!(struct Irqs {
    UARTE0 => uarte::InterruptHandler<UARTE0>;
});

pub struct Gps {
    pub uarte: Peri<'static, UARTE0>,
    pub rx: Peri<'static, P0_22>,
    pub tx: Peri<'static, P0_20>,
    /// High switches on the receiver and the UART buffer.
    pub enable: Output<'static>,
}

#[derive(Clone, Copy)]
struct Config {
    interval: Option<Duration>,
    // A disable must end the current session even if a subsequent enable overwrites its signal.
    generation: u32,
}

#[derive(Clone, Copy)]
struct State {
    config: Config,
    fixes: PeriodicFix,
    pending_time: Option<(u32, Instant)>,
}

static CONFIG: Signal<CriticalSectionRawMutex, Config> = Signal::new();
static STATE: Mutex<CriticalSectionRawMutex, Cell<State>> = Mutex::new(Cell::new(State {
    config: Config { interval: None, generation: 0 },
    fixes: PeriodicFix::EMPTY,
    pending_time: None,
}));

/// Start acquiring when enabled. Changing the interval only changes the waiting period.
/// Disabling also discards any unpublished result.
pub fn configure(enabled: bool, interval_mins: u16) {
    let interval = enabled.then(|| Duration::from_secs(u64::from(interval_mins.max(1)) * 60));
    let changed = STATE.lock(|state| {
        let mut snapshot = state.get();
        if snapshot.config.interval == interval {
            return None;
        }
        snapshot.config.interval = interval;
        if interval.is_none() {
            snapshot.config.generation = snapshot.config.generation.wrapping_add(1);
            snapshot.fixes = PeriodicFix::EMPTY;
            snapshot.pending_time = None;
        }
        state.set(snapshot);
        Some(snapshot.config)
    });
    if let Some(config) = changed {
        CONFIG.signal(config);
    }
}

/// The latest diagnostic reading from the receiver.
pub fn reading() -> Option<GpsReading> {
    STATE.lock(|state| state.get().fixes.latest())
}

/// Coordinates from the last completed acquisition, even if a later search has no fix.
pub fn confirmed_position() -> Option<(i32, i32)> {
    STATE.lock(|state| state.get().fixes.confirmed_position())
}

/// Take one trusted UTC sample with the elapsed time since receiving it added.
pub fn take_time() -> Option<u32> {
    let (epoch, at) = STATE.lock(|state| {
        let mut snapshot = state.get();
        let pending = snapshot.pending_time.take();
        state.set(snapshot);
        pending
    })?;
    epoch.checked_add(at.elapsed().as_secs() as u32)
}

#[embassy_executor::task]
pub async fn task(mut gps: Gps) {
    let mut config = CONFIG.wait().await;
    loop {
        if config.interval.is_none() {
            config = CONFIG.wait().await;
            continue;
        }

        gps.enable.set_high();
        info!("GPS: acquiring L76K fix");
        let result = {
            let mut acquisition = pin!(with_timeout(ACQUISITION_LIMIT, acquire(&mut gps)));
            loop {
                match select(CONFIG.wait(), acquisition.as_mut()).await {
                    Either::First(next) if next.generation == config.generation => config = next,
                    outcome => break outcome,
                }
            }
        };
        // The UART was dropped before cutting power, on success, timeout or cancellation.
        gps.enable.set_low();

        match result {
            Either::First(new_config) => {
                info!("GPS: acquisition cancelled, receiver off");
                config = new_config;
                continue;
            }
            Either::Second(Ok((fix, epoch, at))) => {
                STATE.lock(|state| {
                    let mut snapshot = state.get();
                    snapshot.fixes.record(to_reading(fix, true));
                    snapshot.pending_time = Some((epoch, at));
                    state.set(snapshot);
                });
                info!("GPS: stable UTC {epoch}, receiver off");
            }
            Either::Second(Err(_)) => info!("GPS: no stable fix within 180 s, receiver off"),
        }

        while let Some(interval) = config.interval {
            match select(CONFIG.wait(), Timer::after(interval)).await {
                Either::First(next) => {
                    let restarted = next.generation != config.generation;
                    config = next;
                    if restarted {
                        break;
                    }
                }
                Either::Second(()) => break,
            }
        }
    }
}

async fn acquire(gps: &mut Gps) -> (Fix, u32, Instant) {
    let mut cfg = uarte::Config::default();
    cfg.baudrate = Baudrate::Baud9600;
    let mut uart = Uarte::new(gps.uarte.reborrow(), gps.rx.reborrow(), gps.tx.reborrow(), Irqs, cfg);
    let mut nmea = Nmea::new();
    let mut clock = RmcLock::default();
    // Plain DMA uses no PPI channels that the SoftDevice may need.
    let mut bytes = [0u8; 32];
    loop {
        if uart.read(&mut bytes).await.is_err() {
            Timer::after_millis(100).await;
            continue;
        }
        for byte in bytes {
            if let Some(fix) = nmea.push(byte) {
                let now = Instant::now();
                if let Some(epoch) = clock.observe(nmea.last_rmc(), now.as_millis()) {
                    return (fix, epoch, now);
                }
                STATE.lock(|state| {
                    let mut snapshot = state.get();
                    snapshot.fixes.record(to_reading(fix, false));
                    state.set(snapshot);
                });
            }
        }
    }
}

fn to_reading(fix: Fix, trusted: bool) -> GpsReading {
    GpsReading {
        valid: fix.valid && trusted,
        lat: fix.lat,
        lon: fix.lon,
        alt_mm: fix.alt_mm,
        satellites: fix.satellites,
        in_view: fix.in_view,
        heard: fix.heard,
        best_snr: fix.best_snr,
        time: None,
    }
}
