use embedded_storage::nor_flash::{ErrorType, NorFlashErrorKind};

use super::{tests::RamFlash, *};

const DATA: (u32, u32) = (0x90000, 0x2000);
const COMP: (u32, u32) = (0x9C000, MIN_COMPANION_SIZE);
const AREA: [(u32, u32); 2] = [(0x92000, 0xA000), (0x9C000, 0)];

struct FaultFlash {
    ram: RamFlash,
    write_fault: Option<(u32, usize)>,
}

impl ErrorType for FaultFlash {
    type Error = NorFlashErrorKind;
}

impl ReadNorFlash for FaultFlash {
    const READ_SIZE: usize = RamFlash::READ_SIZE;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        self.ram.read(offset, bytes)
    }

    fn capacity(&self) -> usize {
        self.ram.capacity()
    }
}

impl NorFlash for FaultFlash {
    const WRITE_SIZE: usize = RamFlash::WRITE_SIZE;
    const ERASE_SIZE: usize = RamFlash::ERASE_SIZE;

    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        self.ram.erase(from, to)
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        if let Some((_, prefix)) = self.write_fault.filter(|&(at, _)| at == offset) {
            self.write_fault = None;
            self.ram.write(offset, &bytes[..prefix.min(bytes.len())])?;
            return Err(NorFlashErrorKind::Other);
        }
        self.ram.write(offset, bytes)
    }
}

fn open(flash: FaultFlash) -> Store<FaultFlash> {
    Store::with_regions(flash, DATA, Some(COMP)).with_lending(AREA, None)
}

fn lent_store() -> Store<FaultFlash> {
    let mut store = open(FaultFlash {
        ram: RamFlash(vec![0xFF; 0xD5000]),
        write_fault: None,
    });
    assert_eq!(store.mount(), Mount::Fresh);
    assert!(store.comp_save(CompBlob::Identity, &[0x42; 96]));
    assert!(store.comp_save(CompBlob::Prefs, b"old"));
    assert!(store.lend());
    assert!(store.lent());
    store
}

#[test]
fn rescue_append_never_acknowledges_data_hidden_after_a_failed_header() {
    for prefix in 0..=12 {
        let mut store = lent_store();
        let at = AREA[0].0 + store.lent_usage().unwrap().0;
        store.flash.write_fault = Some((at, prefix));
        assert!(!store.comp_save(CompBlob::Prefs, b"failed"));
        assert!(store.flash.write_fault.is_none());
        let saved = store.comp_save(CompBlob::Prefs, b"next");
        let expected = if saved { &b"next"[..] } else { &b"old"[..] };
        assert_eq!(store.comp_load(CompBlob::Prefs).as_deref(), Some(expected), "header prefix={prefix}, saved={saved}");
        let mut store = open(store.flash);
        assert_eq!(store.mount(), Mount::Lent);
        assert_eq!(store.comp_load(CompBlob::Prefs).as_deref(), Some(expected));
        assert!(store.take_back());
        assert_eq!(store.comp_load(CompBlob::Prefs).as_deref(), Some(expected));
    }
}

#[test]
fn rescue_append_can_continue_after_a_failed_body() {
    for prefix in 0..=6 {
        let mut store = lent_store();
        let at = AREA[0].0 + store.lent_usage().unwrap().0 + 12;
        store.flash.write_fault = Some((at, prefix));
        assert!(!store.comp_save(CompBlob::Prefs, b"failed"));
        assert!(store.flash.write_fault.is_none());
        assert!(store.comp_save(CompBlob::Prefs, b"next"));
        assert_eq!(store.comp_load(CompBlob::Prefs).as_deref(), Some(&b"next"[..]));
        let mut store = open(store.flash);
        assert_eq!(store.mount(), Mount::Lent);
        assert_eq!(store.comp_load(CompBlob::Prefs).as_deref(), Some(&b"next"[..]));
    }
}

