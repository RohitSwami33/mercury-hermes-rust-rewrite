//! On Linux, eSpeak's device names need not correspond to ALSA display names.
//! Ask it for local PCM on stdout and open the selected CPAL endpoint ourselves.
use super::{Choice, endpoints};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{
    io::{BufReader, Read},
    process::ChildStdout,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub(in crate::voice) fn resolve(choice: &Choice) -> Result<cpal::Device, String> {
    let host = cpal::default_host();
    choice.resolve(
        "speaker",
        || host.default_output_device(),
        || endpoints(host.output_devices()),
    )
}

const FAILED: &str = "Could not play speech on the selected speaker. Check the device and refresh.";
const BLOCK: usize = 1024;

// eSpeak writes a streaming RIFF file. Its length is a placeholder until EOF.
// Never allocate based on the header or buffer the entire utterance.
fn decode(
    input: impl Read,
    target: u32,
    mut push: impl FnMut(Vec<f32>) -> Result<(), ()>,
) -> Result<(), ()> {
    let mut reader = BufReader::new(input);
    let mut header = [0u8; 44];
    reader.read_exact(&mut header).map_err(|_| ())?;
    let rate = u32::from_le_bytes(header[24..28].try_into().unwrap());
    if &header[..4] != b"RIFF"
        || &header[8..16] != b"WAVEfmt "
        || header[16..24] != [16, 0, 0, 0, 1, 0, 1, 0]
        || header[32..36] != [2, 0, 16, 0]
        || &header[36..40] != b"data"
        || !(8000..=192000).contains(&rate)
        || !(8000..=384000).contains(&target)
    {
        return Err(());
    }
    let mut block = Vec::with_capacity(BLOCK);
    let mut phase = 0;
    let mut previous = None;
    let mut pcm = [0u8; 2];
    loop {
        if reader.read(&mut pcm[..1]).map_err(|_| ())? == 0 {
            break;
        }
        reader.read_exact(&mut pcm[1..]).map_err(|_| ())?;
        let sample = i16::from_le_bytes(pcm) as f32 / 32768.0;
        let before = previous.replace(sample).unwrap_or(sample);
        phase += target;
        while phase >= rate {
            phase -= rate;
            block.push(sample + (before - sample) * (phase as f32 / target as f32));
            if block.len() == BLOCK {
                push(std::mem::replace(&mut block, Vec::with_capacity(BLOCK)))?;
            }
        }
    }
    if previous.is_none() {
        return Err(());
    }
    if !block.is_empty() {
        push(block)?;
    }
    Ok(())
}

#[derive(Default)]
struct Status {
    failed: AtomicBool,
    drained: AtomicBool,
}

struct Queue {
    blocks: async_channel::Receiver<Vec<f32>>,
    samples: std::vec::IntoIter<f32>,
    status: Arc<Status>,
    empty: bool,
}

impl Queue {
    fn fill<T: cpal::SizedSample + cpal::FromSample<f32>>(
        &mut self,
        data: &mut [T],
        channels: usize,
    ) {
        // One more callback after the last audio buffer allows the device to drain.
        if self.empty {
            self.status.drained.store(true, Ordering::Release);
        }
        let mut silence = false;
        for frame in data.chunks_mut(channels) {
            if !silence && self.samples.len() == 0 {
                match self.blocks.try_recv() {
                    Ok(samples) => self.samples = samples.into_iter(),
                    Err(async_channel::TryRecvError::Empty) => silence = true,
                    Err(async_channel::TryRecvError::Closed) => {
                        silence = true;
                        self.empty = true;
                    }
                }
            }
            frame.fill(T::from_sample(self.samples.next().unwrap_or_default()));
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Encoding {
    Float,
    Short,
    Unsigned,
    Int,
}

fn output_format(channels: usize, format: cpal::SampleFormat) -> Result<Encoding, String> {
    if channels == 0 {
        return Err(FAILED.into());
    }
    match format {
        cpal::SampleFormat::F32 => Ok(Encoding::Float),
        cpal::SampleFormat::I16 => Ok(Encoding::Short),
        cpal::SampleFormat::U16 => Ok(Encoding::Unsigned),
        cpal::SampleFormat::I32 => Ok(Encoding::Int),
        _ => Err("This speaker's audio format is unsupported.".into()),
    }
}

pub(in crate::voice) struct Route<S = cpal::Stream> {
    _stream: S,
    status: Arc<Status>,
}

impl Route {
    pub(in crate::voice) fn start(
        device: cpal::Device,
        input: Option<ChildStdout>,
    ) -> Result<Self, String> {
        let input = input.ok_or(FAILED)?;
        let config = device.default_output_config().map_err(|_| FAILED)?;
        let target = config.sample_rate().0;
        let channels = usize::from(config.channels());
        let format = output_format(channels, config.sample_format())?;
        let status = Arc::new(Status::default());
        let (sender, blocks) = async_channel::bounded(8);
        let mut queue = Queue {
            blocks,
            samples: Vec::new().into_iter(),
            status: status.clone(),
            empty: false,
        };
        let failure = status.clone();
        let on_error = move |_| failure.failed.store(true, Ordering::Release);
        let audio = config.config();
        macro_rules! stream {
            ($ty:ty) => {
                device.build_output_stream(
                    &audio,
                    move |data: &mut [$ty], _| queue.fill(data, channels),
                    on_error,
                    None,
                )
            };
        }
        let stream = match format {
            Encoding::Float => stream!(f32),
            Encoding::Short => stream!(i16),
            Encoding::Unsigned => stream!(u16),
            Encoding::Int => stream!(i32),
        }
        .map_err(|_| FAILED)?;
        stream.play().map_err(|_| FAILED)?;
        let failure = status.clone();
        std::thread::Builder::new()
            .spawn(move || {
                if decode(input, target, |pcm| {
                    sender.send_blocking(pcm).map_err(|_| ())
                })
                .is_err()
                {
                    failure.failed.store(true, Ordering::Release);
                }
            })
            .map_err(|_| FAILED)?;
        Ok(Self {
            _stream: stream,
            status,
        })
    }
}

impl<S> Route<S> {
    pub(in crate::voice) fn busy(&self) -> Result<bool, String> {
        if self.status.failed.load(Ordering::Acquire) {
            return Err(FAILED.into());
        }
        Ok(!self.status.drained.load(Ordering::Acquire))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(samples: &[i16]) -> Vec<u8> {
        let mut data = vec![0; 44];
        data[..4].copy_from_slice(b"RIFF");
        data[8..16].copy_from_slice(b"WAVEfmt ");
        data[16..24].copy_from_slice(&[16, 0, 0, 0, 1, 0, 1, 0]);
        data[24..28].copy_from_slice(&22050u32.to_le_bytes());
        data[32..36].copy_from_slice(&[2, 0, 16, 0]);
        data[36..40].copy_from_slice(b"data");
        data.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
        data
    }

    #[test]
    fn local_speech_streams_in_bounded_blocks_and_preserves_the_device_rate() {
        let mut pcm = Vec::new();
        decode(fixture(&[0, 16384, -16384]).as_slice(), 44100, |b| {
            pcm.extend(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(pcm, [0.0, 0.0, 0.25, 0.5, 0.0, -0.5]);
        let mut count = 0;
        decode(&fixture(&vec![200; 22050])[..], 48000, |b| {
            assert!(b.len() <= BLOCK);
            count += b.len();
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 48000);
        assert!(decode(&[][..], 44100, |_| Ok(())).is_err());
        let mut invalid = fixture(&[1, 2]);
        invalid.pop();
        assert!(decode(invalid.as_slice(), 44100, |_| Ok(())).is_err());
        let mut stereo = fixture(&[1, 2]);
        stereo[22] = 2;
        assert!(decode(stereo.as_slice(), 44100, |_| Ok(())).is_err());
        assert!(decode(fixture(&[12]).as_slice(), 44100, |_| Err(())).is_err());
    }

    #[test]
    fn invalid_headers_or_rates_never_send_pcm_and_blocks_have_a_fixed_limit() {
        for offset in [0, 8, 16, 32, 36] {
            let mut wav = fixture(&[1, 2]);
            wav[offset] ^= 1;
            assert!(decode(wav.as_slice(), 22050, |_| panic!()).is_err());
        }
        for (rate, target) in [
            (7999u32, 22050),
            (192001, 22050),
            (22050, 7999),
            (22050, 384001),
        ] {
            let mut wav = fixture(&[1, 2]);
            wav[24..28].copy_from_slice(&rate.to_le_bytes());
            assert!(decode(wav.as_slice(), target, |_| panic!()).is_err());
        }
        assert!(decode(fixture(&[]).as_slice(), 22050, |_| panic!()).is_err());
        let mut sizes = Vec::new();
        decode(
            fixture(&vec![1; BLOCK * 2 + 1]).as_slice(),
            22050,
            |chunk| {
                sizes.push(chunk.len());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(sizes, [BLOCK, BLOCK, 1]);
    }

    #[test]
    fn stream_formats_and_device_errors_are_checked_before_reporting_completion() {
        use cpal::SampleFormat::*;
        for (input, expected) in [
            (F32, Encoding::Float),
            (I16, Encoding::Short),
            (U16, Encoding::Unsigned),
            (I32, Encoding::Int),
        ] {
            assert_eq!(output_format(2, input).unwrap(), expected);
        }
        assert!(output_format(0, F32).is_err());
        assert!(output_format(1, F64).is_err());
        let route = Route {
            _stream: (),
            status: Arc::default(),
        };
        assert!(route.busy().unwrap());
        route.status.drained.store(true, Ordering::Release);
        assert!(!route.busy().unwrap());
        route.status.failed.store(true, Ordering::Release);
        assert!(route.busy().is_err());
    }

    #[test]
    fn output_waits_for_the_last_buffer_and_fills_each_channel() {
        let (sender, blocks) = async_channel::bounded(1);
        let mut queue = Queue {
            blocks,
            samples: Vec::new().into_iter(),
            status: Arc::default(),
            empty: false,
        };
        let mut buffer = [1.0f32; 4];
        queue.fill(&mut buffer, 2);
        assert_eq!(buffer, [0.0; 4]);
        sender.try_send(vec![0.25, -0.5, 0.5]).unwrap();
        drop(sender);
        queue.fill(&mut buffer, 2);
        assert_eq!(buffer, [0.25, 0.25, -0.5, -0.5]);
        queue.fill(&mut buffer, 2);
        assert_eq!(buffer, [0.5, 0.5, 0.0, 0.0]);
        assert!(!queue.status.drained.load(Ordering::Acquire));
        queue.fill(&mut buffer, 2);
        assert!(queue.status.drained.load(Ordering::Acquire));
    }
}
