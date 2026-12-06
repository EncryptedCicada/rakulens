//! Passive classification of USB devices into "how likely is this an Android phone".
//!
//! Nothing in USB says "I am Android", so this combines descriptor signals that the OS
//! has already cached (no device I/O, no permissions needed). See the vault note
//! `Design/Device Classification` for the reasoning behind each signal.

use crate::aoa::constants::GOOGLE_VID;
use crate::model::mode::DeviceMode;

/// How likely a USB device is an Android device we can drive over AOA.
/// Ordered from least to most likely so `>=` comparisons read naturally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AndroidLikelihood {
    /// Negative filters hit (hub, pure HID/storage/audio...) or nothing points at Android.
    Unlikely,
    /// Weak evidence only, e.g. a phone vendor VID with no telling interfaces
    /// ("charging only" mode) or a PTP interface without a phone vendor VID.
    Possible,
    /// Strong evidence: ADB interface, or MTP interface on a phone vendor VID.
    Likely,
    /// Answered AOA GET_PROTOCOL with a valid version.
    Confirmed,
    /// Already enumerated in accessory mode (Google VID + AOA PID).
    Accessory,
}

impl AndroidLikelihood {
    /// Whether a device with this likelihood is shown in default listings.
    pub fn is_listed(&self) -> bool {
        *self >= Self::Possible
    }
}

// TODO: [feature] Generate this from the `android-udev-rules` project at build time
// instead of hand maintaining it.
/// Vendor IDs of manufacturers known to ship Android phones/tablets.
///
/// \[**NOTE**\]: Most of these vendors also make non-Android hardware (SSDs, docks,
/// modems), so a VID match alone is weak evidence.
const PHONE_VENDOR_IDS: &[u16] = &[
    GOOGLE_VID, // Google
    0x04E8,     // Samsung
    0x2717,     // Xiaomi
    0x2A70,     // OnePlus
    0x22B8,     // Motorola
    0x12D1,     // Huawei
    0x0FCE,     // Sony
    0x1004,     // LG
    0x22D9,     // OPPO / Realme
    0x0BB4,     // HTC
    0x17EF,     // Lenovo
    0x19D2,     // ZTE
    0x0B05,     // ASUS
    0x2B4C,     // Nothing
    0x2D95,     // vivo
    0x1EBF,     // Fairphone (older)
    0x2A45,     // Meizu
];

// USB class codes used below.
const CLASS_AUDIO: u8 = 0x01;
const CLASS_HID: u8 = 0x03;
const CLASS_PRINTER: u8 = 0x07;
const CLASS_STILL_IMAGE: u8 = 0x06;
const CLASS_MASS_STORAGE: u8 = 0x08;
const CLASS_HUB: u8 = 0x09;
const CLASS_SMART_CARD: u8 = 0x0B;
const CLASS_VIDEO: u8 = 0x0E;
const CLASS_VENDOR_SPECIFIC: u8 = 0xFF;

/// Interface class/subclass/protocol triple, decoupled from nusb so the classifier
/// can be unit tested with fake descriptor tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterfaceSignature<'a> {
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    /// Interface string descriptor (e.g. "MTP"), when the device provides one.
    pub label: Option<&'a str>,
}

impl InterfaceSignature<'_> {
    /// ADB function as defined by AOSP: FF/42/01.
    fn is_adb(&self) -> bool {
        (self.class, self.subclass, self.protocol) == (CLASS_VENDOR_SPECIFIC, 0x42, 0x01)
    }

    /// Fastboot (bootloader) is FF/42/03. Android hardware, but it can't run our app.
    fn is_fastboot(&self) -> bool {
        (self.class, self.subclass, self.protocol) == (CLASS_VENDOR_SPECIFIC, 0x42, 0x03)
    }

    /// MTP as exposed by Android: usually 06/01/01, sometimes vendor specific,
    /// in both cases commonly labelled "MTP".
    fn is_mtp_labelled(&self) -> bool {
        matches!(self.class, CLASS_STILL_IMAGE | CLASS_VENDOR_SPECIFIC)
            && self.label.is_some_and(|l| l.eq_ignore_ascii_case("mtp"))
    }

    /// 06/01/01 is shared by MTP and PTP (digital cameras use it too).
    fn is_still_image(&self) -> bool {
        (self.class, self.subclass, self.protocol) == (CLASS_STILL_IMAGE, 0x01, 0x01)
    }

    /// Interface classes that never belong to a phone on their own.
    fn is_non_phone_class(&self) -> bool {
        matches!(
            self.class,
            CLASS_AUDIO
                | CLASS_HID
                | CLASS_PRINTER
                | CLASS_MASS_STORAGE
                | CLASS_HUB
                | CLASS_SMART_CARD
                | CLASS_VIDEO
        )
    }
}

