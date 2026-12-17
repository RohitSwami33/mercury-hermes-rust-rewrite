//! Header checks for the two audio formats a clip can be attached in. A clip is sent to the model
//! as it was attached, so it has to be a WAV or MP3 the provider can decode, and short enough.
use anyhow::{Result, bail, ensure};

/// OpenAI's audio guide allows 20 minutes per recording.
pub const MAX_CLIP_SECONDS: u32 = 20 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Clip {
    pub media_type: &'static str,
    /// Playing time, rounded up to a whole second.
    pub seconds: u32,
}

/// The clip `data` holds, `None` when it is neither format, or why it cannot be sent.
pub(super) fn probe(data: &[u8]) -> Option<Result<Clip>> {
    let clip = if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WAVE") {
        wav_seconds(data).map(|seconds| Clip { media_type: "audio/wav", seconds })
    } else if data.starts_with(b"ID3") || frame(data).is_some() {
        mp3_seconds(data).map(|seconds| Clip { media_type: "audio/mpeg", seconds })
    } else {
        return None;
    };
    Some(clip.and_then(|clip| {
        ensure!(clip.seconds <= MAX_CLIP_SECONDS, "Audio clips must be 20 minutes or shorter");
        Ok(clip)
    }))
}

fn le32(data: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?) as usize)
}

fn whole_seconds(units: u64, per_second: u64) -> Result<u32> {
    ensure!(units > 0 && per_second > 0, "The audio clip is empty");
    Ok(u32::try_from(units.div_ceil(per_second)).unwrap_or(u32::MAX))
}

/// Uncompressed PCM or float samples: the format every audio model documents for WAV.
fn wav_seconds(data: &[u8]) -> Result<u32> {
    const DAMAGED: &str = "This WAV file is damaged";
    let mut byte_rate = None;
    let mut at = 12;
    while let (Some(id), Some(size)) = (data.get(at..at + 4), le32(data, at + 4)) {
        let body = at + 8;
        match id {
            b"fmt " => {
                let format = data.get(body..body + 16).filter(|_| size >= 16);
                let Some(format) = format else { bail!(DAMAGED) };
                let tag = u16::from_le_bytes([format[0], format[1]]);
                let channels = u16::from_le_bytes([format[2], format[3]]);
                let sample_rate = u32::from_le_bytes([format[4], format[5], format[6], format[7]]);
                let bytes_a_second = u32::from_le_bytes([format[8], format[9], format[10], format[11]]);
                ensure!(matches!(tag, 1 | 3 | 0xfffe), "Attach a PCM WAV file or an MP3");
                ensure!((1..=8).contains(&channels) && sample_rate > 0 && bytes_a_second > 0, DAMAGED);
                byte_rate = Some(u64::from(bytes_a_second));
            }
            b"data" => {
                let Some(byte_rate) = byte_rate else { bail!(DAMAGED) };
                // A recorder that was cut off leaves the size it reserved, not the size it wrote.
                let samples = size.min(data.len() - body.min(data.len()));
                return whole_seconds(samples as u64, byte_rate);
            }
            _ => {}
        }
        // Chunks are padded to an even length.
        let Some(next) = body.checked_add(size).and_then(|end| end.checked_add(size % 2)) else { bail!(DAMAGED) };
        at = next;
    }
    bail!(DAMAGED)
}

/// A valid frame always advances the decoder, even when the last frame is truncated.
struct Frame {
    bytes: std::num::NonZeroUsize,
    samples: u64,
    rate: u64,
}

fn frame(data: &[u8]) -> Option<Frame> {
    let header = data.get(..4)?;
    if header[0] != 0xff || header[1] & 0xe0 != 0xe0 || (header[1] >> 1) & 3 != 1 {
        return None;
    }
    let version = (header[1] >> 3) & 3;
    let rates: [u64; 3] = match version {
        3 => [44_100, 48_000, 32_000],
        2 => [22_050, 24_000, 16_000],
        0 => [11_025, 12_000, 8_000],
        _ => return None,
    };
    let first = version == 3;
    let kilobits: [usize; 14] = if first {
        [32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320]
    } else {
        [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160]
    };
    let bitrate = *kilobits.get(usize::from(header[2] >> 4).checked_sub(1)?)? * 1000;
    let rate = *rates.get(usize::from((header[2] >> 2) & 3))?;
    let samples: u64 = if first { 1152 } else { 576 };
    let padding = usize::from((header[2] >> 1) & 1);
    let bytes = samples as usize / 8 * bitrate / rate as usize + padding;
    Some(Frame { bytes: std::num::NonZeroUsize::new(bytes)?, samples, rate })
}

