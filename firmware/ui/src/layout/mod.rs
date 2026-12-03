//! One layout per screen class, not per board: a board with a 200 x 200 e-paper or a 128 x 64
//! monochrome screen picks the class and hands it its frame buffer.

use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;

use crate::model::{Body, Page, View};
use crate::widgets::Canvas;
#[cfg(any(test, feature = "samples"))]
use crate::widgets::Recorder;

pub mod epaper_square;
pub mod epaper_wide;
pub mod mono_128x64;
pub mod tft_240x135;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    /// Square e-paper, 200 x 200 (T-Echo).
    EpaperSquare,
    /// Wide e-paper, 250 x 122 (Heltec Wireless Paper).
    EpaperWide,
    /// Monochrome OLED, 128 x 64 (Heltec V3/V4).
    Mono128x64,
    /// Colour TFT, 240 x 135, drawn in two colours (Heltec T114).
    Tft240x135,
}

impl Class {
    pub const ALL: [Class; 4] = [Class::EpaperSquare, Class::EpaperWide, Class::Mono128x64, Class::Tft240x135];

    pub fn size(self) -> Size {
        match self {
            Class::EpaperSquare => Size::new(200, 200),
            Class::EpaperWide => Size::new(250, 122),
            Class::Mono128x64 => Size::new(128, 64),
            Class::Tft240x135 => Size::new(240, 135),
        }
    }

    /// Draws `v` on `d` (cleared to paper first is the caller's business).
    #[inline]
    pub fn render<D: DrawTarget<Color = BinaryColor>>(self, v: &View, d: &mut D) {
        self.render_role::<D, true, true, true>(v, d);
    }

    /// Draws companion pages only (eliminates repeater-only pages, icons, and fonts).
    #[inline]
    pub fn render_companion<D: DrawTarget<Color = BinaryColor>>(self, v: &View, d: &mut D) {
        self.render_role::<D, false, true, false>(v, d);
    }

    /// Draws repeater pages without Wi-Fi/network (nRF52840 repeaters).
    #[inline]
    pub fn render_repeater<D: DrawTarget<Color = BinaryColor>>(self, v: &View, d: &mut D) {
        self.render_role::<D, true, false, false>(v, d);
    }

    /// Draws repeater pages including the Wi-Fi/MQTT network page (ESP32 repeaters).
    #[inline]
    pub fn render_repeater_net<D: DrawTarget<Color = BinaryColor>>(self, v: &View, d: &mut D) {
        self.render_role::<D, true, false, true>(v, d);
    }

    #[inline]
    fn render_role<D: DrawTarget<Color = BinaryColor>, const REPEATER: bool, const COMPANION: bool, const NET: bool>(
        self, v: &View, d: &mut D,
    ) {
        let s = self.size();
        let mut c = Canvas::new(d, s.width as i32, s.height as i32);
        match self {
            Class::EpaperSquare => epaper_square::draw::<D, REPEATER, COMPANION, NET>(&mut c, v),
            Class::EpaperWide => epaper_wide::draw::<D, REPEATER, COMPANION, NET>(&mut c, v),
            Class::Mono128x64 => mono_128x64::draw::<D, REPEATER, COMPANION, NET>(&mut c, v),
            Class::Tft240x135 => tft_240x135::draw::<D, REPEATER, COMPANION, NET>(&mut c, v),
        }
    }

    /// As [`Self::render`], noting where each text and icon went.
    #[cfg(any(test, feature = "samples"))]
    pub fn render_recorded<D: DrawTarget<Color = BinaryColor>>(self, v: &View, d: &mut D, rec: Option<&mut Recorder>) {
        let s = self.size();
        let mut c = Canvas::new_recorded(d, s.width as i32, s.height as i32, rec);
        match self {
            Class::EpaperSquare => epaper_square::draw::<D, true, true, true>(&mut c, v),
            Class::EpaperWide => epaper_wide::draw::<D, true, true, true>(&mut c, v),
            Class::Mono128x64 => mono_128x64::draw::<D, true, true, true>(&mut c, v),
            Class::Tft240x135 => tft_240x135::draw::<D, true, true, true>(&mut c, v),
        }
    }
}

