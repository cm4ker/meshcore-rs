use embedded_storage::nor_flash::{ErrorType, NorFlashErrorKind};

use super::{tests::RamFlash, *};

const COMP: (u32, u32) = (16 * SECTOR, 86 * SECTOR);
const AREA: [(u32, u32); 2] = [(102 * SECTOR, 5 * SECTOR), (107 * SECTOR, 7 * SECTOR)];
const OLD: [u8; 300] = [0x11; 300];
const LATEST: [u8; 320] = [0x22; 320];
const NEXT: [u8; 340] = [0x33; 340];

struct ReadFaultFlash {
    ram: RamFlash,
    fail_at: Option<u32>,
    erases: usize,
    writes: usize,
}

impl ErrorType for ReadFaultFlash {
    type Error = NorFlashErrorKind;
}

impl ReadNorFlash for ReadFaultFlash {
    const READ_SIZE: usize = RamFlash::READ_SIZE;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        if self.fail_at == Some(offset) {
            return Err(NorFlashErrorKind::Other);
        }
        self.ram.read(offset, bytes)
    }

    fn capacity(&self) -> usize {
        self.ram.capacity()
    }
}

impl NorFlash for ReadFaultFlash {
    const WRITE_SIZE: usize = RamFlash::WRITE_SIZE;
    const ERASE_SIZE: usize = RamFlash::ERASE_SIZE;

    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        self.erases += 1;
        self.ram.erase(from, to)
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        self.writes += 1;
        self.ram.write(offset, bytes)
    }
}

#[derive(Clone, Copy)]
enum ReadFault {
    FirstHeader,
    LaterHeader,
    LatestCrc,
}

fn open(flash: ReadFaultFlash, lending: bool) -> Store<ReadFaultFlash> {
    let store = Store::with_regions(flash, (0, COMP.0), Some(COMP));
    if lending { store.with_lending(AREA, None) } else { store }
}

fn cold_store(fault: ReadFault, lending: bool) -> Store<ReadFaultFlash> {
    let flash = ReadFaultFlash {
        ram: RamFlash(vec![0xFF; (114 * SECTOR) as usize]),
        fail_at: None,
        erases: 0,
        writes: 0,
    };
    let mut store = open(flash, lending);
    if lending {
        assert_eq!(store.mount(), Mount::Fresh);
    }
    assert!(store.comp_log_append(&OLD));
    assert!(store.comp_log_append(&LATEST));
    let first = store.log_range().unwrap().0;
    let latest = first + (HEADER + OLD.len()).next_multiple_of(4) as u32;
    let at = match fault {
        ReadFault::FirstHeader => first,
        ReadFault::LaterHeader => latest,
        ReadFault::LatestCrc => latest + HEADER as u32,
    };
    let mut store = open(store.flash, lending);
    if lending {
        assert_eq!(store.mount(), Mount::Ready);
    }
    store.flash.fail_at = Some(at);
    store.flash.erases = 0;
    store.flash.writes = 0;
    store
}

fn assert_untouched(store: &Store<ReadFaultFlash>, before: &[u8]) {
    assert_eq!((store.flash.erases, store.flash.writes), (0, 0));
    assert!(store.flash.ram.0 == before);
    assert_eq!(store.log_head, None, "an incomplete scan must not be cached");
}

fn check_cold_append(fault: ReadFault) {
    let mut store = cold_store(fault, false);
    let before = store.flash.ram.0.clone();
    assert!(!store.comp_log_append(&NEXT));
    assert_untouched(&store, &before);

    store.flash.fail_at = None;
    assert_eq!(store.comp_log_latest().as_deref(), Some(LATEST.as_slice()));
    assert!(store.comp_log_append(&NEXT));
    assert_eq!(store.comp_log_latest().as_deref(), Some(NEXT.as_slice()));
}

#[test]
fn cold_append_aborts_on_first_header_read_error() {
    check_cold_append(ReadFault::FirstHeader);
}

#[test]
fn cold_append_aborts_on_later_header_read_error() {
    check_cold_append(ReadFault::LaterHeader);
}

#[test]
fn cold_append_aborts_on_payload_crc_read_error() {
    check_cold_append(ReadFault::LatestCrc);
}

#[test]
fn failed_load_does_not_cache_a_partial_scan() {
    for fault in [ReadFault::FirstHeader, ReadFault::LaterHeader, ReadFault::LatestCrc] {
        let mut store = cold_store(fault, false);
        let before = store.flash.ram.0.clone();
        assert_eq!(store.comp_log_latest(), None);
        assert_untouched(&store, &before);
        // A later save must still retry the failing scan instead of using a partial head.
        assert!(!store.comp_log_append(&NEXT));
        assert_untouched(&store, &before);
        store.flash.fail_at = None;
        assert_eq!(store.comp_log_latest().as_deref(), Some(LATEST.as_slice()));
    }
}

fn check_lend(fault: ReadFault) {
    let mut store = cold_store(fault, true);
    let before = store.flash.ram.0.clone();
    assert!(!store.lend());
    assert!(!store.lent());
    assert_untouched(&store, &before);

    store.flash.fail_at = None;
    assert_eq!(store.comp_log_latest().as_deref(), Some(LATEST.as_slice()));
    assert!(store.lend());
    assert!(store.lent());
    assert_eq!(store.comp_log_latest().as_deref(), Some(LATEST.as_slice()));
}

#[test]
fn lend_aborts_on_first_header_read_error() {
    check_lend(ReadFault::FirstHeader);
}

#[test]
fn lend_aborts_on_later_header_read_error() {
    check_lend(ReadFault::LaterHeader);
}

#[test]
fn lend_aborts_on_payload_crc_read_error() {
    check_lend(ReadFault::LatestCrc);
}

#[test]
fn readable_crc_mismatch_still_falls_back_to_previous_snapshot() {
    let mut store = cold_store(ReadFault::LatestCrc, false);
    let at = store.flash.fail_at.take().unwrap();
    store.flash.ram.0[at as usize] ^= 1;
    assert_eq!(store.comp_log_latest().as_deref(), Some(OLD.as_slice()));
    assert!(store.comp_log_append(&NEXT));
    assert_eq!(store.comp_log_latest().as_deref(), Some(NEXT.as_slice()));
}
