//! MeshCore repeater firmware for an nRF52840 Pro Micro with an SX1262 module, in Rust: the chip
//! set up, the parts on their pins (`board_parts!`), then the repeater (`promicro::repeater_app`).
//! A new firmware comes over LoRa, in the BLE update window, or goes on as UF2 over USB
//! (`tools/uf2/flash_uf2.py`). No Wi-Fi.

#![no_std]
#![no_main]

use core::mem::MaybeUninit;
use core::panic::PanicInfo;

use embassy_executor::Spawner;
#[cfg(feature = "mesh-repeater-gps")]
use embassy_nrf::gpio::{Level, Output, OutputDrive};
use embassy_nrf::interrupt::{self, InterruptExt, Priority};
use embassy_nrf::temp::{self, Temp};
use embassy_nrf::usb::Driver;
use embassy_nrf::usb::vbus_detect::HardwareVbusDetect;
use embassy_nrf::{bind_interrupts, config, peripherals, saadc, spim, twim, usb};
use embassy_time::Instant;
use promicro::console::Heap;
#[cfg(feature = "mesh-repeater-gps")]
use promicro::gps;
use promicro::repeater_app::{self, Chip};
use promicro::screen::{Extras, RepeaterUi};
use promicro::{Spec, board, buzzer, console, oled, sd};

const HEAP_SIZE: usize = 144 * 1024;

#[global_allocator]
static HEAP: Heap = Heap::empty();

static SPEC: Spec = Spec {
    name: board::NAME,
    manufacturer: board::MANUFACTURER,
    release_board: board::RELEASE_BOARD,
    usb: board::USB_ID,
    batt_mv_per_lsb: board::BATT_MV_PER_LSB,
    system_off: board::system_off,
    updates: Some(promicro::ota::IN_PLACE_AFTER_SWAP),
    companion_regions: promicro::COMPANION_REGIONS,
    companion_tx_dbm: 22,
    companion_before: Some(promicro::COMPANION_BEFORE),
    build_epoch: env!("BUILD_EPOCH"),
    build_date: env!("BUILD_DATE"),
};

bind_interrupts!(struct Irqs {
    USBD => usb::InterruptHandler<peripherals::USBD>;
    CLOCK_POWER => usb::vbus_detect::InterruptHandler;
    SPI2 => spim::InterruptHandler<peripherals::SPI2>;
    SAADC => saadc::InterruptHandler;
    TWISPI0 => twim::InterruptHandler<peripherals::TWISPI0>;
    TEMP => temp::InterruptHandler;
    EGU2_SWI2 => sd::SoftDeviceEvents;
});

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    console::record_crash(&console::panic_text(info));
    cortex_m::peripheral::SCB::sys_reset()
}

#[cortex_m_rt::exception]
unsafe fn HardFault(frame: &cortex_m_rt::ExceptionFrame) -> ! {
    console::record_hard_fault(frame)
}

#[cortex_m_rt::entry]
fn main() -> ! {
    board::run_executor(|spawner| spawner.spawn(app(spawner).unwrap()))
}

#[embassy_executor::task]
async fn app(spawner: Spawner) {
    {
        static mut HEAP_MEM: [MaybeUninit<u8>; HEAP_SIZE] = [MaybeUninit::uninit(); HEAP_SIZE];
        // SAFETY: called once, before anything allocates
        unsafe { HEAP.init(&raw mut HEAP_MEM as usize, HEAP_SIZE) }
    }
    // the board has no 32 kHz crystal (upstream `USE_LFRC`); the 32 MHz crystal stays off until
    // USB VBUS arrives (`sd::HfclkVbusDetect`)
    let mut ncfg = config::Config::default();
    ncfg.lfclk_source = config::LfclkSource::InternalRC;
    // the LDO, not the DC/DC converter upstream turns on (`NRF52BoardDCDC`): clones without its
    // inductor (a SuperMini seen 2026-11-06) lock up the moment it starts
    // priorities the SoftDevice leaves to the app (2, 3, 5..7), so it can run beside them in the
    // BLE window; the critical sections mask them all (`promicro::sd`)
    ncfg.time_interrupt_priority = Priority::P2;
    ncfg.gpiote_interrupt_priority = Priority::P2;
    let p = embassy_nrf::init(ncfg);
    for irq in [interrupt::USBD, interrupt::CLOCK_POWER, interrupt::SPI2, interrupt::SAADC, interrupt::TWISPI0, interrupt::TEMP] {
        irq.set_priority(Priority::P3);
    }
    let parts = promicro::board_parts!(p, Irqs);
    #[cfg(feature = "mesh-repeater-gps")]
    {
        interrupt::UARTE0.set_priority(Priority::P3);
        spawner
            .spawn(gps::task(gps::Gps {
                uarte: p.UARTE0,
                rx: p.P0_22,
                tx: p.P0_20,
                enable: Output::new(p.P0_24, Level::Low, OutputDrive::Standard),
            }).unwrap());
    }
    // the panel answers on the shared I2C (or not: the board then runs headless), and the speaker
    // is on the board's tone pin
    let screen = oled::Oled::probe(parts.i2c).await;
    let has_screen = screen.is_some();
    spawner.spawn(oled::task(screen, oled::draw_repeater).unwrap());
    spawner.spawn(buzzer::task(buzzer::new(p.PWM0, p.P1_06)).unwrap());
    let chip = Chip {
        usb: Driver::new(p.USBD, Irqs, sd::HfclkVbusDetect(HardwareVbusDetect::new(Irqs))),
        wdt: p.WDT,
        nvmc: p.NVMC,
        rng: p.RNG,
        temp: Temp::new(p.TEMP, Irqs),
    };
    // without a panel the button keeps its old job (nothing): an unseen page turn would send an
    // advert, and the home page's long press would power the node off
    let ui = has_screen.then(|| RepeaterUi::new(parts.button.is_low(), Instant::now().as_millis(), &oled::SCREEN));
    repeater_app::run(spawner, chip, parts, &SPEC, Extras { ui, build_date: env!("BUILD_DATE"), buzzer: true }).await
}
