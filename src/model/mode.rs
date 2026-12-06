use crate::aoa::constants::{
    GOOGLE_VID, PID_AOA_ACCESSORY, PID_AOA_ACCESSORY_ADB, PID_AOA_ACCESSORY_AUDIO,
    PID_AOA_ACCESSORY_AUDIO_ADB, PID_AOA_AUDIO, PID_AOA_AUDIO_ADB,
};

/// Possible accessory variants/communication capabilties for an Android accessory.
/// Exhaustive as of Google AOAv2.
///
/// **CAUTION**: AOAv2 audio support has been deprecated in Android 8.0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessoryType {
    /// Provides one interface with two bulk endpoints for communicating with an Android app.
    AccessoryOnly,
    /// Provides two interfaces(one for accessory, second for adb) with two bulk endpoints
    /// each for communicating with an Android app and ADB.
    /// For debugging purposes during accessory development. Available only if the user
    /// has enabled USB Debugging in the Android device settings.
    AccessoryWithAdb,
    /// \[**DEPRECATED**\] For streaming audio from an Android device to an accessory.
    AudioOnly,
    /// \[**DEPRECATED**\] For debugging purposes during accessory development with audio streaming support.
    AudioWithAdb,
    /// \[**DEPRECATED**\]
    AccessoryAndAudio,
    /// \[**DEPRECATED**\]
    AccessoryAudioAndAdb,
}

impl AccessoryType {
    /// Checks if the accessory mode is capable of arbitrary tasks (like video streaming).
    pub fn is_unbounded_accessory(&self) -> bool {
        matches!(
            self,
            Self::AccessoryOnly
                | Self::AccessoryAndAudio
                | Self::AccessoryWithAdb
                | Self::AccessoryAudioAndAdb
        )
    }
}

/// Variants indicating whether a usb device is in accessory mode or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceMode {
    #[allow(missing_docs)]
    Accessory(AccessoryType),
    Standard,
}

impl DeviceMode {
    /// Check if a pair of vendor and product ids are associated with any AOA link.
    pub fn from_vid_pid(vendor_id: u16, product_id: u16) -> Self {
        if vendor_id == GOOGLE_VID {
            match product_id {
                PID_AOA_ACCESSORY => Self::Accessory(AccessoryType::AccessoryOnly),
                PID_AOA_ACCESSORY_ADB => Self::Accessory(AccessoryType::AccessoryWithAdb),
                PID_AOA_AUDIO => Self::Accessory(AccessoryType::AudioOnly),
                PID_AOA_AUDIO_ADB => Self::Accessory(AccessoryType::AudioWithAdb),
                PID_AOA_ACCESSORY_AUDIO => Self::Accessory(AccessoryType::AccessoryAndAudio),
                PID_AOA_ACCESSORY_AUDIO_ADB => Self::Accessory(AccessoryType::AccessoryAudioAndAdb),
                _ => Self::Standard,
            }
        } else {
            Self::Standard
        }
    }

    /// Check if usb device is in Accessory mode.
    pub fn is_aoa(&self) -> bool {
        matches!(self, Self::Accessory(..))
    }

    /// Check if usb device is in Accessory mode and capable of arbitrary tasks like video streaming.
    pub fn is_aoa_true_accessory(&self) -> bool {
        matches!(self, Self::Accessory(val) if val.is_unbounded_accessory())
    }
}
