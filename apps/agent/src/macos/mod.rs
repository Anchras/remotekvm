// macOS capture + encode pipeline.
//
// The same SCStream delivers the system audio, which goes out as Opus on its own track.
//
// Path: ScreenCaptureKit (SCStream) -> CVPixelBuffer -> VTCompressionSession (H.264) -> Annex B NALs.
// Capture and encode share the SCStream sample-handler dispatch queue, so encode is invoked
// synchronously on the capture callback — keeps end-to-end pipeline depth at one frame.

use anyhow::Result;
use bytes::Bytes;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinHandle;
use webrtc::media::Sample;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

pub mod annex_b;
pub mod audio;
pub mod capture;
pub mod encode;

use crate::audio::{AudioPacket, OpusEncoder, BITRATE_KBPS, OPUS_CHANNELS, OPUS_SAMPLE_RATE};
use capture::{Capturer, CapturerConfig};
use encode::{EncodedFrame, Encoder, EncoderConfig};

#[derive(Debug, Clone)]
pub struct VideoConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

pub struct VideoPipeline {
    capturer: Option<Capturer>,
    encoder: Arc<Encoder>,
    drain_task: JoinHandle<()>,
    audio_task: Option<JoinHandle<()>>,
}

/// Captured audio that may wait for the encoder, in packets of about 20 ms.
const AUDIO_QUEUE: usize = 16;

impl VideoPipeline {
    pub async fn start(
        track: Arc<TrackLocalStaticSample>,
        audio_track: Arc<TrackLocalStaticSample>,
        config: VideoConfig,
    ) -> Result<Self> {
        if config.fps == 0 {
            anyhow::bail!("macOS video fps must be non-zero");
        }

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<EncodedFrame>();
        let (audio_tx, audio_rx) = tokio::sync::mpsc::channel::<AudioPacket>(AUDIO_QUEUE);
        // A session without sound is better than none.
        let audio = match OpusEncoder::new(OPUS_SAMPLE_RATE, OPUS_CHANNELS, BITRATE_KBPS) {
            Ok(opus) => Some((audio_tx, opus)),
            Err(error) => {
                tracing::warn!(%error, "macOS audio unavailable; continuing without audio");
                None
            }
        };
        let (audio_tx, opus) = audio.unzip();
        let (capturer, encoder) = tokio::task::spawn_blocking(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(async move {
                let encoder = Arc::new(Encoder::new(
                    EncoderConfig {
                        width: config.width,
                        height: config.height,
                        bitrate_kbps: config.bitrate_kbps,
                    },
                    tx,
                )?);
                let capturer = Capturer::start(
                    CapturerConfig {
                        width: config.width,
                        height: config.height,
                        fps: config.fps,
                    },
                    encoder.clone(),
                    audio_tx,
                )
                .await?;
                Ok::<_, anyhow::Error>((capturer, encoder))
            })
        })
        .await??;

        let drain_task = tokio::spawn(write_h264_samples(
            rx,
            track,
            Duration::from_secs_f64(1.0 / config.fps as f64),
        ));

        let audio_task =
            opus.map(|opus| tokio::spawn(crate::audio::stream_opus(audio_rx, opus, audio_track)));

        Ok(Self {
            capturer: Some(capturer),
            encoder,
            drain_task,
            audio_task,
        })
    }

    pub fn request_keyframe(&self) {
        self.encoder.request_keyframe();
    }

    pub async fn stop(mut self) -> Result<()> {
        let stopped = match self.capturer.take() {
            Some(capturer) => stop_capturer(capturer).await,
            None => Ok(()),
        };
        self.drain_task.abort();
        if let Some(audio_task) = self.audio_task {
            audio_task.abort();
        }
        stopped
    }
}

async fn stop_capturer(capturer: Capturer) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(capturer.stop())
    })
    .await?
}

async fn write_h264_samples(
    mut encoded_rx: UnboundedReceiver<EncodedFrame>,
    track: Arc<TrackLocalStaticSample>,
    duration: Duration,
) {
    let mut frames_seen: u64 = 0;
    while let Some(frame) = encoded_rx.recv().await {
        frames_seen += 1;
        if frames_seen == 1 {
            tracing::info!("macOS ScreenCaptureKit/VideoToolbox pipeline produced H.264 video");
        }

        let pts_value = frame.pts.value;
        let pts_timescale = frame.pts.timescale;
        let sample = Sample {
            data: Bytes::from(frame.data),
            timestamp: SystemTime::now(),
            duration,
            packet_timestamp: 0,
            prev_dropped_packets: 0,
            prev_padding_packets: 0,
        };

        if let Err(error) = track.write_sample(&sample).await {
            tracing::warn!(
                %error,
                is_keyframe = frame.is_keyframe,
                pts_value,
                pts_timescale,
                "failed to write macOS H.264 video sample"
            );
            return;
        }

        tracing::trace!(
            is_keyframe = frame.is_keyframe,
            pts_value,
            pts_timescale,
            "wrote macOS H.264 video sample"
        );
    }
}
