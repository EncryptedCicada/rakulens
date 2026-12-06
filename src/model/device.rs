use std::fmt::Display;

use crate::model::classify::{self, AndroidLikelihood};
use crate::model::mode::DeviceMode;
use crate::model::runtime_options::RuntimeOptions;

/// Creates an almost stable identifier for a device. There is some nuance in case a device
/// switches across usb 2.0 to 3.0 topology or vice-versa.
///
/// Used as a fallback similarity index when serial number is not present.
#[derive(PartialEq)]
pub struct Identity {
    pub bus_id: String,
    pub port_chain: Vec<u8>,
}

impl Display for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Bus ID: {}, Port Chain: {:?}",
            self.bus_id, self.port_chain
        )
    }
}

// TODO: [persistence] nusb_id and id should be Option type and be set to None when persistence
// is to be honored.
pub struct DeviceMetadata {
    // An nusb opaque identifier for a device. Can refer to another device on the bus.
    // Not a unique identifier.
    pub nusb_id: nusb::DeviceId,
    /// Last seen nusb handle info for this device. Needed to `open()` the device for
    /// the AOA handshake/bulk driver since nusb has no lookup by `DeviceId`.
    ///
    /// \[**NOTE**\]: Ephemeral like `nusb_id`. Must be refreshed on every re-enumeration.
    pub nusb_info: nusb::DeviceInfo,
    /// Identity object used to match devices across re-enumeration attempts as a fallback
    /// when serial number is not available.
    pub id: Identity,
    /// Vendor ID reported by the device.
    pub vendor_id: u16,
    /// Product ID reported by the device.
    pub product_id: u16,
    /// \[**OPTIONAL**\] Manufacturer string reported by the device.
    pub manufacturer: Option<String>,
    /// \[**OPTIONAL**\] Product name string reported by the device.
    pub product: Option<String>,
    /// \[**OPTIONAL**\] Serial number string reported by the device.
    /// If present, should be used as a stable unique identifier.
    pub serial: Option<String>,
    /// One of "Standard" or "Accessory" referring to a standard
    /// and Android accessory device respectively.
    pub mode: DeviceMode,
    /// How likely this is an Android device (see `model::classify`).
    /// Used to filter device listings.
    pub likelihood: AndroidLikelihood,
    /// \[**OPTIONAL**\] Negotiated USB link speed. Reported to the accessory in Hello.
    pub speed: Option<nusb::Speed>,
    /// Extras used for servicing/managing device during program runtime.
    pub runtime_opts: RuntimeOptions,
}

impl DeviceMetadata {
    /// Creates a stable DeviceMetadata object with fields describing the usb device.
    ///
    /// **NOTE**: The id field does not carry an _absolute_ guarantee to be same for
    /// a device that switches usb topology between connections (see DeviceMetadata.id).
    ///
    /// **NOTE**: Default values for runtime_opts are used (see RuntimeOptions::default()).
    pub fn from_nusb(nusb_devinfo: &nusb::DeviceInfo) -> Self {
        let nusb_id = nusb_devinfo.id();
        let id = Identity {
            bus_id: nusb_devinfo.bus_id().to_string(),
            port_chain: nusb_devinfo.port_chain().to_vec(),
        };
        let vendor_id = nusb_devinfo.vendor_id();
        let product_id = nusb_devinfo.product_id();
        let manufacturer = nusb_devinfo.manufacturer_string().map(|s| s.to_string());
        let product = nusb_devinfo.product_string().map(|s| s.to_string());
        let serial = nusb_devinfo.serial_number().map(|s| s.to_string());

        let mode = DeviceMode::from_vid_pid(vendor_id, product_id);
        let likelihood = classify::classify(nusb_devinfo);
        let speed = nusb_devinfo.speed();

        let runtime_opts = RuntimeOptions::default();

        Self {
            nusb_id,
            nusb_info: nusb_devinfo.clone(),
            id,
            vendor_id,
            product_id,
            manufacturer,
            product,
            serial,
            mode,
            likelihood,
            speed,
            runtime_opts,
        }
    }

    /// Returns the serial number if it exists.
    pub fn has_serial(&self) -> Option<&str> {
        self.serial.as_deref()
    }
}
