use crate::error::Result;
use crate::{
    database::{DbKey, DbValue},
    wire::control::{CapabilityList, ControlSet, FormatProposal},
};
use tokio::sync::oneshot;

/* TODO: [refactor]
 * 1. Group commands into logical groups.
 * 2. Add separate commands to set/change timeout defaults.
 * 3. Add command to set persistence for a device.
*/
pub enum ManagerCommand {
    SelectDevice {
        identity: DbKey,
        reply: oneshot::Sender<Result<()>>,
    },

    DeselectDevice {
        identity: DbKey,
        reply: oneshot::Sender<Result<()>>,
    },

    ListDevices {
        reply: oneshot::Sender<Vec<DbValue>>,
    },

    RenameDisplayName {
        identity: DbKey,
        name: String,
        reply: oneshot::Sender<Result<()>>,
    },

    GetCapabilities {
        identity: DbKey,
        reply: oneshot::Sender<Result<CapabilityList>>,
    },

    ProbeAndCommit {
        identity: DbKey,
        proposal: FormatProposal,
        reply: oneshot::Sender<Result<()>>,
    },

    SetCameraControls {
        identity: DbKey,
        control_set: ControlSet,
        reply: oneshot::Sender<Result<()>>,
    },
}
