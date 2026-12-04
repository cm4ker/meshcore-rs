//! The chip's own temperature sensor, for telemetry (upstream `board.getMCUTemperature()`, on the
//! ESP32 Arduino's `temperatureRead()`). It measures the die, so it reads some 10–20 °C above the
//! air around an idle board.
//!
//! The Wi-Fi PHY uses the same sensor and powers it down when the radio stops (`phy_xpd_tsens`),
//! so every reading powers it up again and waits for it to settle.
//!
//! - ESP32-C6: esp-hal's `tsens` driver (ESP-IDF has no calibration for this chip either).
//! - ESP32-S3: esp-hal has no driver; the registers are driven as ESP-IDF's `temperature_sensor`
//!   does (`temperature_sensor_ll.h`, `sar_periph_ctrl_common.c`): the measuring range follows the
//!   reading, and the eFuse calibration offset is applied.

/// After power-up or a range change ESP-IDF waits 300 µs before a reading is right.
#[cfg(any(feature = "esp32s3", feature = "esp32c6"))]
const SETTLE_US: u32 = 300;

#[cfg(feature = "esp32s3")]
mod imp {
    use esp_hal::delay::Delay;
    use esp_hal::efuse;
    use esp_hal::peripherals::{I2C_ANA_MST, SENS};

    use super::SETTLE_US;

    /// One measuring range (`temperature_sensor_attributes`): the DAC offset, its analog register
    /// value, and the span it reads well, °C.
    struct Range {
        offset: f32,
        dac: u8,
        min: f32,
        max: f32,
    }

    const RANGES: [Range; 5] = [
        Range { offset: -2.0, dac: 5, min: 50.0, max: 125.0 },
        Range { offset: -1.0, dac: 7, min: 20.0, max: 100.0 },
        Range { offset: 0.0, dac: 15, min: -10.0, max: 80.0 },
        Range { offset: 1.0, dac: 11, min: -30.0, max: 50.0 },
        Range { offset: 2.0, dac: 10, min: -40.0, max: 20.0 },
    ];
    /// −10…80 °C, where a working board sits.
    const DEFAULT_RANGE: usize = 2;

    // The SAR ADC's analog registers (`regi2c_saradc.h`): `I2C_SARADC_TSENS_DAC`, bits 3..0.
    const I2C_SAR_ADC: u8 = 0x69;
    const I2C_SAR_ADC_HOSTID: u8 = 1;
    const I2C_SARADC_TSENS_DAC: u8 = 6;

    /// Polls of the ready flag before giving up on a reading (one takes a few microseconds).
    const READY_POLLS: u32 = 10_000;

    unsafe extern "C" {
        // `rom_i2c_writeReg_Mask` in the chip's ROM, under esp-rom-sys's name for it (esp-hal
        // reads through its sibling `esp_rom_regi2c_read`)
        fn esp_rom_regi2c_write_mask(block: u8, host_id: u8, reg_add: u8, msb: u8, lsb: u8, data: u8);
    }

    pub struct McuTemp {
        range: usize,
        /// `esp_efuse_rtc_calib_get_tsens_val`, already in °C; subtracted from a reading.
        delta_c: f32,
    }

    impl McuTemp {
        pub fn new() -> Self {
            critical_section::with(|_| {
                let sens = SENS::regs();
                sens.sar_peri_clk_gate_conf().modify(|_, w| w.tsens_clk_en().set_bit());
                sens.sar_peri_reset_conf().modify(|_, w| w.sar_tsens_reset().set_bit());
                sens.sar_peri_reset_conf().modify(|_, w| w.sar_tsens_reset().clear_bit());
            });
            Self { range: DEFAULT_RANGE, delta_c: calibration_c() }
        }

        pub fn read_c(&mut self) -> Option<f32> {
            critical_section::with(|_| power(true, RANGES[self.range].dac));
            let c = self.measure();
            critical_section::with(|_| power(false, RANGES[self.range].dac));
            Some(c? - self.delta_c)
        }

        /// One reading of the powered sensor, uncalibrated.
        fn measure(&mut self) -> Option<f32> {
            let delay = Delay::new();
            delay.delay_micros(SETTLE_US);
            let c = celsius(raw()?, self.range);
            let r = &RANGES[self.range];
            if (r.min..=r.max).contains(&c) {
                return Some(c);
            }
            // out of the range's span: move to the one ESP-IDF picks and read again
            self.range = range_for(c);
            critical_section::with(|_| set_dac(RANGES[self.range].dac));
            delay.delay_micros(SETTLE_US);
            Some(celsius(raw()?, self.range))
        }
    }

