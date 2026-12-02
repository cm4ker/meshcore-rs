use super::{CONTACTS_SAVE_INTERVAL_MS, ContactSave};
use crate::storage::{MIN_COMPANION_SIZE, Store};
use alloc::{vec, vec::Vec};
use embedded_storage::nor_flash::{ErrorType, NorFlash, NorFlashErrorKind, ReadNorFlash};

struct FaultFlash {
    bytes: Vec<u8>,
    writes: usize,
    fail_write: Option<usize>,
}

impl ErrorType for FaultFlash {
    type Error = NorFlashErrorKind;
}

impl ReadNorFlash for FaultFlash {
    const READ_SIZE: usize = 4;

    fn read(&mut self, at: u32, data: &mut [u8]) -> Result<(), Self::Error> {
        data.copy_from_slice(self.bytes.get(at as usize..at as usize + data.len()).ok_or(NorFlashErrorKind::OutOfBounds)?);
        Ok(())
    }

    fn capacity(&self) -> usize {
        self.bytes.len()
    }
}

impl NorFlash for FaultFlash {
    const WRITE_SIZE: usize = 4;
    const ERASE_SIZE: usize = 4096;

    fn write(&mut self, at: u32, data: &[u8]) -> Result<(), Self::Error> {
        let call = self.writes;
        self.writes += 1;
        if self.fail_write == Some(call) {
            return Err(NorFlashErrorKind::Other);
        }
        let out = self.bytes.get_mut(at as usize..at as usize + data.len()).ok_or(NorFlashErrorKind::OutOfBounds)?;
        for (out, byte) in out.iter_mut().zip(data) {
            *out &= byte;
        }
        Ok(())
    }

    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        self.bytes.get_mut(from as usize..to as usize).ok_or(NorFlashErrorKind::OutOfBounds)?.fill(0xff);
        Ok(())
    }
}

#[test]
fn failed_contact_write_retries_at_the_existing_interval_and_persists() {
    let flash = FaultFlash { bytes: vec![0xff; MIN_COMPANION_SIZE as usize], writes: 0, fail_write: None };
    let mut store = Store::with_regions(flash, (0, 0), Some((0, MIN_COMPANION_SIZE)));
    assert!(store.comp_log_append(b"previous contacts"));
    let writes = store.flash().writes;
    // Let the header through, then fail the body write. The old snapshot remains valid.
    store.flash().fail_write = Some(writes + 1);
    let mut save = ContactSave { pending: true, ..ContactSave::default() };
    save.poll(CONTACTS_SAVE_INTERVAL_MS, false, || store.comp_log_append(b"changed contacts"));
    assert!(save.pending, "failed storage must not consume the save request");
    assert_eq!(store.comp_log_latest().as_deref(), Some(&b"previous contacts"[..]));
    let writes = store.flash().writes;

    // The main loop may wake frequently for radio/app work; it must not retry flash each time.
    for now in CONTACTS_SAVE_INTERVAL_MS + 1..2 * CONTACTS_SAVE_INTERVAL_MS {
        save.poll(now, false, || store.comp_log_append(b"changed contacts"));
    }
    assert_eq!(store.flash().writes, writes);
    save.poll(2 * CONTACTS_SAVE_INTERVAL_MS, false, || store.comp_log_append(b"changed contacts"));
    assert!(!save.pending);
    assert_eq!(store.comp_log_latest().as_deref(), Some(&b"changed contacts"[..]));

    // Once successful, idle polls no longer write even after another interval.
    save.poll(3 * CONTACTS_SAVE_INTERVAL_MS, false, || panic!("clean contacts should not be written"));
    let flash = core::mem::replace(store.flash(), FaultFlash { bytes: Vec::new(), writes: 0, fail_write: None });
    let mut restarted = Store::with_regions(flash, (0, 0), Some((0, MIN_COMPANION_SIZE)));
    assert_eq!(restarted.comp_log_latest().as_deref(), Some(&b"changed contacts"[..]));
}

#[test]
fn repeated_failures_are_rate_limited_and_new_changes_are_coalesced() {
    let mut save = ContactSave { pending: true, ..ContactSave::default() };
    let mut attempts = 0;
    for now in 0..=3 * CONTACTS_SAVE_INTERVAL_MS {
        save.pending = true; // new contact changes do not reset the attempt deadline
        save.poll(now, false, || {
            attempts += 1;
            false
        });
    }
    assert_eq!(attempts, 3);
    assert!(save.pending);
}

#[test]
fn shutdown_save_still_bypasses_the_normal_interval() {
    let mut save = ContactSave { pending: true, ..ContactSave::default() };
    save.poll(1, true, || true);
    assert!(!save.pending);

    save.pending = true;
    save.poll(2, true, || false);
    assert!(save.pending);
    save.poll(3, false, || panic!("a failed final attempt must not start a busy retry loop"));
}
