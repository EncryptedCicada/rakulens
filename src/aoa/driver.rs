use crate::aoa::constants::*;
use crate::error::{AoaError, AoaResult};
use nusb::descriptors::TransferType;
use nusb::io::{EndpointRead, EndpointWrite};
use nusb::transfer::{Bulk, Direction, In, Out};
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};
use tracing::info;

/// Size of each bulk transfer handed to the OS (rounded up to the endpoint's max packet
/// size by nusb). 64 KiB keeps syscall/URB overhead low at video bitrates while a single
/// transfer still completes quickly.
pub const BULK_TRANSFER_SIZE: usize = 64 * 1024;

/// Number of IN transfers kept queued. With more than one, the host controller keeps
/// receiving into the next buffer while we process the previous one; with exactly one,
/// throughput collapses to one round trip per transfer.
pub const BULK_IN_TRANSFERS: usize = 4;

/// Active full-duplex streaming driver for an AOA accessory.
///
/// Usually split right away (`split`) so a reader task and a writer task can run
/// concurrently.
pub struct AoaBulkDriver {
    reader: AoaReader,
    writer: AoaWriter,
}

impl AoaBulkDriver {
    /// Asynchronously opens and binds to an Android accessory.
    ///
    /// Claims the accessory interface (interface 0) and locates its bulk IN/OUT endpoints
    /// from the interface descriptor rather than assuming addresses.
    /// `AOA_BULK_IN_ENDPOINT`/`AOA_BULK_OUT_ENDPOINT` (0x81/0x02) are what most phones use,
    /// but the AOA spec doesn't guarantee them.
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

        let (mut in_address, mut out_address) = (None, None);
        if let Some(descriptor) = interface.descriptor() {
            for endpoint in descriptor.endpoints() {
                if endpoint.transfer_type() != TransferType::Bulk {
                    continue;
                }
                match endpoint.direction() {
                    Direction::In => in_address = in_address.or(Some(endpoint.address())),
                    Direction::Out => out_address = out_address.or(Some(endpoint.address())),
                }
            }
        }

        let (Some(in_address), Some(out_address)) = (in_address, out_address) else {
            return Err(AoaError::NoBulkEndpoints {
                has_in: in_address.is_some(),
                has_out: out_address.is_some(),
            });
        };

        let in_endpoint = interface
            .endpoint::<Bulk, In>(in_address)
            .map_err(AoaError::EndpointDiscoveryFailed)?;

        let out_endpoint = interface
            .endpoint::<Bulk, Out>(out_address)
            .map_err(AoaError::EndpointDiscoveryFailed)?;

        info!(
            "Claimed interface {} with endpoints (in: 0x{:02x}, out: 0x{:02x}).",
            AOA_DEFAULT_INTERFACE, in_address, out_address
        );
        if (in_address, out_address) != (AOA_BULK_IN_ENDPOINT, AOA_BULK_OUT_ENDPOINT) {
            info!("Accessory uses non-default endpoint addresses.");
        }

        Ok(Self {
            reader: AoaReader {
                inner: in_endpoint
                    .reader(BULK_TRANSFER_SIZE)
                    .with_num_transfers(BULK_IN_TRANSFERS),
            },
            writer: AoaWriter {
                inner: out_endpoint.writer(BULK_TRANSFER_SIZE),
            },
        })
    }

    /// Splits the driver into independent read and write halves.
    pub fn split(self) -> (AoaReader, AoaWriter) {
        (self.reader, self.writer)
    }
}

/// Receiving half: a byte stream from the phone.
///
/// \[**NOTE**\]: Chunks don't line up with protocol messages. Feed them into
/// `wire::framing::EnvelopeDecoder`.
pub struct AoaReader {
    inner: EndpointRead<Bulk>,
}

impl AoaReader {
    /// Reads whatever bytes are available into `buf`, waiting until at least one arrives.
    /// Returns `Ok(0)` at end of stream.
    pub async fn read_chunk(&mut self, buf: &mut [u8]) -> AoaResult<usize> {
        self.inner
            .read(buf)
            .await
            .map_err(AoaError::BulkReadFailed)
    }
}

/// Lets sessions treat the reader as a plain tokio byte stream (and tests substitute an
/// in-memory pipe).
impl AsyncRead for AoaReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

/// Sending half: a byte stream to the phone.
pub struct AoaWriter {
    inner: EndpointWrite<Bulk>,
}

impl AoaWriter {
    /// Writes `bytes` and pushes them to the phone immediately.
    ///
    /// \[**NOTE**\]: Ends with a short or zero-length packet (`flush_end`). On the Android
    /// side a `read()` on the accessory only returns when a USB transfer completes, and a
    /// transfer whose size is an exact multiple of the max packet size isn't complete until
    /// a short/zero-length packet follows. A plain `flush` would leave such messages stuck
    /// on the phone until more data arrives.
    pub async fn send(&mut self, bytes: &[u8]) -> AoaResult<()> {
        self.inner
            .write_all(bytes)
            .await
            .map_err(AoaError::BulkWriteFailed)?;
        self.inner
            .flush_end_async()
            .await
            .map_err(AoaError::BulkWriteFailed)
    }
}
