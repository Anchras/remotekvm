use anyhow::{Context, Result};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::sync::mpsc;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use windows::core::GUID;
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

use crate::audio::{self, AudioPacket, OpusEncoder};

const REFERENCE_TIME_PER_SECOND: i64 = 10_000_000;
const DEFAULT_BUFFER_DURATION: i64 = REFERENCE_TIME_PER_SECOND / 2;
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

/// WASAPI loopback audio capture.
///
/// Captures the default render endpoint (what the user hears) as signed 16-bit
/// PCM. The capture loop runs on a blocking thread because WASAPI/COM objects
/// are apartment-bound and should not be moved between Tokio worker threads.
pub struct AudioCapture {
    format: WasapiFormat,
    stop: Arc<AtomicBool>,
}

impl AudioCapture {
    pub fn new() -> Result<Self> {
        tracing::info!("initializing WASAPI audio capture");
        let format = probe_default_loopback_format()?;
        tracing::info!(
            sample_rate = format.sample_rate,
            channels = format.channels,
            bits_per_sample = format.bits_per_sample,
            ?format.sample_format,
            "default WASAPI loopback format"
        );

        Ok(Self {
            format,
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.format.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.format.channels
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub async fn start(&self, sender: mpsc::Sender<AudioPacket>) -> Result<()> {
        let stop = Arc::clone(&self.stop);
        tokio::task::spawn_blocking(move || capture_loop(sender, stop))
            .await
            .context("WASAPI capture task panicked")?
    }
}

/// WebRTC audio task bundle. Dropping it aborts background capture/encode tasks.
pub struct AudioPipeline {
    capture: Arc<AudioCapture>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl AudioPipeline {
    pub async fn start(
        track: Arc<TrackLocalStaticSample>,
        bitrate_kbps: u32,
    ) -> Result<Option<Self>> {
        let capture = Arc::new(AudioCapture::new().context("initialize WASAPI loopback")?);
        let encoder = OpusEncoder::new(capture.sample_rate(), capture.channels(), bitrate_kbps)?;

        let (pcm_tx, pcm_rx) = mpsc::channel::<AudioPacket>(16);
        let capture_task = {
            let capture = Arc::clone(&capture);
            tokio::spawn(async move {
                if let Err(error) = capture.start(pcm_tx).await {
                    tracing::warn!(%error, "WASAPI loopback capture stopped");
                }
            })
        };

        let encode_task = tokio::spawn(audio::stream_opus(pcm_rx, encoder, track));

        Ok(Some(Self {
            capture,
            tasks: vec![capture_task, encode_task],
        }))
    }

    pub async fn stop(self) {
        self.capture.stop();
        for task in self.tasks {
            task.abort();
        }
    }
}

fn probe_default_loopback_format() -> Result<WasapiFormat> {
    let _com = ComApartment::init()?;
    let client = activate_default_loopback_client()?;
    let mix_format = MixFormat::get(&client)?;
    unsafe { WasapiFormat::from_wave_format(mix_format.as_ptr()) }
}

fn capture_loop(sender: mpsc::Sender<AudioPacket>, stop: Arc<AtomicBool>) -> Result<()> {
    let _com = ComApartment::init()?;
    let client = activate_default_loopback_client()?;
    let mix_format = MixFormat::get(&client)?;
    let format = unsafe { WasapiFormat::from_wave_format(mix_format.as_ptr())? };

    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            DEFAULT_BUFFER_DURATION,
            0,
            mix_format.as_ptr(),
            None,
        )?;
    }

    let capture_client: IAudioCaptureClient =
        unsafe { client.GetService() }.context("get IAudioCaptureClient")?;
    let mut default_period = 0;
    unsafe {
        client.GetDevicePeriod(Some(&mut default_period), None)?;
        client.Start().context("start WASAPI loopback capture")?;
    }
    let _client_stop = AudioClientStopGuard(&client);
    let sleep_duration = Duration::from_millis((default_period / 20_000).max(5) as u64);

    while !stop.load(Ordering::Acquire) && !sender.is_closed() {
        let mut packet_size = unsafe { capture_client.GetNextPacketSize()? };
        if packet_size == 0 {
            std::thread::sleep(sleep_duration);
            continue;
        }

        while packet_size > 0 {
            let packet = read_capture_packet(&capture_client, &format)?;
            if packet.frames > 0 && sender.blocking_send(packet).is_err() {
                return Ok(());
            }
            packet_size = unsafe { capture_client.GetNextPacketSize()? };
        }
    }

    Ok(())
}

fn activate_default_loopback_client() -> Result<IAudioClient> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .context("create MMDeviceEnumerator")?;
    let endpoint = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        .context("get default render endpoint")?;
    unsafe { endpoint.Activate(CLSCTX_ALL, None) }.context("activate IAudioClient")
}

fn read_capture_packet(
    capture_client: &IAudioCaptureClient,
    format: &WasapiFormat,
) -> Result<AudioPacket> {
    let mut data = std::ptr::null_mut();
    let mut frames = 0;
    let mut flags = 0;

    unsafe {
        capture_client.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
    }

    let pcm_data = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
        vec![0; frames as usize * format.channels as usize]
    } else {
        unsafe { format.copy_as_i16(data, frames)? }
    };

    unsafe {
        capture_client.ReleaseBuffer(frames)?;
    }

    Ok(AudioPacket {
        pcm_data,
        sample_rate: format.sample_rate,
        channels: format.channels,
        frames,
    })
}

