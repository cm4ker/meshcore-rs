//! MeshCore firmware for an nRF52840 Pro Micro with an SX1262 module (the "Faketec" DIY board,
//! upstream `variants/promicro`), in Rust: the board and the nRF52840 side of the repeater and of
//! the companion.
//!
//! Flashed as UF2 through the Adafruit bootloader the board ships with (its MBR, SoftDevice and
//! bootloader stay; see memory.x), so the stock firmware can always be put back the same way. The
//! SoftDevice runs for the repeater's BLE update window, and all the time in the companion
//! (`ble`, `sd`).

#![no_std]

extern crate alloc;

pub mod ble;
pub mod board;
pub mod buzzer;
pub mod companion;
pub mod companion_app;
pub mod console;
pub mod flash;
#[cfg(feature = "mesh-repeater-gps")]
pub mod gps;
pub mod i2c;
pub mod oled;
pub mod ota;
#[path = "../ota_layout.rs"]
mod ota_layout;
pub mod repeater_app;
pub mod screen;
pub mod sd;
pub mod usb_frames;

use meshcore_fw_core::storage::Before;

/// The board, as the repeater and the companion name and measure it.
pub struct Spec {
    /// In the boot log.
    pub name: &'static str,
    /// `board`, the device info.
    pub manufacturer: &'static str,
    /// The board a signed release must name (`meshcore::release::board`).
    pub release_board: u8,
    /// The USB IDs and product name of upstream's firmware for the board: the host keeps its
    /// COM port.
    pub usb: (u16, u16, &'static str),
    /// The battery reading's millivolts per LSB (`set adc.multiplier` calibrates it).
    pub batt_mv_per_lsb: f32,
    /// System OFF, which only the button ends; the radio is asleep, the SoftDevice off.
    pub system_off: fn() -> !,
    /// How updates come in and go on ([`ota::IN_PLACE_AFTER_SWAP`] on the Pro Micro).
    pub updates: Option<ota::InPlace>,
    /// The common data and companion flash regions, as (address, size).
    pub companion_regions: [(u32, u32); 2],
    /// The SX1262 TX power on a fresh Companion install, before any external PA.
    pub companion_tx_dbm: i8,
    /// Where the companion's data was laid out before ([`COMPANION_BEFORE`] on the Pro Micro),
    /// moved from at the first start.
    pub companion_before: Option<Before>,
    /// The binary's `BUILD_EPOCH` and `BUILD_DATE`.
    pub build_epoch: &'static str,
    pub build_date: &'static str,
}

/// The node's data in the internal flash (`meshcore_fw_core::storage`, the 64 KiB layout
/// `tools/provision` writes): right below 0xEA000, the end of what the Adafruit bootloader takes
/// over UF2 (so a UF2 can carry it), and clear of upstream's file system (0xED000..0xF4000). The
/// companion keeps its update record there too.
pub const DATA_REGION: (u32, u32) = (0xDA000, 0x10000);

/// The blobs that came after [`DATA_REGION`] was laid out and have no room in it (the sensors),
/// `Store::with_overflow`: the end of the staging area, below the page the installer keeps the
/// app's first page in (`ota`).
pub const DATA_OVERFLOW: (u32, u32) = (0xD6000, 0x2000);

/// The companion's data (identity, contacts, channels, paired phones): the repeater's staging area
/// (`ota`), up to where the data waits while an update is there. Contacts need more room than the
/// flash has besides, so the companion lends it to its updates (`Store::with_lending`): the data
/// waits in [`COMPANION_ASIDE`] meanwhile. Going back to the repeater keeps its own data
/// ([`DATA_REGION`], [`DATA_OVERFLOW`]); its next update takes the area over.
pub const COMPANION_REGION: (u32, u32) = (0x8F000, 0xD1000 - 0x8F000);

pub const COMPANION_REGIONS: [(u32, u32); 2] = [DATA_REGION, COMPANION_REGION];

/// Where the companion's data waits while an update is in [`COMPANION_REGION`]: the rest of the
/// staging area below the sensors' blob, and upstream's file system (which goes then: upstream's
/// firmware put back makes a new identity).
pub const COMPANION_ASIDE: [(u32, u32); 2] = [(0xD1000, 0xD6000 - 0xD1000), (0xED000, 0xF4000 - 0xED000)];

/// The Pro Micro's [`COMPANION_REGION`] before its updates went in place: from 0x7B000, the end of
/// its app slot then, to 0xD1000; before the companion took updates (release #90 and before), up
/// to the sensors' blob, its adverts in a table.
pub const COMPANION_BEFORE: Before = Before { base: 0x7B000, ring: 0xD1000 - 0x7B000, table: 0xD6000 - 0x7B000 };
