use crate::database::{DbKey, DeviceDatabase};
use crate::model::device::DeviceMetadata;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Default timeout duration for expecting AOA transition.
///
/// Idea is that 3 seconds is realistically not enough for an average user
/// to switch to a different physical device on the same port and enables
/// our fallback identifier to function as a stable similarity identifier
/// within this window.
///
/// \[**NOTE**\]: Was 1 second. Re-enumeration plus kernel settle time can exceed
/// that on slower phones/hubs, so the window was widened.
pub const DEFAULT_TRANSITION_TIMEOUT: Duration = Duration::from_secs(3);

pub struct PendingTransition {
    pub initiated_at: Instant,
}

impl Default for PendingTransition {
    fn default() -> Self {
        Self {
            initiated_at: Instant::now(),
        }
    }
}

impl PendingTransition {
    /// A time bounded match comparing similary in 2 stages.
    ///
    /// Stage 1: Compare serial numbers
    ///
    /// Stage 2: Compare fallback identifier
    ///
    /// **NOTE**: Filters out devices that are not capable of true "accessory" mode.
    pub fn matches(
        &self,
        self_metadata: &DeviceMetadata,
        new_metadata: &DeviceMetadata,
        timeout: Duration,
    ) -> bool {
        if self.initiated_at.elapsed() > timeout {
            return false;
        }
        if !new_metadata.mode.is_aoa_true_accessory() {
            return false;
        }

        // Stage 1: Serial matching
        if let (Some(self_serial), Some(new_serial)) = (&self_metadata.serial, &new_metadata.serial)
        {
            if self_serial == new_serial {
                info!("Matched AOA transition via serial: {}", self_serial);
                return true;
            }
        }

        // Stage 2: fallback id matching
        if self_metadata.id == new_metadata.id {
            info!(
                "Matched AOA transition via fallback identity: {}",
                self_metadata.id
            );
            return true;
        }

        false
    }
}

// TODO: [refactor] Instead of lazily cleaning up timeouts make it run async so that timeout
// deadline notifications can trigger immediate state change broadcasts.
//
// Figure out if changes need to be made in how it handles expired db_keys

/// A transition matcher serves requests for devices anticipating transition to AOA.
pub struct TransitionMatcher {
    pending: HashMap<DbKey, PendingTransition>,
    timeout: Duration,
}

impl Default for TransitionMatcher {
    fn default() -> Self {
        Self {
            pending: HashMap::new(),
            timeout: DEFAULT_TRANSITION_TIMEOUT,
        }
    }
}

impl TransitionMatcher {
    /// Create a handle to a transition matcher.
    pub fn new(timeout: Duration) -> Self {
        Self {
            pending: HashMap::new(),
            timeout,
        }
    }

    /// Register a pending transition.
    pub fn register(&mut self, db_key: DbKey) {
        debug!(
            "Registering AOA transition as pending for device db-key: {}",
            db_key
        );
        self.pending.insert(db_key, PendingTransition::default());
    }

    /// Drop a pending transition (e.g. user deselected the device mid-transition).
    /// Returns `true` if one was pending.
    pub fn cancel(&mut self, db_key: &DbKey) -> bool {
        self.pending.remove(db_key).is_some()
    }

    /// Finds if a new device matches a registered transition.
    ///
    /// Returns a tuple of DbKey and Vec<DbKey> corresponding to
    /// a found transition match and expired keys to be pruned from manager and DB.
    pub fn find_matching_and_expired(
        &mut self,
        new_device_metadata: &DeviceMetadata,
        database: &DeviceDatabase,
    ) -> (Option<DbKey>, Vec<DbKey>) {
        let expired_keys = self.cleanup_expired();

        let mut matched_key = None;

        for (key, transition) in &self.pending {
            // Device Manager promises to keep entries with pending transitions in the DB.
            // A violation is a bug, but not one worth crashing the manager over.
            let Some(pending_metadata) = database.get(key) else {
                warn!("Pending AOA transition for db-key {key} has no DB entry. Skipping.");
                continue;
            };
            if transition.matches(&pending_metadata.0, new_device_metadata, self.timeout) {
                matched_key = Some(key.clone());
                break;
            }
        }

        // Remove settled transition entry
        if let Some(key) = matched_key {
            self.pending.remove(&key);
        }

        (matched_key, expired_keys)
    }

    fn cleanup_expired(&mut self) -> Vec<DbKey> {
        let mut expired_keys = Vec::new();

        self.pending.retain(|db_key, transition| {
            if transition.initiated_at.elapsed() > self.timeout {
                expired_keys.push(db_key.clone());
                debug!("Pruning timed out AOA transition for device with db-key: {db_key}");
                false
            } else {
                true
            }
        });

        expired_keys
    }
}
