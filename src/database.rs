use crate::error::{DatabaseError, DatabaseResult};
use crate::model::device::DeviceMetadata;
use crate::model::state::DeviceState;
use std::collections::HashMap;
use std::fmt::Display;

/// Cheaply copiable identifier for a registered device.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub struct DbKey(u32);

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
                Ok(key)
            }
            None => Err(DatabaseError::KeySpaceExhausted),
        }
    }

    pub fn nusb_id_from(&self, key: &DbKey) -> Option<nusb::DeviceId> {
        self.entries.get(key).map(|v| v.0.nusb_id)
    }

    pub fn get_devices_manageable(&self) -> Vec<DbKey> {
        let mut manageable: Vec<DbKey> = Vec::new();

        for (key, value) in &self.entries {
            if matches!(value.0.runtime_opts.state, DeviceState::ReadyAccessory) {
                manageable.push(key.clone());
            }
        }
        manageable
    }

    pub fn get(&self, key: &DbKey) -> Option<&DbValue> {
        self.entries.get(key)
    }

    pub fn get_mut(&mut self, key: &DbKey) -> Option<&mut DbValue> {
        self.entries.get_mut(key)
    }

    /// \[**LIMITATION**\]: Device entries without serial number are not matched against
    /// since fallback identifier may match against other device's fallback ids that were
    /// connected on the same bus + port chain previously. Instead, this uses pid and vid
    /// as the fallback identifier.
    ///
    /// Returns `None` if no match is found, `Some(DbKey)` when a match is found.
    pub fn contains_get(&self, value: &DeviceMetadata) -> Option<DbKey> {
        for (db_key, db_item) in self.entries.iter() {
            if db_item.0.serial == value.serial {
                return Some(db_key.clone());
            } else if (db_item.0.vendor_id, db_item.0.product_id)
                == (value.vendor_id, value.product_id)
            {
                return Some(db_key.clone());
            }
        }

        None
    }

    pub fn remove(&mut self, key: &DbKey) -> Option<DbValue> {
        self.entries.remove(key)
    }
}
