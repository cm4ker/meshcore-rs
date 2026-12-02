use embedded_storage::nor_flash::{ErrorType, NorFlashErrorKind};

use super::{tests::RamFlash, *};

const DATA: (u32, u32) = (0x90000, 0x2000);
const COMP: (u32, u32) = (0x9C000, MIN_COMPANION_SIZE);
const AREA: [(u32, u32); 2] = [(0x92000, 0xA000), (0x9C000, 0)];

struct FaultFlash {
    ram: RamFlash,
    write_fault: Option<(u32, usize)>,
    erase_fault: Option<(u32, usize)>,
    erased: Vec<(u32, u32)>,
    check_retirement: bool,
    read_error_after_write: bool,
    fail_header_read: bool,
}

impl ErrorType for FaultFlash {
    type Error = NorFlashErrorKind;
}

impl ReadNorFlash for FaultFlash {
    const READ_SIZE: usize = RamFlash::READ_SIZE;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        if self.fail_header_read && offset == AREA[0].0 {
            return Err(NorFlashErrorKind::Other);
        }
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
        self.erased.push((from, to));
        if let Some((at, prefix)) = self.erase_fault.filter(|&(at, _)| at == from) {
            self.erase_fault = None;
            self.ram.0[at as usize..at as usize + prefix].fill(0xFF);
            return Err(NorFlashErrorKind::Other);
        }
        self.ram.erase(from, to)
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        if offset == AREA[0].0 && bytes == [0; 8] && core::mem::take(&mut self.check_retirement) {
            // Read only the home partition: it must already hold the complete data before
            // any bit of the rescue marker is cleared, including on an interrupted write.
            let mut home = Store::with_regions(RamFlash(self.ram.0.clone()), DATA, Some(COMP)).with_companion_ring();
            assert_eq!(home.comp_load(CompBlob::Identity), Some(vec![0x42; 96]));
            assert_eq!(home.comp_load(CompBlob::Prefs).as_deref(), Some(&b"old"[..]));
            assert_eq!(home.comp_log_latest().as_deref(), Some(&b"contacts"[..]));
        }
        if let Some((_, prefix)) = self.write_fault.filter(|&(at, _)| at == offset) {
            self.write_fault = None;
            self.ram.write(offset, &bytes[..prefix.min(bytes.len())])?;
            self.fail_header_read = self.read_error_after_write;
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
        erase_fault: None,
        erased: Vec::new(),
        check_retirement: false,
        read_error_after_write: false,
        fail_header_read: false,
    });
    assert_eq!(store.mount(), Mount::Fresh);
    assert!(store.comp_save(CompBlob::Identity, &[0x42; 96]));
    assert!(store.comp_save(CompBlob::Prefs, b"old"));
    assert!(store.comp_log_append(b"contacts"));
    assert!(store.lend());
    assert!(store.lent());
    store
}

#[test]
fn failed_take_back_retirement_cannot_roll_back_a_later_acknowledged_save() {
    for prefix in 0..=8 {
        let mut store = lent_store();
        // Model the update occupying the home partition, so the retirement hook also
        // proves this call really restored it before changing authority.
        store.flash.ram.0[COMP.0 as usize..(COMP.0 + COMP.1) as usize].fill(0x33);
        let rescue = store.flash.ram.0[AREA[0].0 as usize..(AREA[0].0 + AREA[0].1) as usize].to_vec();
        store.flash.erased.clear();
        store.flash.check_retirement = true;
        store.flash.write_fault = Some((AREA[0].0, prefix));
        assert!(!store.take_back());
        assert!(store.flash.write_fault.is_none());
        assert!(!store.flash.check_retirement);
        assert_eq!(store.lent(), prefix == 0);
        assert!(store.flash.erased.iter().all(|&(from, to)| to <= AREA[0].0 || from >= AREA[0].0 + AREA[0].1));
        assert_eq!(&store.flash.ram.0[AREA[0].0 as usize + 8..(AREA[0].0 + AREA[0].1) as usize], &rescue[8..]);
        assert!(store.comp_save(CompBlob::Prefs, b"accepted after take_back"));
        let mut store = open(store.flash);
        assert!(matches!(store.mount(), Mount::Ready | Mount::Lent));
        assert_eq!(store.comp_load(CompBlob::Prefs).as_deref(), Some(&b"accepted after take_back"[..]), "retirement prefix={prefix}");
        assert!(store.take_back());
        assert_eq!(store.comp_load(CompBlob::Prefs).as_deref(), Some(&b"accepted after take_back"[..]));
    }
}