/// The bar's title: the node's name on the home page, else the page's.
#[inline]
pub(crate) fn title<const REPEATER: bool, const COMPANION: bool, const NET: bool>(v: &View) -> &str {
    match (&v.page, &v.body) {
        (_, Body::Home { name, .. }) if COMPANION => name,
        (_, Body::Repeater(p, _)) if REPEATER => &p.name,
        (Page::Messages, _) if COMPANION => "Сообщения",
        (Page::Nearby, _) if COMPANION => "Рядом",
        (Page::Radio, _) => "Радио",
        (Page::Bluetooth, _) if COMPANION => "BLE",
        (Page::Gps, _) if COMPANION => "GPS",
        (Page::Advert, _) => "Анонс",
        (Page::PowerOff, _) if COMPANION => "Питание",
        (Page::Neighbours, _) if REPEATER => "Соседи",
        (Page::Traffic, _) if REPEATER => "Трафик",
        (Page::Power, _) if REPEATER => "Питание",
        (Page::Network, _) if NET => "Сеть",
        (Page::Update, _) if REPEATER => "OTA",
        (Page::Pull, _) if COMPANION => "OTA",
        _ => "",
    }
}

#[inline]
pub(crate) fn alert_text<const COMPANION: bool>(a: crate::model::Alert) -> &'static str {
    use crate::model::Alert;
    match a {
        Alert::AdvertSent => "Анонс OK",
        Alert::AdvertFailed => "Ошибка TX",
        Alert::BleOn if COMPANION => "BLE вкл",
        Alert::BleOff if COMPANION => "BLE выкл",
        Alert::GpsOn if COMPANION => "GPS вкл",
        Alert::GpsOff if COMPANION => "GPS выкл",
        _ => "",
    }
}

pub(crate) fn sleep_label(pw: &crate::model::PowerInfo) -> alloc::string::String {
    match pw.powersaving {
        None => "нет".into(),
        Some(false) => "выкл".into(),
        Some(true) => alloc::format!("{}%", pw.asleep_pct),
    }
}

pub(crate) fn net_rows(n: &crate::model::NetInfo) -> alloc::vec::Vec<(&'static str, alloc::string::String)> {
    use crate::model::Wifi;
    use crate::text::clean;
    let mut out = alloc::vec::Vec::new();
    match &n.wifi {
        Wifi::Off => out.push(("Wi-Fi", "нет".into())),
        Wifi::Disabled { ssid } => {
            out.push(("Wi-Fi", "выкл".into()));
            if !ssid.is_empty() {
                out.push(("Сеть", clean(ssid)));
            }
        }
        Wifi::Connecting { ssid } => {
            out.push(("Wi-Fi", "поиск...".into()));
            if !ssid.is_empty() {
                out.push(("Сеть", clean(ssid)));
            }
        }
        Wifi::Up { ssid, ip } => {
            out.push(("Wi-Fi", clean(ssid)));
            if !ip.is_empty() {
                out.push(("IP", ip.clone()));
            }
        }
    }
    let mqtt = if n.mqtt_on == 0 { "выкл".into() } else { alloc::format!("{}/{}", n.mqtt_up, n.mqtt_on) };
    out.push(("MQTT", mqtt));
    out.push(("NTP", if n.time_synced { "OK".into() } else { "нет".into() }));
    out
}

/// A screen of `size` that takes pixels anywhere and keeps the ink that fell off it.
#[cfg(any(test, feature = "samples"))]
pub struct Probe {
    size: Size,
    on: alloc::vec::Vec<bool>,
    pub outside: alloc::vec::Vec<Point>,
}

#[cfg(any(test, feature = "samples"))]
impl Probe {
    pub fn new(size: Size) -> Self {
        Self { size, on: alloc::vec![false; (size.width * size.height) as usize], outside: alloc::vec::Vec::new() }
    }

