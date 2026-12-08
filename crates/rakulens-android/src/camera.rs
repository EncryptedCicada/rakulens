//! Camera enumeration through the Camera2 NDK (`ACameraManager`).
//!
//! A thin safe layer over the raw `ndk-sys` bindings: every native handle is owned by a
//! small struct that frees it on drop, and metadata reads go through one checked helper.
//!
//! \[**NOTE**\]: Listing cameras and reading their characteristics doesn't need the CAMERA
//! permission; opening a camera (milestone A3) does.

use std::ffi::{CStr, c_char};
use std::ptr;

use log::{debug, info, warn};
use ndk_sys::{
    ACameraIdList, ACameraManager, ACameraMetadata, ACameraMetadata_const_entry,
    acamera_metadata_tag as Tag, camera_status_t,
};
use rakulens_proto::control::{
    CameraFacing, CameraInfo, CapabilityEntry, ControlRanges, FocusMode, MediaFormat,
};
use thiserror::Error;

use crate::capabilities::{PhoneCapabilities, default_bitrate_kbps};
use crate::metadata::{fps_range, output_sizes};

// ndk-sys declares the Camera2 NDK functions but doesn't link the library providing them.
// NOTE: libcamera2ndk only exists from API 24, hence `cargo ndk -P 28`.
#[link(name = "camera2ndk")]
unsafe extern "C" {}

/// `ACAMERA_LENS_FACING_*` values.
const LENS_FACING_FRONT: u8 = 0;
const LENS_FACING_BACK: u8 = 1;
const LENS_FACING_EXTERNAL: u8 = 2;

/// `ACAMERA_CONTROL_AF_MODE_*` values we map onto the protocol's FocusMode.
const AF_MODE_OFF: u8 = 0;
const AF_MODE_AUTO: u8 = 1;
const AF_MODE_CONTINUOUS_VIDEO: u8 = 3;

#[derive(Debug, Error)]
pub enum CameraError {
    #[error("Camera NDK call {call} failed with status {status}")]
    Ndk { call: &'static str, status: i32 },
}

pub(crate) fn check(call: &'static str, status: camera_status_t) -> Result<(), CameraError> {
    if status == camera_status_t::ACAMERA_OK {
        Ok(())
    } else {
        Err(CameraError::Ndk {
            call,
            status: status.0,
        })
    }
}

/// Owned `ACameraManager`.
pub(crate) struct Manager(pub(crate) *mut ACameraManager);

impl Manager {
    pub(crate) fn new() -> Self {
        // SAFETY: plain constructor, no preconditions.
        Self(unsafe { ndk_sys::ACameraManager_create() })
    }

    /// IDs of the cameras apps may use.
    fn camera_ids(&self) -> Result<Vec<String>, CameraError> {
        let mut list: *mut ACameraIdList = ptr::null_mut();
        // SAFETY: valid manager, out-pointer to a local.
        check("ACameraManager_getCameraIdList", unsafe {
            ndk_sys::ACameraManager_getCameraIdList(self.0, &mut list)
        })?;
        let list = IdList(list);

        // SAFETY: on success `list` points to `numCameras` valid C strings, alive until
        // `IdList` drops.
        let ids = unsafe {
            let raw = &*list.0;
            (0..raw.numCameras.max(0) as usize)
                .map(|i| CStr::from_ptr(*raw.cameraIds.add(i)).to_string_lossy().into_owned())
                .collect()
        };
        Ok(ids)
    }

    pub(crate) fn characteristics(&self, camera_id: &str) -> Result<Metadata, CameraError> {
        let id = std::ffi::CString::new(camera_id).expect("camera ids contain no NUL");
        let mut metadata: *mut ACameraMetadata = ptr::null_mut();
        // SAFETY: valid manager and NUL-terminated id; out-pointer to a local.
        check("ACameraManager_getCameraCharacteristics", unsafe {
            ndk_sys::ACameraManager_getCameraCharacteristics(
                self.0,
                id.as_ptr() as *const c_char,
                &mut metadata,
            )
        })?;
        Ok(Metadata(metadata))
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        // SAFETY: created by ACameraManager_create, deleted once.
        unsafe { ndk_sys::ACameraManager_delete(self.0) }
    }
}

/// Owned `ACameraIdList`.
struct IdList(*mut ACameraIdList);

impl Drop for IdList {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: obtained from ACameraManager_getCameraIdList, deleted once.
            unsafe { ndk_sys::ACameraManager_deleteCameraIdList(self.0) }
        }
    }
}