/// Walk every frame: the playing time of a variable-bitrate file is not in its first header.
fn mp3_seconds(data: &[u8]) -> Result<u32> {
    const DAMAGED: &str = "This MP3 file is damaged";
    let mut at = 0;
    if data.starts_with(b"ID3") {
        let tag = data.get(..10).filter(|tag| tag[6..].iter().all(|byte| byte & 0x80 == 0));
        let Some(tag) = tag else { bail!(DAMAGED) };
        // ID3 stores the size as four base-128 digits, most significant first.
        let size = tag[6..].iter().fold(0usize, |size, byte| (size << 7) + usize::from(*byte));
        at = 10 + size + if tag[5] & 0x10 != 0 { 10 } else { 0 };
    }
    let audio = data.get(at..).unwrap_or_default();
    let Some(Frame { rate, .. }) = frame(audio) else { bail!(DAMAGED) };
    let (mut rest, mut samples) = (audio, 0u64);
    while let Some(next) = frame(rest) {
        // The three MPEG versions have disjoint sample rates.
        ensure!(next.rate == rate, DAMAGED);
        samples += next.samples;
        rest = rest.get(next.bytes.get()..).unwrap_or_default();
    }
    // What follows the last frame is a trailing tag, or the file is not what its start claims.
    let tagged = [&b"TAG"[..], b"APETAGEX", b"LYRICSBEGIN"].iter().any(|tag| rest.starts_with(tag));
    ensure!(tagged || rest.len() * 10 <= audio.len(), DAMAGED);
    whole_seconds(samples, rate)
}

#[cfg(test)]
pub(crate) mod fixtures {
    /// A mono 16-bit PCM WAV of silence.
    pub(crate) fn wav(seconds: u32, rate: u32) -> Vec<u8> {
        let samples = vec![0u8; (seconds * rate * 2) as usize];
        let mut file = b"RIFF".to_vec();
        file.extend((36 + samples.len() as u32).to_le_bytes());
        file.extend(b"WAVEfmt ");
        file.extend(16u32.to_le_bytes());
        file.extend(1u16.to_le_bytes());
        file.extend(1u16.to_le_bytes());
        file.extend(rate.to_le_bytes());
        file.extend((rate * 2).to_le_bytes());
        file.extend(2u16.to_le_bytes());
        file.extend(16u16.to_le_bytes());
        file.extend(b"data");
        file.extend((samples.len() as u32).to_le_bytes());
        file.extend(samples);
        file
    }

