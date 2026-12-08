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
        CameraPipeline::new(PipelineSink::Counting(decoded.clone()), Some(30)).unwrap();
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
        CameraPipeline::new(PipelineSink::Counting(decoded.clone()), Some(30)).unwrap();
    // Skip the first keyframe and the 4 deltas after it.
    for unit in &units[5..] {
        let _ = pipeline.push(unit);
    }
    pipeline.finish(Duration::from_secs(10)).unwrap();

    // Frames 10..30 (from the second keyframe on) must come out; how many of the orphan
    // deltas a decoder conceals instead of skipping is decoder specific.
    assert!(decoded.load(Ordering::Relaxed) >= 20, "decoded {}", decoded.load(Ordering::Relaxed));
}
