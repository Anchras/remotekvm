//! Reads the PCM that ScreenCaptureKit delivers for the system audio.

use anyhow::{bail, Context, Result};
use objc2_core_audio_types::{
    kAudioFormatFlagIsFloat, kAudioFormatLinearPCM, AudioBuffer, AudioBufferList,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
    CMAudioFormatDescriptionGetStreamBasicDescription, CMSampleBuffer,
};
use std::ptr::NonNull;

use crate::audio::AudioPacket;

const MAX_BUFFERS: usize = 2;

/// `AudioBufferList` ends in a variable number of buffers. This one has room
/// for the two channels the capture asks for, one buffer each.
#[repr(C)]
struct StereoBufferList {
    list: AudioBufferList,
    _second: AudioBuffer,
}

/// Copy a sample's audio into interleaved 16-bit PCM.
pub fn pcm_packet(sample: &CMSampleBuffer) -> Result<AudioPacket> {
    let description = unsafe { sample.format_description() }.context("audio without a format")?;
    let format =
        unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&description).as_ref() }
            .context("audio without a stream format")?;
    if format.mFormatID != kAudioFormatLinearPCM
        || format.mFormatFlags & kAudioFormatFlagIsFloat == 0
        || format.mBitsPerChannel != 32
    {
        bail!("expected 32-bit float PCM, got {format:?}");
    }

    let mut buffers = std::mem::MaybeUninit::<StereoBufferList>::zeroed();
    let list = buffers.as_mut_ptr().cast::<AudioBufferList>();
    let mut block = std::ptr::null_mut();
    let status = unsafe {
        sample.audio_buffer_list_with_retained_block_buffer(
            std::ptr::null_mut(),
            list,
            std::mem::size_of::<StereoBufferList>(),
            None,
            None,
            kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            &mut block,
        )
    };
    // Owns the memory the buffers point into.
    let _block = NonNull::new(block).map(|block| unsafe { CFRetained::from_raw(block) });
    if status != 0 {
        bail!("CMSampleBufferGetAudioBufferList failed: {status}");
    }

    let buffers = unsafe {
        let count = ((*list).mNumberBuffers as usize).min(MAX_BUFFERS);
        let first = std::ptr::addr_of!((*list).mBuffers).cast::<AudioBuffer>();
        std::slice::from_raw_parts(first, count)
    };
    let planes: Vec<(usize, &[f32])> = buffers
        .iter()
        .filter(|buffer| !buffer.mData.is_null())
        .map(|buffer| {
            let samples = buffer.mDataByteSize as usize / std::mem::size_of::<f32>();
            let data = unsafe { std::slice::from_raw_parts(buffer.mData.cast(), samples) };
            (buffer.mNumberChannels as usize, data)
        })
        .collect();

    let frames = unsafe { sample.num_samples() } as usize;
    Ok(AudioPacket {
        pcm_data: interleave(&planes, frames)?,
        sample_rate: format.mSampleRate as u32,
        channels: format.mChannelsPerFrame as u16,
        frames: frames as u32,
    })
}

/// Merge buffers of one or more channels each into interleaved 16-bit samples.
fn interleave(planes: &[(usize, &[f32])], frames: usize) -> Result<Vec<i16>> {
    if planes
        .iter()
        .any(|(channels, data)| data.len() < channels * frames)
    {
        bail!("audio buffer holds fewer than {frames} frames");
    }
    let mut pcm = Vec::with_capacity(planes.iter().map(|(channels, _)| channels * frames).sum());
    for frame in 0..frames {
        for (channels, data) in planes {
            let samples = &data[frame * channels..(frame + 1) * channels];
            pcm.extend(
                samples
                    .iter()
                    .map(|sample| (sample.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16),
            );
        }
    }
    Ok(pcm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaves_one_buffer_per_channel_and_clips() {
        let pcm = interleave(&[(1, &[0.0, 1.0]), (1, &[-1.0, 2.0])], 2).unwrap();
        assert_eq!(pcm, [0, -i16::MAX, i16::MAX, i16::MAX]);
    }

    #[test]
    fn keeps_interleaved_audio_in_order() {
        let pcm = interleave(&[(2, &[0.0, 1.0, -1.0, 0.0])], 2).unwrap();
        assert_eq!(pcm, [0, i16::MAX, -i16::MAX, 0]);
    }

    #[test]
    fn refuses_a_short_buffer() {
        assert!(interleave(&[(1, &[0.0, 0.0]), (1, &[0.0])], 2).is_err());
    }
}
