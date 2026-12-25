//! System audio to Opus, shared by the Windows and macOS capture code.

use anyhow::Result;
use bytes::Bytes;
use opus::{Application, Bitrate, Channels, Encoder as NativeOpusEncoder};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc;
use webrtc::media::Sample;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

/// Bitrate of the Opus stream.
pub const BITRATE_KBPS: u32 = 64;
pub const OPUS_SAMPLE_RATE: u32 = 48_000;
pub const OPUS_CHANNELS: u16 = 2;
const OPUS_FRAME_SAMPLES: usize = 960;
const OPUS_FRAME_PCM_SAMPLES: usize = OPUS_FRAME_SAMPLES * OPUS_CHANNELS as usize;
const OPUS_MAX_PACKET_SIZE: usize = 1_275;
const OPUS_FRAME_DURATION: Duration = Duration::from_millis(20);

/// Interleaved signed 16-bit PCM as captured.
#[derive(Debug, Clone)]
pub struct AudioPacket {
    pub pcm_data: Vec<i16>,
    pub sample_rate: u32,
    pub channels: u16,
    pub frames: u32,
}

/// Encoded audio packet ready for a media transport.
#[derive(Debug, Clone)]
pub struct EncodedAudioPacket {
    pub data: Vec<u8>,
    pub duration: Duration,
}

/// Opus encoder facade for captured system audio.
///
/// The system may return arbitrary packet sizes, sample rates, and channel counts.
/// This encoder normalizes packets to 48 kHz stereo 20 ms PCM frames before
/// handing them to libopus, which is the format advertised on the WebRTC track.
pub struct OpusEncoder {
    sample_rate: u32,
    channels: u16,
    normalizer: AudioNormalizer,
    encoder: NativeOpusEncoder,
}

impl OpusEncoder {
    pub fn new(sample_rate: u32, channels: u16, bitrate_kbps: u32) -> Result<Self> {
        if sample_rate == 0 {
            anyhow::bail!("audio sample rate must be non-zero");
        }
        if channels == 0 {
            anyhow::bail!("audio channel count must be non-zero");
        }
        if bitrate_kbps == 0 {
            anyhow::bail!("audio bitrate must be non-zero");
        }

        if channels > 8 {
            anyhow::bail!("unsupported audio channel count: {channels}");
        }

        tracing::info!(
            sample_rate,
            channels,
            bitrate_kbps,
            opus_sample_rate = OPUS_SAMPLE_RATE,
            opus_channels = OPUS_CHANNELS,
            "initializing Opus encoder"
        );

        let mut encoder =
            NativeOpusEncoder::new(OPUS_SAMPLE_RATE, Channels::Stereo, Application::Audio)
                .map_err(|error| anyhow::anyhow!("create Opus encoder: {error:?}"))?;
        encoder
            .set_bitrate(Bitrate::Bits((bitrate_kbps * 1_000) as i32))
            .map_err(|error| anyhow::anyhow!("set Opus bitrate: {error:?}"))?;
        encoder
            .set_vbr(true)
            .map_err(|error| anyhow::anyhow!("enable Opus VBR: {error:?}"))?;
        encoder
            .set_inband_fec(true)
            .map_err(|error| anyhow::anyhow!("enable Opus in-band FEC: {error:?}"))?;

        Ok(Self {
            sample_rate,
            channels,
            normalizer: AudioNormalizer::new(sample_rate, channels),
            encoder,
        })
    }

    pub fn encode(&mut self, packet: &AudioPacket) -> Result<Vec<EncodedAudioPacket>> {
        if packet.sample_rate != self.sample_rate {
            anyhow::bail!(
                "audio sample-rate mismatch: expected {}, got {}",
                self.sample_rate,
                packet.sample_rate
            );
        }
        if packet.channels != self.channels {
            anyhow::bail!(
                "audio channel mismatch: expected {}, got {}",
                self.channels,
                packet.channels
            );
        }

        let frames = self.normalizer.push_packet(packet)?;
        let mut encoded = Vec::with_capacity(frames.len());
        for frame in frames {
            let data = self
                .encoder
                .encode_vec(&frame, OPUS_MAX_PACKET_SIZE)
                .map_err(|error| anyhow::anyhow!("encode Opus frame: {error:?}"))?;
            encoded.push(EncodedAudioPacket {
                data,
                duration: OPUS_FRAME_DURATION,
            });
        }
        Ok(encoded)
    }
}

/// Encode captured audio and write it to the track until either end closes.
pub async fn stream_opus(
    mut packets: mpsc::Receiver<AudioPacket>,
    mut encoder: OpusEncoder,
    track: Arc<TrackLocalStaticSample>,
) {
    while let Some(packet) = packets.recv().await {
        let encoded_packets = match encoder.encode(&packet) {
            Ok(encoded_packets) => encoded_packets,
            Err(error) => {
                tracing::warn!(%error, "failed to encode audio packet");
                continue;
            }
        };
        for encoded in encoded_packets {
            let sample = Sample {
                data: Bytes::from(encoded.data),
                timestamp: SystemTime::now(),
                duration: encoded.duration,
                packet_timestamp: 0,
                prev_dropped_packets: 0,
                prev_padding_packets: 0,
            };
            if let Err(error) = track.write_sample(&sample).await {
                tracing::warn!(%error, "failed to write Opus audio sample");
                return;
            }
        }
    }
}

struct AudioNormalizer {
    input_sample_rate: u32,
    input_channels: u16,
    resample_remainder: u64,
    buffered_stereo: Vec<i16>,
}

