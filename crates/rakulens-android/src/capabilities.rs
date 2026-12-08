//! What this phone can stream, and how proposals from the host are judged against it.
//!
//! Pure logic (no Android APIs): `camera::enumerate` fills a `PhoneCapabilities` from the
//! real hardware, tests build one by hand.

use rakulens_proto::control::{
    CameraInfo, CameraList, CapabilityEntry, CapabilityList, FormatProposal, MediaFormat,
    Resolution,
};

/// Frame rate assumed when the host proposes 0 (= "you choose").
pub const DEFAULT_FPS: u32 = 30;
/// Resolution assumed when the host proposes none.
pub const DEFAULT_RESOLUTION: (u32, u32) = (1280, 720);
/// Rough H.264 bits per pixel per frame for live video at good quality. Used to pick a
/// bitrate when the host leaves it to us (0 kbps).
const BITS_PER_PIXEL: f64 = 0.1;
/// Lower bound for a chosen bitrate, so tiny resolutions still look sane.
const MIN_BITRATE_KBPS: u32 = 1_000;

/// Everything the phone reports after Hello.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PhoneCapabilities {
    pub cameras: Vec<CameraInfo>,
    /// One H.264 entry per camera (v1 is H.264 only).
    pub entries: Vec<CapabilityEntry>,
}

/// Verdict on a host proposal.
#[derive(Debug, Clone, PartialEq)]
pub enum Evaluation {
    /// Proposal works as-is. Gaps the host left to us (camera, bitrate, fps 0) are filled in.
    Accept(FormatProposal),
    /// Something close works; the host may commit this instead.
    CounterOffer(FormatProposal),
    /// Nothing usable (unknown camera, or no camera can do H.264).
    Impossible,
}

impl PhoneCapabilities {
    pub fn camera_list(&self) -> CameraList {
        CameraList {
            cameras: self.cameras.clone(),
        }
    }

    pub fn capability_list(&self) -> CapabilityList {
        CapabilityList {
            entries: self.entries.clone(),
        }
    }

    /// Camera used when the host doesn't name one: the first back camera, else the first.
    pub fn default_camera_id(&self) -> Option<&str> {
        use rakulens_proto::control::CameraFacing;
        self.cameras
            .iter()
            .find(|c| c.facing() == CameraFacing::Back)
            .or_else(|| self.cameras.first())
            .map(|c| c.id.as_str())
    }

    /// Judges `proposal`: accept, counter-offer the closest supported format, or refuse.
    pub fn evaluate(&self, proposal: &FormatProposal) -> Evaluation {
        let camera_id = if proposal.camera_id.is_empty() {
            match self.default_camera_id() {
                Some(id) => id.to_string(),
                None => return Evaluation::Impossible,
            }
        } else {
            proposal.camera_id.clone()
        };

        let Some(entry) = self
            .entries
            .iter()
            .find(|e| e.camera_id == camera_id && e.format() == MediaFormat::H264)
        else {
            return Evaluation::Impossible;
        };
        if entry.supported_resolutions.is_empty() {
            return Evaluation::Impossible;
        }

        let wanted = proposal
            .resolution
            .map(|r| (r.width, r.height))
            .filter(|&(w, h)| w > 0 && h > 0)
            .unwrap_or(DEFAULT_RESOLUTION);
        let (width, height) = closest_resolution(&entry.supported_resolutions, wanted);

        let wanted_fps = if proposal.frame_rate_fps == 0 {
            DEFAULT_FPS
        } else {
            proposal.frame_rate_fps
        };
        let fps = match entry.frame_rate_range {
            Some(range) if range.max_fps > 0 => wanted_fps.clamp(range.min_fps.max(1), range.max_fps),
            _ => wanted_fps,
        };

        let mut bitrate = if proposal.target_bitrate_kbps == 0 {
            default_bitrate_kbps(width, height, fps)
        } else {
            proposal.target_bitrate_kbps
        };
        if entry.max_bitrate_kbps > 0 {
            bitrate = bitrate.min(entry.max_bitrate_kbps);
        }

        let achievable = FormatProposal {
            format: MediaFormat::H264 as i32,
            resolution: Some(Resolution { width, height }),
            frame_rate_fps: fps,
            camera_id,
            target_bitrate_kbps: bitrate,
        };

        // Filling in "you choose" fields (empty camera, 0 fps/bitrate) still counts as
        // accepting; changing anything the host asked for explicitly is a counter-offer.
        let same_format = proposal.format() == MediaFormat::H264;
        let same_size = proposal.resolution.is_none_or(|r| {
            (r.width == 0 && r.height == 0) || (r.width, r.height) == (width, height)
        });
        let same_fps = proposal.frame_rate_fps == 0 || proposal.frame_rate_fps == fps;
        let same_bitrate =
            proposal.target_bitrate_kbps == 0 || proposal.target_bitrate_kbps == bitrate;

        if same_format && same_size && same_fps && same_bitrate {
            Evaluation::Accept(achievable)
        } else {
            Evaluation::CounterOffer(achievable)
        }
    }
}

