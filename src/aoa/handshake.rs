use crate::{
    aoa::config::{AccessoryConfig, StringId},
    aoa::constants::*,
    error::{AoaError, AoaResult},
};
use nusb::transfer::{ControlIn, ControlOut, ControlType, Recipient};
use tracing::info;

/// Triggers a standard Android device into AOA accessory mode.
pub async fn trigger_aoa_mode(
    device_info: &nusb::DeviceInfo,
    aoa_config: &AccessoryConfig,
) -> AoaResult<()> {
    info!("Opening device {:?} for AOA handshake", device_info.id());
    let device = device_info
        .open()
        .await
        .map_err(AoaError::DeviceOpenFailed)?;

    // NOTE: This has some limitation on Windows
    // Control transfers are issued on the device itself instead of a claimed interface.
    // In normal mode interface 0 is usually MTP and may be held by gvfs/kio, which made
    // claiming it fail. nusb supports device level control transfers on Linux, macOS and
    // Android but not on Windows (there an interface must be claimed first).
    let proto_resp = device
        .control_in(
            ControlIn {
                control_type: ControlType::Vendor,
                recipient: Recipient::Device,
                request: REQ_GET_PROTOCOL,
                value: 0,
                index: 0,
                length: 2,
            },
            AOA_CONTROL_TIMEOUT,
        )
        .await
        .map_err(AoaError::GetProtocolFailed)?;

    // AOA protocol defined
    if proto_resp.len() != 2 {
        return Err(AoaError::InvalidProtocolResponseLength {
            received: proto_resp.len(),
        });
    }
    let protocol_version = u16::from_le_bytes([proto_resp[0], proto_resp[1]]);
    info!(
        "Android Device supports AOA protocol version: {}",
        protocol_version
    );
    if protocol_version < AOA_PROTOCOL_V1.into() {
        return Err(AoaError::UnsupportedProtocolVersion {
            version: protocol_version,
            required: AOA_PROTOCOL_V1,
        });
    }

    let strings: [(StringId, Option<&str>); 6] = [
        (StringId::Manufacturer, Some(&aoa_config.manufacturer)),
        (StringId::Model, Some(&aoa_config.model)),
        (StringId::Description, aoa_config.description.as_deref()),
        (StringId::Version, aoa_config.version.as_deref()),
        (StringId::Uri, aoa_config.uri.as_deref()),
        (StringId::SerialNumber, aoa_config.serial_number.as_deref()),
    ];

    for (string_id, maybe_text) in strings {
        if let Some(text) = maybe_text {
            let mut string_bytes = text.as_bytes().to_vec();
            string_bytes.push(0); // Null terminator

            device
                .control_out(
                    ControlOut {
                        control_type: ControlType::Vendor,
                        recipient: Recipient::Device,
                        request: REQ_SEND_STRING,
                        value: 0,
                        index: string_id as u16,
                        data: &string_bytes,
                    },
                    AOA_CONTROL_TIMEOUT,
                )
                .await
                .map_err(|e| AoaError::SendStringFailed {
                    string_id: string_id as u16,
                    name: string_id.name(),
                    source: e,
                })?;
        }
    }

    info!("Sending AOA ACCESSORY_START command.");
    device
        .control_out(
            ControlOut {
                control_type: ControlType::Vendor,
                recipient: Recipient::Device,
                request: REQ_ACCESSORY_START,
                value: 0,
                index: 0,
                data: &[],
            },
            AOA_CONTROL_TIMEOUT,
        )
        .await
        .map_err(AoaError::AccessoryStartFailed)?;

    // Note: The device immediately resets and drops the USB connection here.
    info!("AOA ACCESSORY_START sent successfully. Awaiting USB re-enumeration.");
    Ok(())
}