#[test]
fn failed_lend_header_commit_cannot_roll_back_a_later_acknowledged_save() {
    for prefix in 0..=16 {
        let mut store = lent_store();
        assert!(store.take_back());
        store.flash.write_fault = Some((AREA[0].0, prefix));
        assert!(!store.lend());
        assert!(store.flash.write_fault.is_none());
        assert!(store.comp_save(CompBlob::Prefs, b"accepted after lend"));
        let mut store = open(store.flash);
        assert!(matches!(store.mount(), Mount::Ready | Mount::Lent));
        assert_eq!(store.comp_load(CompBlob::Prefs).as_deref(), Some(&b"accepted after lend"[..]), "header prefix={prefix}");
        assert!(store.take_back());
        assert_eq!(store.comp_load(CompBlob::Prefs).as_deref(), Some(&b"accepted after lend"[..]));
    }
}

#[test]
fn failed_home_restore_does_not_retire_the_only_complete_copy() {
    for erase_error in [false, true] {
        let mut store = lent_store();
        if erase_error {
            store.flash.erase_fault = Some((COMP.0, 2048));
        } else {
            store.flash.write_fault = Some((COMP.0, 8));
        }
        assert!(!store.take_back());
        assert!(store.lent());
        assert_eq!(&store.flash.ram.0[AREA[0].0 as usize..AREA[0].0 as usize + 8], b"MCRS-LNT");
        assert_eq!(store.comp_load(CompBlob::Identity), Some(vec![0x42; 96]));
        assert_eq!(store.comp_log_latest().as_deref(), Some(&b"contacts"[..]));
        let mut store = open(store.flash);
        assert_eq!(store.mount(), Mount::Lent);
        assert!(store.take_back());
        assert_eq!(store.comp_load(CompBlob::Prefs).as_deref(), Some(&b"old"[..]));
    }
}

#[test]
fn unreadable_handover_marker_does_not_authorize_another_save() {
    for retiring in [false, true] {
        for prefix in [0, 8] {
            let mut store = lent_store();
            if !retiring {
                assert!(store.take_back());
            }
            store.flash.write_fault = Some((AREA[0].0, prefix));
            store.flash.read_error_after_write = true;
            assert!(!(if retiring { store.take_back() } else { store.lend() }));
            assert!(store.flash.write_fault.is_none());
            let before = store.flash.ram.0.clone();
            assert!(!store.comp_save(CompBlob::Prefs, b"unconfirmed destination"));
            assert!(!store.comp_log_append(b"unconfirmed contacts"));
            assert!(store.flash.ram.0 == before);
            // This generic read failure is not a transient NVMC hardware model. A cold
            // mount after readability returns is sufficient; do not guess the destination.
            store.flash.fail_header_read = false;
            let mut store = open(store.flash);
            assert!(matches!(store.mount(), Mount::Ready | Mount::Lent));
            assert_eq!(store.comp_load(CompBlob::Prefs).as_deref(), Some(&b"old"[..]));
            assert!(store.comp_save(CompBlob::Prefs, b"confirmed"));
            let mut store = open(store.flash);
            assert!(matches!(store.mount(), Mount::Ready | Mount::Lent));
            assert_eq!(store.comp_load(CompBlob::Prefs).as_deref(), Some(&b"confirmed"[..]));
        }
    }
}
