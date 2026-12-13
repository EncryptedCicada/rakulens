//! Decode pipeline with real H.264 (encoded on the fly with x264enc), into a counting sink
//! so no PipeWire daemon is needed.
//!
//! Needs the GStreamer plugin sets from the dev shell (`nix develop`). Tests skip with a
//! note when an element is missing instead of failing.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use rakulens::orientation::Rotation;
use rakulens::pipeline::{CameraPipeline, PipelineSink};
use rakulens::wire::control::MediaFormat;
use rakulens::wire::reassembly::AccessUnit;

/// Encodes `frames` frames of a test pattern into H.264 access units, the shape the phone
/// sends. Returns `None` (test skipped) when x264enc isn't installed.
fn encode_test_pattern(frames: u32, keyframe_interval: u32) -> Option<Vec<AccessUnit>> {
    gst::init().ok()?;
    for element in ["videotestsrc", "x264enc", "h264parse", "avdec_h264", "appsink"] {
        if gst::ElementFactory::find(element).is_none() {
            eprintln!("skipping: GStreamer element '{element}' not available");
            return None;
        }
    }

    let pipeline = gst::parse::launch(&format!(
        "videotestsrc num-buffers={frames} \
         ! video/x-raw,width=320,height=240,framerate=30/1 \
         ! x264enc tune=zerolatency speed-preset=ultrafast key-int-max={keyframe_interval} \
         ! video/x-h264,stream-format=byte-stream,alignment=au,profile=constrained-baseline \
         ! appsink name=out sync=false"
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = pipeline
        .by_name("out")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();

    pipeline.set_state(gst::State::Playing).unwrap();
    let mut units = Vec::new();
    while let Ok(sample) = sink.pull_sample() {
        let buffer = sample.buffer().unwrap();
        let map = buffer.map_readable().unwrap();
        units.push(AccessUnit {
            pts_ns: buffer.pts().map(|t| t.nseconds()).unwrap_or_default(),
            format: MediaFormat::H264,
            keyframe: !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT),
            codec_config: false,
            data: Bytes::copy_from_slice(&map),
        });
    }
    pipeline.set_state(gst::State::Null).unwrap();
    Some(units)
}

#[test]
fn every_frame_is_decoded() {
    let Some(units) = encode_test_pattern(30, 10) else {
        return;
    };
    assert_eq!(units.len(), 30);
    assert!(units[0].keyframe, "stream starts with a keyframe");

    let decoded = Arc::new(AtomicU64::new(0));
    let mut pipeline =
        CameraPipeline::new(PipelineSink::Counting(decoded.clone()), Some(30), Rotation::None, false).unwrap();
    for unit in &units {
        pipeline.push(unit).unwrap();
    }
    pipeline.finish(Duration::from_secs(10)).unwrap();

    assert_eq!(decoded.load(Ordering::Relaxed), 30);
}

#[test]
fn stream_joined_mid_gop_recovers_at_next_keyframe() {
    // What the decoder sees if the reassembler ever let a delta frame through first:
    // undecodable frames are skipped, decoding resumes at the next keyframe.
    let Some(units) = encode_test_pattern(30, 10) else {
        return;
    };

    let decoded = Arc::new(AtomicU64::new(0));
    let mut pipeline =
        CameraPipeline::new(PipelineSink::Counting(decoded.clone()), Some(30), Rotation::None, false).unwrap();
    // Skip the first keyframe and the 4 deltas after it.
    for unit in &units[5..] {
        let _ = pipeline.push(unit);
    }
    pipeline.finish(Duration::from_secs(10)).unwrap();

    // Frames 10..30 (from the second keyframe on) must come out; how many of the orphan
    // deltas a decoder conceals instead of skipping is decoder specific.
    assert!(decoded.load(Ordering::Relaxed) >= 20, "decoded {}", decoded.load(Ordering::Relaxed));
}

#[test]
fn quarter_turn_makes_the_picture_portrait() {
    let Some(units) = encode_test_pattern(10, 10) else {
        return;
    };
    if gst::ElementFactory::find("videoflip").is_none() {
        eprintln!("skipping: GStreamer element 'videoflip' not available");
        return;
    }

    let decoded = Arc::new(AtomicU64::new(0));
    let mut pipeline =
        CameraPipeline::new(PipelineSink::Counting(decoded.clone()), Some(30), Rotation::Clockwise90, false)
            .unwrap();
    for unit in &units {
        pipeline.push(unit).unwrap();
    }
    // Caps are fixed once the first frame reached the sink.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let caps = loop {
        if let Some(caps) = pipeline.output_caps() {
            break caps;
        }
        assert!(std::time::Instant::now() < deadline, "no caps negotiated");
        std::thread::sleep(Duration::from_millis(20));
    };
    let s = caps.structure(0).unwrap();
    // Encoded as 320x240 (landscape), out as 240x320.
    assert_eq!((s.get::<i32>("width").unwrap(), s.get::<i32>("height").unwrap()), (240, 320));
    pipeline.finish(Duration::from_secs(10)).unwrap();
}

/// Raw frames of a 64x48 test pattern after `flips` (videoflip directions, applied in order).
fn flipped_frames(flips: &[&str]) -> Option<Vec<Vec<u8>>> {
    gst::init().ok()?;
    if gst::ElementFactory::find("videoflip").is_none() {
        eprintln!("skipping: GStreamer element 'videoflip' not available");
        return None;
    }
    let chain: String = flips.iter().map(|d| format!(" ! videoflip video-direction={d}")).collect();
    let pipeline = gst::parse::launch(&format!(
        "videotestsrc num-buffers=3 pattern=smpte ! video/x-raw,format=I420,width=64,height=48 \
         {chain} ! appsink name=out sync=false"
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = pipeline.by_name("out").unwrap().downcast::<gst_app::AppSink>().unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    let mut frames = Vec::new();
    while let Ok(sample) = sink.pull_sample() {
        frames.push(sample.buffer().unwrap().map_readable().unwrap().to_vec());
    }
    pipeline.set_state(gst::State::Null).unwrap();
    Some(frames)
}

#[test]
fn mirrored_rotations_match_rotate_then_mirror() {
    // The single direction we configure must equal "rotate, then flip left-right".
    for rotation in [Rotation::None, Rotation::Clockwise90, Rotation::Upside180, Rotation::Clockwise270] {
        let Some(two_step) = flipped_frames(&[rotation.videoflip_direction(false), "horiz"]) else {
            return;
        };
        let one_step = flipped_frames(&[rotation.videoflip_direction(true)]).unwrap();
        assert_eq!(one_step, two_step, "{rotation} + mirror");
    }
    // The pattern isn't symmetric, so a wrong mapping would show: the other diagonal differs.
    let two_step = flipped_frames(&["90r", "horiz"]).unwrap();
    assert_ne!(flipped_frames(&["ur-ll"]).unwrap(), two_step);
}
