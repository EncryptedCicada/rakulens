use crate::aoa::constants::*;
use crate::error::{AoaError, AoaResult};
use bytes::Bytes;
use nusb::Endpoint;
use nusb::transfer::{Buffer, Bulk, In, Out};
use tracing::info;

/// Active full-duplex streaming driver for an AOA accessory.
pub struct AoaBulkDriver {
    in_endpoint: Endpoint<Bulk, In>,
    out_endpoint: Endpoint<Bulk, Out>,
}

impl AoaBulkDriver {
    /// Asynchronously opens and binds to an Android accessory.
    /// Protocol enforces interface 0 and bulk_in 0x81 and bulk_out 0x02
    pub async fn open(device_info: &nusb::DeviceInfo) -> AoaResult<Self> {
        let device = device_info
            .open()
            .await
            .map_err(AoaError::DeviceOpenFailed)?;

        let interface = device
            .claim_interface(AOA_DEFAULT_INTERFACE)
            .await
            .map_err(|e| AoaError::InterfaceClaimFailed {
                interface: AOA_DEFAULT_INTERFACE,
                source: e,
            })?;

        let in_endpoint = interface
            .endpoint::<Bulk, In>(AOA_BULK_IN_ENDPOINT)
            .map_err(AoaError::EndpointDiscoveryFailed)?;

        let out_endpoint = interface
            .endpoint::<Bulk, Out>(AOA_BULK_OUT_ENDPOINT)
            .map_err(AoaError::EndpointDiscoveryFailed)?;

        info!(
            "Claimed interface {} with endpoints (in: 0x{:02x}, out: 0x{:02x}).",
            AOA_DEFAULT_INTERFACE, AOA_BULK_IN_ENDPOINT, AOA_BULK_OUT_ENDPOINT
        );

        Ok(Self {
            in_endpoint,
            out_endpoint,
        })
    }

    /// Asynchronously reads an incoming packet from the Android accessory.
    pub async fn read_packet(&mut self, max_len: usize) -> AoaResult<Bytes> {
        self.in_endpoint.submit(Buffer::new(max_len));

        let completion = self.in_endpoint.next_complete().await;
        let buffer = completion.into_result().map_err(AoaError::BulkReadFailed)?;

        Ok(Bytes::copy_from_slice(&buffer))
    }

    /// Asynchronously sends packets to the Android accessory.
    pub async fn write_packet(&mut self, data: &[u8]) -> AoaResult<()> {
        self.out_endpoint.submit(Buffer::from(data.to_vec()));

        let completion = self.out_endpoint.next_complete().await;
        completion
            .into_result()
            .map_err(AoaError::BulkWriteFailed)?;

        Ok(())
    }
}
