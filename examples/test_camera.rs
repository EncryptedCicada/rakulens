//! Publishes a live test pattern as a Rakulens camera, without a phone.
//!
//! Generates H.264 the way the phone will (x264enc stands in for MediaCodec), then feeds the
//! access units through the real `CameraPipeline` into PipeWire. Use it to check the
//! host half of the video path:
//!
//! ```text
//! nix develop -c cargo run --example test_camera
//! pw-cli ls Node | grep -A8 rakulens        # node exists, media.class = Video/Source
//! gst-launch-1.0 pipewiresrc target-object=rakulens.test-pattern ! videoconvert ! autovideosink
//! ```
//! Or pick "Rakulens (test pattern)" as a camera in OBS / a browser. Ctrl-C to stop.
//!
//! `--format <GST_FORMAT>` overrides the raw format offered to consumers (default YUY2, see
//! `pipeline::DEFAULT_RAW_FORMAT`; `--format negotiated` lets GStreamer pick). With
//! `GST_DEBUG=pipewiresink:4` the element logs consumer-side stream errors.

use bytes::Bytes;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use rakulens::orientation::Rotation;
use rakulens::pipeline::{CameraPipeline, DEFAULT_RAW_FORMAT, PipelineSink};
use rakulens::wire::control::MediaFormat;
use rakulens::wire::reassembly::AccessUnit;
use tracing_subscriber::EnvFilter;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    gst::init().expect("GStreamer init");

    let args: Vec<String> = std::env::args().collect();
    let raw_format = match args
        .iter()
        .position(|a| a == "--format")
        .and_then(|i| args.get(i + 1).cloned())
    {
        Some(format) if format == "negotiated" => None,
        Some(format) => Some(format),
        None => Some(DEFAULT_RAW_FORMAT.to_string()),
    };

    let mut camera = CameraPipeline::new(
        PipelineSink::PipeWire {
            node_name: "rakulens.test-pattern".into(),
            description: "Rakulens (test pattern)".into(),
            raw_format: raw_format.clone(),
        },
        Some(30),
        Rotation::None,
        false,
    )
    .expect("camera pipeline (are the GStreamer plugins from `nix develop` available?)");
    println!(
        "Camera node 'Rakulens (test pattern)' published (decoder: {}, format: {}). Ctrl-C to stop.",
        camera.decoder_name(),
        raw_format.as_deref().unwrap_or("negotiated")
    );

    // Stand-in for the phone: live test pattern, encoded like MediaCodec would (zero
    // latency, a keyframe every second).
    let encoder = gst::parse::launch(
        "videotestsrc is-live=true pattern=ball \
         ! video/x-raw,width=1280,height=720,framerate=30/1 \
         ! timeoverlay \
         ! x264enc tune=zerolatency speed-preset=ultrafast key-int-max=30 bitrate=4000 \
         ! video/x-h264,stream-format=byte-stream,alignment=au,profile=constrained-baseline \
         ! appsink name=out sync=false",
    )
    .expect("encoder pipeline (x264enc comes from gst-plugins-ugly)")
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = encoder
        .by_name("out")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    encoder.set_state(gst::State::Playing).unwrap();

    while let Ok(sample) = sink.pull_sample() {
        let buffer = sample.buffer().unwrap();
        let map = buffer.map_readable().unwrap();
        let unit = AccessUnit {
            pts_ns: buffer.pts().map(|t| t.nseconds()).unwrap_or_default(),
            format: MediaFormat::H264,
            keyframe: !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT),
            codec_config: false,
            data: Bytes::copy_from_slice(&map),
        };
        if let Err(e) = camera.push(&unit) {
            eprintln!("camera pipeline failed: {e}");
            break;
        }
    }
    let _ = encoder.set_state(gst::State::Null);
}