impl AudioNormalizer {
    fn new(input_sample_rate: u32, input_channels: u16) -> Self {
        Self {
            input_sample_rate,
            input_channels,
            resample_remainder: 0,
            buffered_stereo: Vec::with_capacity(OPUS_FRAME_PCM_SAMPLES * 2),
        }
    }

    fn push_packet(&mut self, packet: &AudioPacket) -> Result<Vec<Vec<i16>>> {
        if packet.channels == 0 || packet.sample_rate == 0 {
            anyhow::bail!("invalid audio packet format");
        }
        if packet.channels != self.input_channels || packet.sample_rate != self.input_sample_rate {
            anyhow::bail!("audio packet format changed mid-stream");
        }
        let expected_samples = packet.frames as usize * packet.channels as usize;
        if packet.pcm_data.len() != expected_samples {
            anyhow::bail!(
                "audio packet sample count mismatch: expected {}, got {}",
                expected_samples,
                packet.pcm_data.len()
            );
        }

        let stereo = interleaved_to_stereo(&packet.pcm_data, packet.channels);
        let normalized = resample_stereo_linear_with_remainder(
            &stereo,
            packet.sample_rate,
            OPUS_SAMPLE_RATE,
            &mut self.resample_remainder,
        );
        self.buffered_stereo.extend_from_slice(&normalized);

        let complete_frames = self.buffered_stereo.len() / OPUS_FRAME_PCM_SAMPLES;
        if complete_frames == 0 {
            return Ok(Vec::new());
        }

        let mut frames = Vec::with_capacity(complete_frames);
        for chunk in self
            .buffered_stereo
            .chunks_exact(OPUS_FRAME_PCM_SAMPLES)
            .take(complete_frames)
        {
            frames.push(chunk.to_vec());
        }

        let used_samples = complete_frames * OPUS_FRAME_PCM_SAMPLES;
        self.buffered_stereo.drain(..used_samples);
        Ok(frames)
    }
}

fn interleaved_to_stereo(samples: &[i16], channels: u16) -> Vec<i16> {
    match channels {
        0 => Vec::new(),
        1 => samples
            .iter()
            .flat_map(|sample| [*sample, *sample])
            .collect(),
        2 => samples.to_vec(),
        _ => samples
            .chunks_exact(channels as usize)
            .flat_map(|frame| [frame[0], frame[1]])
            .collect(),
    }
}

fn resample_stereo_linear_with_remainder(
    stereo: &[i16],
    input_rate: u32,
    output_rate: u32,
    remainder: &mut u64,
) -> Vec<i16> {
    if stereo.is_empty() || input_rate == 0 || output_rate == 0 {
        return Vec::new();
    }
    if input_rate == output_rate {
        return stereo.to_vec();
    }

    let input_frames = stereo.len() / OPUS_CHANNELS as usize;
    if input_frames <= 1 {
        return stereo.to_vec();
    }

    let scaled_frames = input_frames as u64 * output_rate as u64 + *remainder;
    let output_frames = (scaled_frames / input_rate as u64) as usize;
    *remainder = scaled_frames % input_rate as u64;
    if output_frames == 0 {
        return Vec::new();
    }

    let mut output = Vec::with_capacity(output_frames * OPUS_CHANNELS as usize);
    for out_frame in 0..output_frames {
        let position = out_frame as f64 * input_rate as f64 / output_rate as f64;
        let left = position.floor() as usize;
        let right = (left + 1).min(input_frames - 1);
        let fraction = position - left as f64;

        for channel in 0..OPUS_CHANNELS as usize {
            let a = stereo[left * OPUS_CHANNELS as usize + channel] as f64;
            let b = stereo[right * OPUS_CHANNELS as usize + channel] as f64;
            output.push((a + (b - a) * fraction).round() as i16);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizer_buffers_until_twenty_ms_opus_frame() {
        let mut normalizer = AudioNormalizer::new(48_000, 2);
        let packet = AudioPacket {
            pcm_data: vec![42; 480 * 2],
            sample_rate: 48_000,
            channels: 2,
            frames: 480,
        };

        assert!(normalizer
            .push_packet(&packet)
            .expect("first half")
            .is_empty());
        let frames = normalizer.push_packet(&packet).expect("second half");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), OPUS_FRAME_PCM_SAMPLES);
        assert!(frames[0].iter().all(|sample| *sample == 42));
    }

    #[test]
    fn normalizer_duplicates_mono_and_resamples_to_opus_rate() {
        let mono = vec![10; 441];
        let stereo = interleaved_to_stereo(&mono, 1);
        assert_eq!(stereo.len(), 882);
        assert_eq!(&stereo[..4], &[10, 10, 10, 10]);

        let resampled =
            resample_stereo_linear_with_remainder(&stereo, 44_100, OPUS_SAMPLE_RATE, &mut 0);
        assert_eq!(resampled.len(), 960);
    }

    #[test]
    fn opus_encoder_emits_opus_packets_for_twenty_ms_frame() {
        let mut encoder = OpusEncoder::new(48_000, 2, 64).expect("create Opus encoder");
        let packet = AudioPacket {
            pcm_data: vec![0; OPUS_FRAME_PCM_SAMPLES],
            sample_rate: 48_000,
            channels: 2,
            frames: OPUS_FRAME_SAMPLES as u32,
        };

        let encoded = encoder.encode(&packet).expect("encode silence");
        assert_eq!(encoded.len(), 1);
        assert_eq!(encoded[0].duration, OPUS_FRAME_DURATION);
        assert!(!encoded[0].data.is_empty());
    }
}
