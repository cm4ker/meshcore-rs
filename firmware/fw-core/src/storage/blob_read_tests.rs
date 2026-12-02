use super::{tests::RamFlash, *};
use embedded_storage::nor_flash::{ErrorType, NorFlashErrorKind, ReadNorFlash};

struct ReadFault {
    ram: RamFlash,
    fail_read: Option<u32>,
    fail_write: bool,
    writes: usize,
    erases: usize,
}

impl ErrorType for ReadFault {
    type Error = NorFlashErrorKind;
}

impl ReadNorFlash for ReadFault {
    const READ_SIZE: usize = 4;
    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        if self.fail_read == Some(offset) {
            return Err(NorFlashErrorKind::Other);
        }
        self.ram.read(offset, bytes)
    }
    fn capacity(&self) -> usize { self.ram.capacity() }
}

impl NorFlash for ReadFault {
    const WRITE_SIZE: usize = 4;
    const ERASE_SIZE: usize = SECTOR as usize;
    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        self.erases += 1;
        self.ram.erase(from, to)
    }
    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        self.writes += 1;
        if self.fail_write { return Err(NorFlashErrorKind::Other); }
        self.ram.write(offset, bytes)
    }
}

fn store() -> Store<ReadFault> {
    Store::with_regions(
        ReadFault { ram: RamFlash(alloc::vec![0xFF; (32 * SECTOR + MIN_COMPANION_SIZE) as usize]), fail_read: None, fail_write: false, writes: 0, erases: 0 },
        (0, 32 * SECTOR), Some((32 * SECTOR, MIN_COMPANION_SIZE)),
    )
}

fn save(s: &mut Store<ReadFault>, companion: bool, value: &[u8]) -> bool {
    if companion { s.comp_save(CompBlob::Prefs, value) } else { s.save(Blob::Prefs, value) }
}

fn load(s: &mut Store<ReadFault>, companion: bool) -> Option<Vec<u8>> {
    if companion { s.comp_load(CompBlob::Prefs) } else { s.load(Blob::Prefs) }
}

#[test]
fn unreadable_blob_slot_never_selects_an_erase_target() {
    for companion in [false, true] {
        for slot in 0..2 {
            for offset in [0, HEADER as u32] {
                let mut s = store();
                assert!(save(&mut s, companion, b"older preferences"));
                assert!(save(&mut s, companion, b"latest preferences"));
                let addresses = if companion { s.comp_blob_addr(CompBlob::Prefs) } else { s.blob_addr(Blob::Prefs) }.unwrap();
                s.flash.fail_read = Some(addresses[slot] + offset);
                let before = s.flash.ram.0.clone();
                let counts = (s.flash.writes, s.flash.erases);
                assert!(!save(&mut s, companion, b"replacement"), "companion={companion}, slot={slot}, offset={offset}");
                assert_eq!((s.flash.writes, s.flash.erases), counts);
                assert_eq!(s.flash.ram.0, before);
                s.flash.fail_read = None;
                assert_eq!(load(&mut s, companion).as_deref(), Some(&b"latest preferences"[..]));
                assert!(save(&mut s, companion, b"replacement"));
                assert_eq!(load(&mut s, companion).as_deref(), Some(&b"replacement"[..]));
            }
        }
    }
}

#[test]
fn read_error_followed_by_failed_program_keeps_latest_blob() {
    let mut s = store();
    assert!(s.save(Blob::Identity, b"older identity"));
    assert!(s.save(Blob::Identity, b"latest identity"));
    let addresses = s.blob_addr(Blob::Identity).unwrap();
    s.flash.fail_read = Some(addresses[1]);
    s.flash.fail_write = true;
    assert!(!s.save(Blob::Identity, b"replacement"));
    s.flash.fail_read = None;
    s.flash.fail_write = false;
    assert_eq!(s.load(Blob::Identity).as_deref(), Some(&b"latest identity"[..]));
}

#[test]
fn readable_corrupt_blob_slot_remains_replaceable() {
    let mut s = store();
    assert!(s.save(Blob::Prefs, b"previous preferences"));
    assert!(s.save(Blob::Prefs, b"latest preferences"));
    let addresses = s.blob_addr(Blob::Prefs).unwrap();
    s.flash.ram.0[(addresses[1] + HEADER as u32) as usize] ^= 1;
    assert!(s.save(Blob::Prefs, b"replacement"));
    assert_eq!(s.load(Blob::Prefs).as_deref(), Some(&b"replacement"[..]));
}