/// Supported resolution closest to `wanted`: the same aspect ratio is preferred, then the
/// smallest difference in pixel count.
fn closest_resolution(supported: &[Resolution], wanted: (u32, u32)) -> (u32, u32) {
    let wanted_aspect = wanted.0 as f64 / wanted.1 as f64;
    let wanted_area = wanted.0 as f64 * wanted.1 as f64;
    supported
        .iter()
        .map(|r| (r.width, r.height))
        .min_by(|a, b| {
            let score = |(w, h): (u32, u32)| {
                let aspect_mismatch = ((w as f64 / h as f64) - wanted_aspect).abs() > 0.01;
                let area_diff = (w as f64 * h as f64 - wanted_area).abs();
                (aspect_mismatch, area_diff)
            };
            let (aspect_a, area_a) = score(*a);
            let (aspect_b, area_b) = score(*b);
            aspect_a.cmp(&aspect_b).then(area_a.total_cmp(&area_b))
        })
        .expect("caller checked `supported` isn't empty")
}

/// Bitrate for live H.264 at decent quality when the host leaves the choice to us.
pub fn default_bitrate_kbps(width: u32, height: u32, fps: u32) -> u32 {
    let bits_per_second = width as f64 * height as f64 * fps as f64 * BITS_PER_PIXEL;
    ((bits_per_second / 1000.0) as u32).max(MIN_BITRATE_KBPS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rakulens_proto::control::{CameraFacing, FrameRateRange};

    fn res(width: u32, height: u32) -> Resolution {
        Resolution { width, height }
    }

    /// Back camera "0" (720p/1080p/480p, 15-30 fps) and front camera "1" (720p only).
    fn phone() -> PhoneCapabilities {
        PhoneCapabilities {
            cameras: vec![
                CameraInfo {
                    id: "1".into(),
                    facing: CameraFacing::Front as i32,
                    ..Default::default()
                },
                CameraInfo {
                    id: "0".into(),
                    facing: CameraFacing::Back as i32,
                    ..Default::default()
                },
            ],
            entries: vec![
                CapabilityEntry {
                    format: MediaFormat::H264 as i32,
                    supported_resolutions: vec![res(1920, 1080), res(1280, 720), res(640, 480)],
                    frame_rate_range: Some(FrameRateRange { min_fps: 15, max_fps: 30 }),
                    camera_id: "0".into(),
                    ..Default::default()
                },
                CapabilityEntry {
                    format: MediaFormat::H264 as i32,
                    supported_resolutions: vec![res(1280, 720)],
                    frame_rate_range: Some(FrameRateRange { min_fps: 15, max_fps: 30 }),
                    camera_id: "1".into(),
                    ..Default::default()
                },
            ],
        }
    }

    fn proposal(camera: &str, w: u32, h: u32, fps: u32) -> FormatProposal {
        FormatProposal {
            format: MediaFormat::H264 as i32,
            resolution: Some(res(w, h)),
            frame_rate_fps: fps,
            camera_id: camera.into(),
            target_bitrate_kbps: 0,
        }
    }

    #[test]
    fn default_camera_is_first_back_camera() {
        assert_eq!(phone().default_camera_id(), Some("0"));
    }

    #[test]
    fn supported_proposal_is_accepted_with_gaps_filled() {
        match phone().evaluate(&proposal("", 1280, 720, 30)) {
            Evaluation::Accept(p) => {
                assert_eq!(p.camera_id, "0", "default camera filled in");
                assert!(p.target_bitrate_kbps >= MIN_BITRATE_KBPS, "bitrate chosen");
            }
            other => panic!("expected Accept, got {other:?}"),
        }
    }

    #[test]
    fn unsupported_size_gets_closest_same_aspect_counter_offer() {
        // 2560x1440 isn't offered; 1920x1080 is the closest 16:9 size.
        match phone().evaluate(&proposal("0", 2560, 1440, 30)) {
            Evaluation::CounterOffer(p) => assert_eq!(p.resolution, Some(res(1920, 1080))),
            other => panic!("expected CounterOffer, got {other:?}"),
        }
    }

    #[test]
    fn fps_is_clamped_into_range() {
        match phone().evaluate(&proposal("0", 1280, 720, 60)) {
            Evaluation::CounterOffer(p) => assert_eq!(p.frame_rate_fps, 30),
            other => panic!("expected CounterOffer, got {other:?}"),
        }
    }

    #[test]
    fn front_camera_counter_offers_its_only_size() {
        match phone().evaluate(&proposal("1", 1920, 1080, 30)) {
            Evaluation::CounterOffer(p) => {
                assert_eq!(p.camera_id, "1");
                assert_eq!(p.resolution, Some(res(1280, 720)));
            }
            other => panic!("expected CounterOffer, got {other:?}"),
        }
    }

    #[test]
    fn unknown_camera_is_impossible() {
        assert_eq!(phone().evaluate(&proposal("7", 1280, 720, 30)), Evaluation::Impossible);
    }

    #[test]
    fn phone_without_cameras_is_impossible() {
        let empty = PhoneCapabilities::default();
        assert_eq!(empty.evaluate(&proposal("", 1280, 720, 30)), Evaluation::Impossible);
    }

    #[test]
    fn zero_resolution_means_default() {
        match phone().evaluate(&proposal("", 0, 0, 0)) {
            Evaluation::Accept(p) => {
                assert_eq!(p.resolution, Some(res(1280, 720)));
                assert_eq!(p.frame_rate_fps, DEFAULT_FPS);
            }
            other => panic!("expected Accept, got {other:?}"),
        }
    }
}