/// Classify from raw descriptor values. See `classify` for the nusb entry point.
pub fn classify_signature(
    vendor_id: u16,
    product_id: u16,
    device_class: u8,
    interfaces: &[InterfaceSignature<'_>],
) -> AndroidLikelihood {
    // Signal 1: already in accessory mode.
    if DeviceMode::from_vid_pid(vendor_id, product_id).is_aoa() {
        return AndroidLikelihood::Accessory;
    }

    // Negative filter: hubs are never phones.
    if device_class == CLASS_HUB {
        return AndroidLikelihood::Unlikely;
    }

    // Fastboot means bootloader, nothing to talk to.
    if interfaces.iter().any(|i| i.is_fastboot()) {
        return AndroidLikelihood::Unlikely;
    }

    let phone_vendor = PHONE_VENDOR_IDS.contains(&vendor_id);

    // Signal 2: ADB interface is near certain on its own.
    if interfaces.iter().any(|i| i.is_adb()) {
        return AndroidLikelihood::Likely;
    }

    // Signal 3: MTP labelled interface on a phone vendor.
    if phone_vendor && interfaces.iter().any(|i| i.is_mtp_labelled()) {
        return AndroidLikelihood::Likely;
    }

    // Negative filter: every interface belongs to a class phones don't use alone.
    if !interfaces.is_empty() && interfaces.iter().all(|i| i.is_non_phone_class()) {
        return AndroidLikelihood::Unlikely;
    }

    // Weak signals: MTP/PTP without a phone VID, or a phone VID with nothing telling
    // (e.g. "charging only" mode exposes few or no interfaces).
    if phone_vendor || interfaces.iter().any(|i| i.is_mtp_labelled() || i.is_still_image()) {
        return AndroidLikelihood::Possible;
    }

    AndroidLikelihood::Unlikely
}

/// Passive classification of a device straight from nusb's cached descriptors.
///
/// \[**NOTE**\]: Never returns `Confirmed`. That requires an active GET_PROTOCOL probe.
pub fn classify(info: &nusb::DeviceInfo) -> AndroidLikelihood {
    let interfaces: Vec<InterfaceSignature<'_>> = info
        .interfaces()
        .map(|i| InterfaceSignature {
            class: i.class(),
            subclass: i.subclass(),
            protocol: i.protocol(),
            label: i.interface_string(),
        })
        .collect();

    classify_signature(
        info.vendor_id(),
        info.product_id(),
        info.class(),
        &interfaces,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADB: InterfaceSignature = InterfaceSignature {
        class: 0xFF,
        subclass: 0x42,
        protocol: 0x01,
        label: Some("ADB Interface"),
    };
    const MTP: InterfaceSignature = InterfaceSignature {
        class: 0x06,
        subclass: 0x01,
        protocol: 0x01,
        label: Some("MTP"),
    };
    const PTP: InterfaceSignature = InterfaceSignature {
        class: 0x06,
        subclass: 0x01,
        protocol: 0x01,
        label: None,
    };
    const HID: InterfaceSignature = InterfaceSignature {
        class: 0x03,
        subclass: 0x01,
        protocol: 0x02,
        label: None,
    };

    #[test]
    fn accessory_mode_is_certain() {
        assert_eq!(
            classify_signature(0x18D1, 0x2D01, 0, &[]),
            AndroidLikelihood::Accessory
        );
    }

    #[test]
    fn adb_interface_is_likely_on_any_vendor() {
        assert_eq!(
            classify_signature(0x1234, 0x0001, 0, &[MTP, ADB]),
            AndroidLikelihood::Likely
        );
    }

    #[test]
    fn mtp_on_phone_vendor_is_likely() {
        assert_eq!(
            classify_signature(0x04E8, 0x6860, 0, &[MTP]),
            AndroidLikelihood::Likely
        );
    }

    #[test]
    fn ptp_on_unknown_vendor_is_possible() {
        assert_eq!(
            classify_signature(0x04A9, 0x0001, 0, &[PTP]),
            AndroidLikelihood::Possible
        );
    }

    #[test]
    fn phone_vendor_without_interfaces_is_possible() {
        assert_eq!(
            classify_signature(0x2717, 0xFF48, 0, &[]),
            AndroidLikelihood::Possible
        );
    }

    #[test]
    fn hid_only_device_is_unlikely_even_on_phone_vendor() {
        // e.g. a Lenovo keyboard
        assert_eq!(
            classify_signature(0x17EF, 0x6047, 0, &[HID]),
            AndroidLikelihood::Unlikely
        );
    }

    #[test]
    fn hub_is_unlikely() {
        assert_eq!(
            classify_signature(0x05E3, 0x0610, 0x09, &[]),
            AndroidLikelihood::Unlikely
        );
    }

    #[test]
    fn fastboot_is_unlikely() {
        let fastboot = InterfaceSignature {
            class: 0xFF,
            subclass: 0x42,
            protocol: 0x03,
            label: None,
        };
        assert_eq!(
            classify_signature(0x18D1, 0x4EE0, 0, &[fastboot]),
            AndroidLikelihood::Unlikely
        );
    }

    #[test]
    fn listing_threshold() {
        assert!(!AndroidLikelihood::Unlikely.is_listed());
        assert!(AndroidLikelihood::Possible.is_listed());
        assert!(AndroidLikelihood::Accessory.is_listed());
    }
}