    /// The inked pixels on the screen.
    pub fn ink(&self) -> impl Iterator<Item = Point> + '_ {
        let w = self.size.width as usize;
        self.on.iter().enumerate().filter(|(_, on)| **on).map(move |(i, _)| Point::new((i % w) as i32, (i / w) as i32))
    }
}

#[cfg(any(test, feature = "samples"))]
impl OriginDimensions for Probe {
    fn size(&self) -> Size {
        // larger than the screen, so nothing is clipped before it is seen
        Size::new(4096, 4096)
    }
}

#[cfg(any(test, feature = "samples"))]
impl DrawTarget for Probe {
    type Color = BinaryColor;
    type Error = core::convert::Infallible;

    fn draw_iter<I: IntoIterator<Item = Pixel<BinaryColor>>>(&mut self, pixels: I) -> Result<(), Self::Error> {
        for Pixel(p, c) in pixels {
            if (0..self.size.width as i32).contains(&p.x) && (0..self.size.height as i32).contains(&p.y) {
                self.on[(p.y as u32 * self.size.width + p.x as u32) as usize] = c.is_on();
            } else if c.is_on() {
                self.outside.push(p);
            }
        }
        Ok(())
    }
}

/// Draws `v` and lists what went wrong: ink off the screen, texts or icons over each other.
#[cfg(any(test, feature = "samples"))]
pub fn check(class: Class, v: &View) -> alloc::vec::Vec<alloc::string::String> {
    let mut probe = Probe::new(class.size());
    let mut rec = Recorder::default();
    class.render_recorded(v, &mut probe, Some(&mut rec));
    let mut problems = rec.collisions;
    if let Some(p) = probe.outside.first() {
        problems.push(alloc::format!("{} pixels off the screen, the first at {p:?}", probe.outside.len()));
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::samples;

    #[test]
    fn every_page_fits_every_class() {
        let mut failures = alloc::vec::Vec::new();
        for class in Class::ALL {
            for (name, v) in samples::all() {
                for p in check(class, &v) {
                    failures.push(alloc::format!("{class:?} {name}: {p}"));
                }
            }
        }
        assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    }

    #[test]
    fn role_renders_match_full_render() {
        use crate::model::Alert;
        let is_companion = |v: &View| {
            matches!(
                v.body,
                Body::Home { .. }
                    | Body::Messages(..)
                    | Body::Nearby(..)
                    | Body::Radio(..)
                    | Body::Bluetooth { .. }
                    | Body::Gps(..)
                    | Body::PowerOff
                    | Body::Pull(..)
                    | Body::Advert { flood: false }
                    | Body::Off { .. }
            )
        };
        let is_repeater = |v: &View| {
            v.pin.is_none()
                && matches!(v.alert, None | Some(Alert::AdvertSent | Alert::AdvertFailed))
                && matches!(
                    v.body,
                    Body::Repeater(..)
                        | Body::Neighbours(..)
                        | Body::Traffic(..)
                        | Body::Preset(..)
                        | Body::Power(..)
                        | Body::Network(..)
                        | Body::Update(..)
                        | Body::Advert { flood: true }
                        | Body::Off { .. }
                )
        };
        for class in Class::ALL {
            for (name, v) in samples::all() {
                let mut full = Probe::new(class.size());
                class.render(&v, &mut full);
                if is_companion(&v) {
                    let mut role = Probe::new(class.size());
                    class.render_companion(&v, &mut role);
                    assert_eq!(role.on, full.on, "{class:?} {name}: render_companion diverged");
                }
                if is_repeater(&v) {
                    let mut role_net = Probe::new(class.size());
                    class.render_repeater_net(&v, &mut role_net);
                    assert_eq!(role_net.on, full.on, "{class:?} {name}: render_repeater_net diverged");
                    if !matches!(v.body, Body::Network(..)) {
                        let mut role = Probe::new(class.size());
                        class.render_repeater(&v, &mut role);
                        assert_eq!(role.on, full.on, "{class:?} {name}: render_repeater diverged");
                    }
                }
            }
        }
    }
}
