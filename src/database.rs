use crate::error::{DatabaseError, DatabaseResult};
use crate::model::device::DeviceMetadata;
use std::collections::HashMap;
use std::fmt::Display;

/// Cheaply copiable identifier for a registered device.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct DbKey(u32);

impl std::str::FromStr for DbKey {
    type Err = std::num::ParseIntError;

    /// Parses the same representation `Display` prints. Used by CLI style clients.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.trim().parse::<u32>().map(DbKey)
    }
}

impl Display for DbKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

// TODO: [refactor] On DB accesses, we should probably return DeviceMetadata
// directly instead of returning it wrapped in DbValue.
// Better yet we should privatize the wrapped item and have setters/getters.
/// Item entry corresponding to a DbKey.
pub struct DbValue(pub DeviceMetadata);

// TODO: [refactor] Implement a more robust key mechanism with system auto-recovery on
// key space exhaustion.
/// Primary in-memory store acting as the single source of truth for devices.
pub struct DeviceDatabase {
    entries: HashMap<DbKey, DbValue>,
    next_key: Option<DbKey>,
}
impl DeviceDatabase {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
            next_key: Some(DbKey(0)),
        }
    }

    fn increment_next_key(&mut self) {
        if let Some(key) = self.next_key {
            self.next_key = key.0.checked_add(1).map(|v| DbKey(v));
        }
    }

    pub fn insert(&mut self, item: DeviceMetadata) -> DatabaseResult<DbKey> {
        match self.next_key {
            Some(key) => {
                self.entries.insert(key, DbValue(item));
                // Keys are never reused within a session, even after removal.
                self.increment_next_key();
                Ok(key)
            }
            None => Err(DatabaseError::KeySpaceExhausted),
        }
    }

    pub fn nusb_id_from(&self, key: &DbKey) -> Option<nusb::DeviceId> {
        self.entries.get(key).map(|v| v.0.nusb_id)
    }

    /// Devices the manager should take responsibility for: anything the user selected
    /// or anything already living in (or moving into) accessory mode.
    /// See `RuntimeOptions::is_manageable`.
    pub fn get_devices_manageable(&self) -> Vec<DbKey> {
        let mut manageable: Vec<DbKey> = Vec::new();

        for (key, value) in &self.entries {
            if value.0.runtime_opts.is_manageable() {
                manageable.push(*key);
            }
        }
        manageable
    }

    /// Iterate over every entry. Used to build listings for clients.
    pub fn iter(&self) -> impl Iterator<Item = (&DbKey, &DbValue)> {
        self.entries.iter()
    }

    pub fn get(&self, key: &DbKey) -> Option<&DbValue> {
        self.entries.get(key)
    }

    pub fn get_mut(&mut self, key: &DbKey) -> Option<&mut DbValue> {
        self.entries.get_mut(key)
    }

    /// Finds an existing entry describing the same physical device as `value`.
    ///
    /// Stage 1: Both sides report a serial number and they are equal.
    ///
    /// Stage 2: Neither side reports a serial number, the existing entry is `Missing`
    /// (i.e. waiting on a reconnect) and the fallback identifier (bus + port chain) matches.
    ///
    /// \[**LIMITATION**\]: Stage 2 only considers `Missing` entries since fallback identifier
    /// may match against other device's fallback ids that were connected on the same
    /// bus + port chain previously. VID/PID is deliberately not used as an identifier since
    /// two phones of the same model share it.
    ///
    /// Returns `None` if no match is found, `Some(DbKey)` when a match is found.
    pub fn contains_get(&self, value: &DeviceMetadata) -> Option<DbKey> {
        for (db_key, db_item) in self.entries.iter() {
            match (&db_item.0.serial, &value.serial) {
                (Some(db_serial), Some(new_serial)) => {
                    if db_serial == new_serial {
                        return Some(*db_key);
                    }
                }
                (None, None) => {
                    if db_item.0.runtime_opts.state.is_missing() && db_item.0.id == value.id {
                        return Some(*db_key);
                    }
                }
                // One side has a serial and the other doesn't: never the same device.
                _ => {}
            }
        }

        None
    }

    pub fn remove(&mut self, key: &DbKey) -> Option<DbValue> {
        self.entries.remove(key)
    }
}