/// Owned camera characteristics (`ACameraMetadata`).
pub(crate) struct Metadata(*mut ACameraMetadata);

impl Metadata {
    /// Raw entry for `tag`, or `None` if the device doesn't report it.
    fn entry(&self, tag: Tag) -> Option<ACameraMetadata_const_entry> {
        // SAFETY: zeroed is a valid "empty" entry (null pointer, count 0).
        let mut entry: ACameraMetadata_const_entry = unsafe { std::mem::zeroed() };
        // SAFETY: valid metadata; out-pointer to a local.
        let status = unsafe { ndk_sys::ACameraMetadata_getConstEntry(self.0, tag.0, &mut entry) };
        (status == camera_status_t::ACAMERA_OK && entry.count > 0).then_some(entry)
    }

    pub(crate) fn u8s(&self, tag: Tag) -> Vec<u8> {
        self.entry(tag)
            // SAFETY: entries of byte type expose `count` u8 values while metadata lives.
            .map(|e| unsafe { std::slice::from_raw_parts(e.data.u8_, e.count as usize) }.to_vec())
            .unwrap_or_default()
    }

    pub(crate) fn i32s(&self, tag: Tag) -> Vec<i32> {
        self.entry(tag)
            // SAFETY: entries of int32 type expose `count` i32 values while metadata lives.
            .map(|e| unsafe { std::slice::from_raw_parts(e.data.i32_, e.count as usize) }.to_vec())
            .unwrap_or_default()
    }

    fn f32s(&self, tag: Tag) -> Vec<f32> {
        self.entry(tag)
            // SAFETY: entries of float type expose `count` f32 values while metadata lives.
            .map(|e| unsafe { std::slice::from_raw_parts(e.data.f, e.count as usize) }.to_vec())
            .unwrap_or_default()
    }

    /// First rational of a rational entry as (numerator, denominator).
    fn rational(&self, tag: Tag) -> Option<(i32, i32)> {
        // SAFETY: entries of rational type expose `count` (>= 1, checked by `entry`) values.
        self.entry(tag)
            .map(|e| unsafe { ((*e.data.r).numerator, (*e.data.r).denominator) })
    }
}

impl Drop for Metadata {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: obtained from ACameraManager_getCameraCharacteristics, freed once.
            unsafe { ndk_sys::ACameraMetadata_free(self.0) }
        }
    }
}

/// Lists every camera with its H.264-feedable sizes, frame rates and control ranges.
///
/// Cameras whose characteristics can't be read are skipped (and logged) rather than failing
/// the whole list.
pub fn enumerate() -> Result<PhoneCapabilities, CameraError> {
    let manager = Manager::new();
    let mut capabilities = PhoneCapabilities::default();

    for id in manager.camera_ids()? {
        let metadata = match manager.characteristics(&id) {
            Ok(m) => m,
            Err(e) => {
                warn!("Skipping camera {id}: {e}");
                continue;
            }
        };
        let (info, entry) = describe_camera(&id, &metadata);
        info!(
            "Camera {id}: {} ({} sizes, {}-{} fps)",
            info.label,
            entry.supported_resolutions.len(),
            entry.frame_rate_range.map(|r| r.min_fps).unwrap_or_default(),
            entry.frame_rate_range.map(|r| r.max_fps).unwrap_or_default(),
        );
        if entry.supported_resolutions.is_empty() {
            debug!("Camera {id} has no encoder-friendly output sizes; not offered.");
            continue;
        }
        capabilities.cameras.push(info);
        capabilities.entries.push(entry);
    }

    Ok(capabilities)
}