    /// `frames` MPEG-1 Layer III frames at 128 kbit/s and 44.1 kHz: 417 bytes and 1152 samples each.
    pub(crate) fn mp3(frames: usize) -> Vec<u8> {
        let mut frame = vec![0xff, 0xfb, 0x90, 0x00];
        frame.resize(417, 0);
        frame.repeat(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::{fixtures::{mp3, wav}, *};

    fn clip(data: &[u8]) -> Clip {
        probe(data).expect("an audio file").expect("a clip that can be sent")
    }

    fn refused(data: &[u8]) -> String {
        probe(data).expect("an audio file").unwrap_err().to_string()
    }

    #[test]
    fn a_wav_reports_its_playing_time_from_its_header() {
        assert_eq!(clip(&wav(3, 8000)), Clip { media_type: "audio/wav", seconds: 3 });
        // A list chunk before the samples, and a recording cut off before its declared end.
        let mut tagged = wav(2, 8000);
        tagged.splice(36..36, [&b"LIST"[..], &3u32.to_le_bytes(), b"abc\0"].concat());
        assert_eq!(clip(&tagged).seconds, 2);
        let mut cut = wav(4, 8000);
        cut.truncate(44 + 8000);
        assert_eq!(clip(&cut).seconds, 1, "half a second of samples rounds up");
    }

    #[test]
    fn a_damaged_or_compressed_wav_is_refused() {
        let good = wav(1, 8000);
        assert_eq!(refused(&good[..40]), "This WAV file is damaged");
        assert_eq!(refused(&good[..44]), "The audio clip is empty");
        let mut no_format = good.clone();
        no_format[12..16].copy_from_slice(b"junk");
        assert_eq!(refused(&no_format), "This WAV file is damaged");
        let mut adpcm = good.clone();
        adpcm[20] = 2;
        assert_eq!(refused(&adpcm), "Attach a PCM WAV file or an MP3");
        let mut silent_rate = good.clone();
        silent_rate[24..28].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(refused(&silent_rate), "This WAV file is damaged");
        let mut endless = good;
        endless[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(refused(&endless), "This WAV file is damaged");
    }

    #[test]
    fn layer_three_headers_determine_rate_padding_and_sample_count() {
        for (version, encoding, bytes, samples, rate) in [
            (0xfb, 0x90, 417, 1152, 44_100),
            (0xfb, 0x96, 385, 1152, 48_000),
            (0xf3, 0x84, 192, 576, 24_000),
            (0xe3, 0x88, 576, 576, 8_000),
        ] {
            let header = frame(&[0xff, version, encoding, 0]).unwrap();
            assert_eq!((header.bytes.get(), header.samples, header.rate), (bytes, samples, rate));
        }
        // Each invalid field must reject the frame independently.
        for header in [
            [0xfe, 0xfb, 0x90, 0], [0xff, 0x1b, 0x90, 0], [0xff, 0xfd, 0x90, 0],
            [0xff, 0xeb, 0x90, 0], [0xff, 0xfb, 0x9c, 0], [0xff, 0xfb, 0xf0, 0],
        ] {
            assert!(frame(&header).is_none(), "{header:x?}");
        }
    }

    #[test]
    fn an_id3_tag_with_a_multibyte_size_and_footer_precedes_the_first_frame() {
        let mut tagged = b"ID3\x04\0\x10\0\0\x01\x01".to_vec();
        tagged.resize(10 + 129, 0);
        tagged.extend(b"3DI\x04\0\x10\0\0\x01\x01");
        tagged.extend(mp3(39));
        assert_eq!(clip(&tagged).seconds, 2);
    }

    #[test]
    fn an_mp3_reports_the_time_its_frames_add_up_to() {
        // 39 frames of 1152 samples at 44.1 kHz are a little over one second.
        assert_eq!(clip(&mp3(39)), Clip { media_type: "audio/mpeg", seconds: 2 });
        let mut tagged = [&b"ID3\x04\0\0\0\0\0\x05"[..], b"title"].concat();
        tagged.extend(mp3(20));
        tagged.extend(b"TAG");
        tagged.resize(tagged.len() + 125, b' ');
        assert_eq!(clip(&tagged).seconds, 1);
        let mut cut = mp3(20);
        cut.truncate(cut.len() - 200);
        assert_eq!(clip(&cut).seconds, 1, "a last frame cut short still plays");
    }

    #[test]
    fn a_damaged_mp3_is_refused() {
        let mut junk = mp3(4);
        junk.extend(vec![0x55; 4000]);
        assert_eq!(refused(&junk), "This MP3 file is damaged");
        assert_eq!(refused(b"ID3\x04\0\0\0\0\0\x05title and nothing else"), "This MP3 file is damaged");
        assert_eq!(refused(b"ID3\x04\0\0\xff\0\0\x05"), "This MP3 file is damaged");
        let mut mixed = mp3(4);
        mixed.extend([0xff, 0xf3, 0x90, 0x00]);
        mixed.resize(mixed.len() + 2000, 0);
        assert_eq!(refused(&mixed), "This MP3 file is damaged");
    }

    #[test]
    fn a_clip_over_twenty_minutes_is_refused_and_other_files_are_not_audio() {
        // 1201 seconds of 8-bit mono at 2 kHz stays far under the attachment size limit.
        let mut long = wav(1, 2000);
        long.truncate(44);
        long[28..32].copy_from_slice(&2000u32.to_le_bytes());
        long[40..44].copy_from_slice(&(2000u32 * 1201).to_le_bytes());
        long.resize(44 + 2000 * 1201, 0);
        assert_eq!(refused(&long), "Audio clips must be 20 minutes or shorter");
        long.truncate(44 + 2000 * 1200);
        assert_eq!(clip(&long).seconds, 1200);
        for other in [&b"plain text"[..], b"\x89PNG\r\n\x1a\n", b"RIFF\0\0\0\0WEBP", b"", b"\xff\xd8\xff\xe0"] {
            assert!(probe(other).is_none(), "{other:?}");
        }
    }
}