#[derive(Debug, Clone, Copy)]
struct WasapiFormat {
    sample_rate: u32,
    channels: u16,
    bits_per_sample: u16,
    block_align: u16,
    sample_format: SampleFormat,
}

#[derive(Debug, Clone, Copy)]
enum SampleFormat {
    Float32,
    Pcm16,
    Pcm24,
    Pcm32,
}

impl WasapiFormat {
    unsafe fn from_wave_format(format: *const WAVEFORMATEX) -> Result<Self> {
        if format.is_null() {
            anyhow::bail!("WASAPI returned a null mix format");
        }

        let wave = *format;
        // WAVEFORMATEX is packed. Copy fields out before formatting them.
        let tag = wave.wFormatTag as u32;
        let bits_per_sample = wave.wBitsPerSample;
        let sample_format = match tag {
            WAVE_FORMAT_PCM => match bits_per_sample {
                16 => SampleFormat::Pcm16,
                24 => SampleFormat::Pcm24,
                32 => SampleFormat::Pcm32,
                bits => anyhow::bail!("unsupported PCM bit depth: {bits}"),
            },
            WAVE_FORMAT_IEEE_FLOAT => {
                if bits_per_sample != 32 {
                    anyhow::bail!("unsupported float bit depth: {bits_per_sample}");
                }
                SampleFormat::Float32
            }
            WAVE_FORMAT_EXTENSIBLE => {
                let extensible = format as *const WAVEFORMATEXTENSIBLE;
                let sub_format = std::ptr::addr_of!((*extensible).SubFormat).read_unaligned();
                if sub_format == KSDATAFORMAT_SUBTYPE_PCM {
                    match bits_per_sample {
                        16 => SampleFormat::Pcm16,
                        24 => SampleFormat::Pcm24,
                        32 => SampleFormat::Pcm32,
                        bits => anyhow::bail!("unsupported extensible PCM bit depth: {bits}"),
                    }
                } else if sub_format == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                    if bits_per_sample != 32 {
                        anyhow::bail!("unsupported extensible float bit depth: {bits_per_sample}");
                    }
                    SampleFormat::Float32
                } else {
                    anyhow::bail!("unsupported WASAPI extensible subformat: {sub_format:?}");
                }
            }
            other => anyhow::bail!("unsupported WASAPI format tag: {other}"),
        };

        if wave.nChannels == 0 || wave.nSamplesPerSec == 0 || wave.nBlockAlign == 0 {
            anyhow::bail!("invalid WASAPI mix format");
        }

        Ok(Self {
            sample_rate: wave.nSamplesPerSec,
            channels: wave.nChannels,
            bits_per_sample: wave.wBitsPerSample,
            block_align: wave.nBlockAlign,
            sample_format,
        })
    }

    unsafe fn copy_as_i16(&self, data: *const u8, frames: u32) -> Result<Vec<i16>> {
        let sample_count = frames as usize * self.channels as usize;
        let byte_count = frames as usize * self.block_align as usize;

        let pcm = match self.sample_format {
            SampleFormat::Float32 => {
                let samples = std::slice::from_raw_parts(data as *const f32, sample_count);
                samples
                    .iter()
                    .map(|sample| {
                        let scaled = sample.clamp(-1.0, 1.0) * i16::MAX as f32;
                        scaled.round() as i16
                    })
                    .collect()
            }
            SampleFormat::Pcm16 => {
                let samples = std::slice::from_raw_parts(data as *const i16, sample_count);
                samples.to_vec()
            }
            SampleFormat::Pcm24 => {
                let bytes = std::slice::from_raw_parts(data, byte_count);
                bytes
                    .chunks_exact(3)
                    .map(|chunk| {
                        let raw = i32::from_le_bytes([
                            chunk[0],
                            chunk[1],
                            chunk[2],
                            if chunk[2] & 0x80 != 0 { 0xFF } else { 0x00 },
                        ]);
                        (raw >> 8) as i16
                    })
                    .collect()
            }
            SampleFormat::Pcm32 => {
                let samples = std::slice::from_raw_parts(data as *const i32, sample_count);
                samples.iter().map(|sample| (sample >> 16) as i16).collect()
            }
        };

        Ok(pcm)
    }
}

struct MixFormat(*mut WAVEFORMATEX);

impl MixFormat {
    fn get(client: &IAudioClient) -> Result<Self> {
        let ptr = unsafe { client.GetMixFormat() }.context("get WASAPI mix format")?;
        Ok(Self(ptr))
    }

    fn as_ptr(&self) -> *const WAVEFORMATEX {
        self.0
    }
}

impl Drop for MixFormat {
    fn drop(&mut self) {
        unsafe {
            CoTaskMemFree(Some(self.0.cast()));
        }
    }
}

struct ComApartment {
    should_uninitialize: bool,
}

impl ComApartment {
    fn init() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninitialize: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninitialize: false,
            })
        } else {
            hr.ok().context("initialize COM for WASAPI")?;
            Ok(Self {
                should_uninitialize: true,
            })
        }
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.should_uninitialize {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct AudioClientStopGuard<'a>(&'a IAudioClient);

impl Drop for AudioClientStopGuard<'_> {
    fn drop(&mut self) {
        if let Err(error) = unsafe { self.0.Stop() } {
            tracing::debug!(%error, "failed to stop WASAPI audio client");
        }
    }
}