fn describe_camera(id: &str, metadata: &Metadata) -> (CameraInfo, CapabilityEntry) {
    let facing = match metadata.u8s(Tag::ACAMERA_LENS_FACING).first() {
        Some(&LENS_FACING_FRONT) => CameraFacing::Front,
        Some(&LENS_FACING_BACK) => CameraFacing::Back,
        Some(&LENS_FACING_EXTERNAL) => CameraFacing::External,
        _ => CameraFacing::Unspecified,
    };
    let label = match facing {
        CameraFacing::Front => format!("Front camera ({id})"),
        CameraFacing::Back => format!("Back camera ({id})"),
        CameraFacing::External => format!("External camera ({id})"),
        CameraFacing::Unspecified => format!("Camera {id}"),
    };
    let orientation = metadata
        .i32s(Tag::ACAMERA_SENSOR_ORIENTATION)
        .first()
        .copied()
        .unwrap_or_default();

    let sizes = output_sizes(&metadata.i32s(Tag::ACAMERA_SCALER_AVAILABLE_STREAM_CONFIGURATIONS));
    let frame_rate_range = fps_range(&metadata.i32s(Tag::ACAMERA_CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES));
    let estimated_bytes_per_sec = match (sizes.first(), frame_rate_range) {
        (Some(largest), Some(range)) => {
            default_bitrate_kbps(largest.width, largest.height, range.max_fps) * 1000 / 8
        }
        _ => 0,
    };

    let info = CameraInfo {
        id: id.to_string(),
        facing: facing as i32,
        sensor_orientation_degrees: orientation.max(0) as u32,
        label,
        control_ranges: Some(control_ranges(metadata)),
    };
    let entry = CapabilityEntry {
        format: MediaFormat::H264 as i32,
        supported_resolutions: sizes,
        frame_rate_range,
        estimated_bytes_per_sec,
        camera_id: id.to_string(),
        // Unknown without querying the encoder (see MAX_PIXELS TODO).
        max_bitrate_kbps: 0,
    };
    (info, entry)
}

fn control_ranges(metadata: &Metadata) -> ControlRanges {
    let zoom = metadata.f32s(Tag::ACAMERA_CONTROL_ZOOM_RATIO_RANGE);
    let exposure = metadata.i32s(Tag::ACAMERA_CONTROL_AE_COMPENSATION_RANGE);
    let (step_numerator, step_denominator) = metadata
        .rational(Tag::ACAMERA_CONTROL_AE_COMPENSATION_STEP)
        .unwrap_or((0, 1));
    let min_focus_distance = metadata
        .f32s(Tag::ACAMERA_LENS_INFO_MINIMUM_FOCUS_DISTANCE)
        .first()
        .copied()
        .unwrap_or_default();

    let mut focus_modes = Vec::new();
    let af_modes = metadata.u8s(Tag::ACAMERA_CONTROL_AF_AVAILABLE_MODES);
    if af_modes.contains(&AF_MODE_CONTINUOUS_VIDEO) {
        focus_modes.push(FocusMode::Continuous as i32);
    }
    if af_modes.contains(&AF_MODE_AUTO) {
        focus_modes.push(FocusMode::Auto as i32);
    }
    // Manual focus needs both AF off and a lens that can actually move.
    if af_modes.contains(&AF_MODE_OFF) && min_focus_distance > 0.0 {
        focus_modes.push(FocusMode::Manual as i32);
    }

    ControlRanges {
        zoom_ratio_min: zoom.first().copied().unwrap_or(1.0),
        zoom_ratio_max: zoom.get(1).copied().unwrap_or(1.0),
        exposure_compensation_min: exposure.first().copied().unwrap_or_default(),
        exposure_compensation_max: exposure.get(1).copied().unwrap_or_default(),
        exposure_step_numerator: step_numerator,
        exposure_step_denominator: step_denominator,
        torch_available: metadata
            .u8s(Tag::ACAMERA_FLASH_INFO_AVAILABLE)
            .first()
            .is_some_and(|&v| v != 0),
        focus_modes,
        min_focus_distance_diopters: min_focus_distance,
    }
}
