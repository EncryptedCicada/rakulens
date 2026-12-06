use std::time::Duration;

/// Google Inc. official USB Vendor ID used for all AOA accessories.
pub const GOOGLE_VID: u16 = 0x18D1;

// --- AOA Product IDs (PIDs) ---

/// PID 0x2D00: Standard Android Open Accessory mode (bulk data only).
pub const PID_AOA_ACCESSORY: u16 = 0x2D00;
/// PID 0x2D01: Android Open Accessory mode with ADB debugging enabled.
pub const PID_AOA_ACCESSORY_ADB: u16 = 0x2D01;
/// PID 0x2D02: Android Open Accessory 2.0 Audio mode.
pub const PID_AOA_AUDIO: u16 = 0x2D02;
/// PID 0x2D03: Android Open Accessory 2.0 Audio + ADB mode.
pub const PID_AOA_AUDIO_ADB: u16 = 0x2D03;
/// PID 0x2D04: Android Open Accessory 2.0 Accessory + Audio mode.
pub const PID_AOA_ACCESSORY_AUDIO: u16 = 0x2D04;
/// PID 0x2D05: Android Open Accessory 2.0 Accessory + Audio + ADB mode.
pub const PID_AOA_ACCESSORY_AUDIO_ADB: u16 = 0x2D05;

// --- AOA Control Transfer Request Codes (bmRequestType: 0x40 / 0xC0) ---

/// Request 51 (0x33): Returns u16 protocol version (1 for AOA 1.0, 2 for AOA 2.0).
pub const REQ_GET_PROTOCOL: u8 = 51;
/// Request 52 (0x34): Transmits metadata string descriptor to the Android OS.
pub const REQ_SEND_STRING: u8 = 52;
/// Request 53 (0x35): Requests the device to reboot its USB stack in accessory mode.
pub const REQ_ACCESSORY_START: u8 = 53;
/// Request 54 (0x36): Registers a HID device on the accessory (AOA 2.0).
pub const REQ_REGISTER_HID: u8 = 54;
/// Request 55 (0x37): Unregisters a HID device (AOA 2.0).
pub const REQ_UNREGISTER_HID: u8 = 55;
/// Request 56 (0x38): Sets the 16-bit HID report descriptor (AOA 2.0).
pub const REQ_SET_HID_REPORT_DESC: u8 = 56;
/// Request 57 (0x39): Sends a HID report event to Android (AOA 2.0).
pub const REQ_SEND_HID_EVENT: u8 = 57;
/// Request 58 (0x3A): Configures 2-channel 16-bit 44.1kHz PCM audio mode (AOA 2.0).
pub const REQ_SET_AUDIO_MODE: u8 = 58;

/// Standard AOA Accessory Interface index (Interface 0).
pub const AOA_DEFAULT_INTERFACE: u8 = 0;
/// Standard Android accessory Bulk IN endpoint address (Device -> Host, 0x81).
pub const AOA_BULK_IN_ENDPOINT: u8 = 0x81;
/// Standard Android accessory Bulk OUT endpoint address (Host -> Device, 0x02).
pub const AOA_BULK_OUT_ENDPOINT: u8 = 0x02;

/// Default timeout for AOA control transfer handshakes.
pub const AOA_CONTROL_TIMEOUT: Duration = Duration::from_millis(1000);

/// AOA 2.0 protocol version (adds 2-channel PCM audio and HID emulation).
pub const AOA_PROTOCOL_V2: u16 = 2;
/// AOA 1.0 protocol version
pub const AOA_PROTOCOL_V1: u16 = 1;
