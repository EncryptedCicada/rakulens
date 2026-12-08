//! Parsing of Camera2 characteristics arrays into protocol types.
//!
//! Kept free of NDK calls (unlike `camera`) so it builds and is tested on the desktop.

use rakulens_proto::control::{FrameRateRange, Resolution};

/// `AIMAGE_FORMAT_PRIVATE`: the opaque format used for Surface outputs such as a MediaCodec
/// input surface. Its sizes are the ones the camera can feed the encoder.
const FORMAT_PRIVATE: i32 = 0x22;
/// `AIMAGE_FORMAT_YUV_420_888`: fallback list on devices that don't report PRIVATE sizes.
const FORMAT_YUV_420_888: i32 = 0x23;
/// `ACAMERA_SCALER_AVAILABLE_STREAM_CONFIGURATIONS_OUTPUT`.
const STREAM_CONFIGURATION_OUTPUT: i32 = 0;

/// Upper bound offered to the host. H.264 encoders on phones handle 1080p30 reliably; larger
/// sizes depend on the encoder's level support, which the NDK can't query.
// TODO: [feature] Query real encoder limits (MediaCodecInfo via JNI) and offer 4K where
// supported.
const MAX_PIXELS: u32 = 1920 * 1080;
/// Smallest size worth offering.
const MIN_WIDTH: u32 = 320;
const MIN_HEIGHT: u32 = 240;

/// Output sizes usable as encoder input, largest first.
///
/// `configurations` is a flat list of (format, width, height, input) quadruples.
pub fn output_sizes(configurations: &[i32]) -> Vec<Resolution> {
    let sizes_for = |format: i32| -> Vec<Resolution> {
        let mut sizes: Vec<Resolution> = configurations
            .chunks_exact(4)
            .filter(|c| c[0] == format && c[3] == STREAM_CONFIGURATION_OUTPUT)
            .map(|c| (c[1].max(0) as u32, c[2].max(0) as u32))
            .filter(|&(w, h)| {
                w >= MIN_WIDTH && h >= MIN_HEIGHT && w * h <= MAX_PIXELS && w % 2 == 0 && h % 2 == 0
            })
            .map(|(width, height)| Resolution { width, height })
            .collect();
        sizes.sort_by_key(|r| std::cmp::Reverse(r.width * r.height));
        sizes.dedup();
        sizes
    };

    let private = sizes_for(FORMAT_PRIVATE);
    if private.is_empty() {
        sizes_for(FORMAT_YUV_420_888)
    } else {
        private
    }
}

/// Overall frame rate span from the AE target ranges, a flat list of (min, max) pairs.
pub fn fps_range(ranges: &[i32]) -> Option<FrameRateRange> {
    let pairs: Vec<(i32, i32)> = ranges.chunks_exact(2).map(|p| (p[0], p[1])).collect();
    let min = pairs.iter().map(|p| p.0).min()?;
    let max = pairs.iter().map(|p| p.1).max()?;
    Some(FrameRateRange {
        min_fps: min.max(1) as u32,
        max_fps: max.max(1) as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_output_sizes_are_filtered_and_sorted() {
        // (format, width, height, input) quadruples.
        let configs = [
            FORMAT_PRIVATE, 1280, 720, 0,
            FORMAT_PRIVATE, 3840, 2160, 0, // above MAX_PIXELS
            FORMAT_PRIVATE, 1920, 1080, 0,
            FORMAT_PRIVATE, 1920, 1080, 1, // input stream, not an output
            FORMAT_PRIVATE, 176, 144, 0,   // too small
            FORMAT_YUV_420_888, 640, 480, 0, // other format
            FORMAT_PRIVATE, 1280, 720, 0,  // duplicate
        ];
        let sizes: Vec<(u32, u32)> = output_sizes(&configs).iter().map(|r| (r.width, r.height)).collect();
        assert_eq!(sizes, [(1920, 1080), (1280, 720)]);
    }

    #[test]
    fn yuv_sizes_are_the_fallback_without_private_ones() {
        let configs = [FORMAT_YUV_420_888, 640, 480, 0];
        let sizes: Vec<(u32, u32)> = output_sizes(&configs).iter().map(|r| (r.width, r.height)).collect();
        assert_eq!(sizes, [(640, 480)]);
    }

    #[test]
    fn fps_range_spans_all_pairs() {
        let range = fps_range(&[15, 30, 30, 30, 7, 60]).unwrap();
        assert_eq!((range.min_fps, range.max_fps), (7, 60));
        assert!(fps_range(&[]).is_none());
    }
}