    /// `temperature_sensor_power_acquire`/`release` without the module reset: the SAR analog
    /// registers reachable, the sensor (un)forced on, and the range written again (the PHY may
    /// have changed it).
    fn power(on: bool, dac: u8) {
        let sens = SENS::regs();
        if on {
            // regi2c_ctrl_ll_i2c_saradc_enable
            I2C_ANA_MST::regs().ana_config().modify(|_, w| w.sar().clear_bit());
            I2C_ANA_MST::regs().ana_config2().modify(|_, w| w.sar_cfg2().set_bit());
            sens.sar_peri_clk_gate_conf().modify(|_, w| w.tsens_clk_en().set_bit());
            set_dac(dac);
        }
        sens.sar_tsens_ctrl().modify(|_, w| w.sar_tsens_power_up_force().bit(on));
        sens.sar_tsens_ctrl2().modify(|_, w| unsafe { w.sar_tsens_xpd_force().bits(on as u8) });
        sens.sar_tsens_ctrl().modify(|_, w| w.sar_tsens_power_up().bit(on));
    }

    fn set_dac(dac: u8) {
        unsafe { esp_rom_regi2c_write_mask(I2C_SAR_ADC, I2C_SAR_ADC_HOSTID, I2C_SARADC_TSENS_DAC, 3, 0, dac) };
    }

    /// `temperature_sensor_ll_get_raw_value`; `None` if the sensor never reports ready.
    fn raw() -> Option<u8> {
        critical_section::with(|_| {
            let ctrl = SENS::regs().sar_tsens_ctrl();
            ctrl.modify(|_, w| w.sar_tsens_dump_out().set_bit());
            let ready = (0..READY_POLLS).any(|_| ctrl.read().sar_tsens_ready().bit_is_set());
            let out = ctrl.read().sar_tsens_out().bits();
            ctrl.modify(|_, w| w.sar_tsens_dump_out().clear_bit());
            ready.then_some(out)
        })
    }

    fn celsius(raw: u8, range: usize) -> f32 {
        0.4386 * raw as f32 - 27.88 * RANGES[range].offset - 20.52
    }

    /// The range ESP-IDF's `temp_sensor_get_raw_value` moves to for a reading of `c`.
    fn range_for(c: f32) -> usize {
        if c >= RANGES[1].max {
            0
        } else if c >= RANGES[2].max {
            1
        } else if c <= RANGES[3].min {
            4
        } else if c <= RANGES[2].min {
            3
        } else {
            2
        }
    }

    /// The factory offset in eFuse `TEMP_CALIB`: 0.1 °C steps, bit 8 the sign; only on chips whose
    /// calibration block is version 1, as in ESP-IDF.
    fn calibration_c() -> f32 {
        if efuse::rtc_calib_version() != 1 {
            return 0.0;
        }
        let field: u16 = efuse::read_field_le(efuse::TEMP_CALIB);
        let tenths = (field & 0xff) as f32;
        if field & 0x100 != 0 { -tenths / 10.0 } else { tenths / 10.0 }
    }
}

#[cfg(feature = "esp32c6")]
mod imp {
    use esp_hal::delay::Delay;
    use esp_hal::peripherals::TSENS;
    use esp_hal::tsens::{Config, TemperatureSensor};

    use super::SETTLE_US;

    pub struct McuTemp(Option<TemperatureSensor<'static>>);

    impl McuTemp {
        pub fn new() -> Self {
            // SAFETY: nothing else in the firmware takes the temperature sensor peripheral.
            Self(TemperatureSensor::new(unsafe { TSENS::steal() }, Config::default()).ok())
        }

        pub fn read_c(&mut self) -> Option<f32> {
            let sensor = self.0.as_ref()?;
            sensor.power_up();
            Delay::new().delay_micros(SETTLE_US);
            let c = sensor.get_temperature().to_celsius();
            sensor.power_down();
            Some(c)
        }
    }
}

#[cfg(not(any(feature = "esp32s3", feature = "esp32c6")))]
mod imp {
    /// No chip chosen (a standalone check of this crate): no sensor.
    pub struct McuTemp;

    impl McuTemp {
        pub fn new() -> Self {
            Self
        }

        pub fn read_c(&mut self) -> Option<f32> {
            None
        }
    }
}

pub use imp::McuTemp;

impl Default for McuTemp {
    fn default() -> Self {
        Self::new()
    }
}
