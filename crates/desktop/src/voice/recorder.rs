//! Microphone recording for platforms without a native dictation service. The recording is
//! transcribed on this computer and then discarded.
use super::{
    LEVEL_STEPS, Signal,
    devices::{Choice, endpoints},
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use mercury_engine::transcribe::Speech;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

const RATE: u32 = 16_000;
const MAX: Duration = Duration::from_secs(300);
const WAKE_PAUSE: Duration = Duration::from_millis(650);
const WAKE_SECONDS: usize = 10;
const PAUSE: Duration = Duration::from_millis(1500);
/// Louder than a quiet room, softer than speech.
const SPEECH: f32 = 0.015;
/// The loudness that fills the level indicator.
const FULL_LEVEL: f32 = 0.2;
const LEVEL_EVERY: Duration = Duration::from_millis(100);
/// Provisional words are recognized from the whole recording so far, so they
/// start this far apart and stop once the recording is this long.
const PREVIEW_EVERY: Duration = Duration::from_secs(2);
const PREVIEW_SECONDS: usize = 30;

pub(super) struct Recording {
    stop: Arc<AtomicBool>,
    discard: CancellationToken,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Dictation,
    Conversation,
    Wake,
}

#[derive(Clone, Copy)]
pub(super) struct Microphone(
    fn(Mode, Arc<Mutex<Captured>>, &Choice) -> Result<InputStream, String>,
);

pub(super) const SYSTEM_MICROPHONE: Microphone = Microphone(open_input);

#[cfg(test)]
pub(super) const SILENT_MICROPHONE: Microphone = Microphone(|_, _, _| {
    Ok(InputStream {
        name: "Test".into(),
        rate: RATE,
        _stream: None,
    })
});

struct InputStream {
    name: String,
    rate: u32,
    _stream: Option<cpal::Stream>,
}

impl Recording {
    pub(super) fn start(
        data: PathBuf,
        speech: Speech,
        locale: String,
        mode: Mode,
        epoch: u64,
        sender: async_channel::Sender<(u64, Signal)>,
        microphone: Microphone,
        device: Choice,
    ) -> Self {
        let (stop, discard) = (Arc::new(AtomicBool::new(false)), CancellationToken::new());
        let recording = Self {
            stop: stop.clone(),
            discard: discard.clone(),
        };
        std::thread::spawn(move || {
            let mut feedback = Feedback::new(mode);
            // Previews never fetch the model. The final transcript does that once.
            let previews = (mode == Mode::Dictation && mercury_engine::transcribe::installed(&data))
                .then(|| {
                    Previews::start(
                        recognizer(&data, &speech, &locale, discard.child_token()),
                        preview_sink(epoch, &sender, &stop, &discard),
                    )
                });
            let result = record(
                &stop,
                mode,
                microphone,
                &device,
                |name, rate| {
                    let _ = sender.try_send((epoch, Signal::InputOpened(name, rate)));
                },
                |state, rate| {
                    let now = Instant::now();
                    if let Some(step) = feedback.level(state, now) {
                        let _ = sender.try_send((epoch, Signal::Level(step)));
                    }
                    if let Some(previews) = &previews
                        && let Some(samples) = feedback.preview(state, rate, now, previews.idle())
                    {
                        previews.submit(samples);
                    }
                },
            )
            .map_err(Signal::InputFailure)
            .and_then(|samples| {
                let Some((samples, locale)) = transcription_input(samples, locale, mode, &discard)
                else {
                    return Ok(String::new());
                };
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| Signal::Failure(e.to_string()))?;
                runtime
                    .block_on(speech.transcribe(data, samples, locale, discard.clone()))
                    .map_err(|e| Signal::Failure(format!("{e:#}")))
            });
            if !discard.is_cancelled() {
                let signal = match result {
                    Ok(text) => Signal::Transcript(text, true),
                    Err(signal) => signal,
                };
                let _ = sender.send_blocking((epoch, signal));
            }
        });
        recording
    }
    pub(super) fn finish(&self) {
        self.stop.store(true, Ordering::Release);
    }
}
impl Drop for Recording {
    fn drop(&mut self) {
        // Drop also cancels decoding after Finish (for example, when changing chats).
        self.discard.cancel();
        self.stop.store(true, Ordering::Release);
    }
}

#[derive(Default)]
struct Captured {
    samples: Vec<f32>,
    heard: bool,
    last_heard: Option<Instant>,
    failure: Option<String>,
    overlong: bool,
    /// The loudest block since the level was last reported.
    peak: f32,
    /// Speech arrived since the last provisional transcript.
    unheard: bool,
}

/// What a running recording tells the window: how loud the input is, and
/// when there is new speech worth a provisional transcript.
struct Feedback {
    mode: Mode,
    step: Option<u8>,
    reported: Option<Instant>,
    previewed: Option<Instant>,
}

impl Feedback {
    fn new(mode: Mode) -> Self {
        Self { mode, step: None, reported: None, previewed: None }
    }

    /// The level step to show, when it changed. Wake listening has no indicator.
    fn level(&mut self, state: &mut Captured, now: Instant) -> Option<u8> {
        if self.mode == Mode::Wake
            || self.reported.is_some_and(|at| now.duration_since(at) < LEVEL_EVERY)
        {
            return None;
        }
        self.reported = Some(now);
        let loudness = (std::mem::take(&mut state.peak) / FULL_LEVEL).min(1.0);
        let step = (loudness * f32::from(LEVEL_STEPS)).round() as u8;
        (self.step.replace(step) != Some(step)).then_some(step)
    }

    /// The recording so far, when dictation holds speech no preview has covered,
    /// the recognizer is free and the last preview is not too recent.
    fn preview(&mut self, state: &mut Captured, rate: u32, now: Instant, idle: bool) -> Option<Vec<i16>> {
        if self.mode != Mode::Dictation
            || !idle
            || !state.unheard
            || state.samples.len() > rate as usize * PREVIEW_SECONDS
            || self.previewed.is_some_and(|at| now.duration_since(at) < PREVIEW_EVERY)
        {
            return None;
        }
        state.unheard = false;
        self.previewed = Some(now);
        Some(resample(&state.samples, rate))
    }
}

/// One provisional transcript at a time, on the recognizer the final one uses.
struct Previews {
    queue: std::sync::mpsc::SyncSender<Vec<i16>>,
    busy: Arc<AtomicBool>,
}

impl Previews {
    fn start(
        recognize: impl Fn(Vec<i16>) -> Option<String> + Send + 'static,
        show: impl Fn(String) + Send + 'static,
    ) -> Self {
        let (queue, snapshots) = std::sync::mpsc::sync_channel::<Vec<i16>>(1);
        let busy = Arc::new(AtomicBool::new(false));
        let working = busy.clone();
        std::thread::spawn(move || {
            for samples in snapshots {
                if let Some(text) = recognize(samples) {
                    show(text);
                }
                working.store(false, Ordering::Release);
            }
        });
        Self { queue, busy }
    }

    fn idle(&self) -> bool {
        !self.busy.load(Ordering::Acquire)
    }

    fn submit(&self, samples: Vec<i16>) {
        self.busy.store(true, Ordering::Release);
        if self.queue.try_send(samples).is_err() {
            self.busy.store(false, Ordering::Release);
        }
    }
}

/// Local recognition for previews. A failure only means no preview.
fn recognizer(
    data: &std::path::Path,
    speech: &Speech,
    locale: &str,
    cancelled: CancellationToken,
) -> impl Fn(Vec<i16>) -> Option<String> + Send + 'static {
    let (data, speech, locale) = (data.to_owned(), speech.clone(), locale.to_owned());
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
    move |samples| {
        let text = runtime
            .as_ref()
            .ok()?
            .block_on(speech.transcribe(data.clone(), samples, locale.clone(), cancelled.clone()))
            .ok()?;
        (!text.trim().is_empty()).then_some(text)
    }
}

/// Previews reach the window only while their recording is still capturing.
fn preview_sink(
    epoch: u64,
    sender: &async_channel::Sender<(u64, Signal)>,
    stop: &Arc<AtomicBool>,
    discard: &CancellationToken,
) -> impl Fn(String) + Send + 'static {
    let (sender, stop, discard) = (sender.clone(), stop.clone(), discard.clone());
    move |text| {
        if !stop.load(Ordering::Acquire) && !discard.is_cancelled() {
            let _ = sender.try_send((epoch, Signal::Preview(text)));
        }
    }
}

fn transcription_input(
    samples: Vec<i16>,
    locale: String,
    mode: Mode,
    cancelled: &CancellationToken,
) -> Option<(Vec<i16>, String)> {
    if samples.is_empty() || cancelled.is_cancelled() {
        return None;
    }
    let locale = if mode == Mode::Wake && locale.trim().is_empty() {
        "en".into()
    } else {
        locale
    };
    Some((samples, locale))
}

fn wake_sample_rate(mode: Mode, rate: u32) -> Option<usize> {
    (mode == Mode::Wake).then_some(rate as usize)
}

fn record(
    stop: &AtomicBool,
    mode: Mode,
    microphone: Microphone,
    device: &Choice,
    opened: impl FnOnce(String, u32),
    mut poll: impl FnMut(&mut Captured, u32),
) -> Result<Vec<i16>, String> {
    let captured = Arc::new(Mutex::new(Captured::default()));
    let stream = (microphone.0)(mode, captured.clone(), device)?;
    opened(stream.name.clone(), stream.rate);
    let started = Instant::now();
    while !stop.load(Ordering::Acquire) && started.elapsed() < MAX {
        std::thread::sleep(Duration::from_millis(50));
        let mut state = captured.lock().unwrap();
        if let Some(failure) = &state.failure {
            return Err(failure.clone());
        }
        poll(&mut state, stream.rate);
        if pause_elapsed(mode, state.last_heard, Instant::now()) {
            break;
        }
    }
    let rate = stream.rate;
    drop(stream);
    let state = std::mem::take(&mut *captured.lock().unwrap());
    // Preserve completed manual dictation when the device shuts down during
    // finish. A wake stream would immediately reopen the failed device.
    if mode == Mode::Wake
        && let Some(error) = state.failure
    {
        return Err(error);
    }
    Ok(captured_pcm(&state, rate, mode, started.elapsed()))
}

fn open_input(
    mode: Mode,
    captured: Arc<Mutex<Captured>>,
    selected: &Choice,
) -> Result<InputStream, String> {
    let host = cpal::default_host();
    let device = selected.resolve(
        "microphone",
        || host.default_input_device(),
        || endpoints(host.input_devices()),
    )?;
    let name = device.name().unwrap_or_else(|_| selected.to_string());
    let config = device
        .default_input_config()
        .map_err(|error| format!("The microphone could not be opened: {error}"))?;
    let (rate, channels) = (
        config.sample_rate().0,
        usize::from(config.channels()).max(1),
    );
    let failed = captured.clone();
    let on_error = move |error: cpal::StreamError| {
        failed.lock().unwrap().failure = Some(format!("The microphone stopped: {error}"))
    };
    let wake = wake_sample_rate(mode, rate);
    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => stream::<f32>(
            &device,
            &config.into(),
            channels,
            captured.clone(),
            on_error,
            wake,
        ),
        cpal::SampleFormat::I16 => stream::<i16>(
            &device,
            &config.into(),
            channels,
            captured.clone(),
            on_error,
            wake,
        ),
        cpal::SampleFormat::U16 => stream::<u16>(
            &device,
            &config.into(),
            channels,
            captured.clone(),
            on_error,
            wake,
        ),
        cpal::SampleFormat::I32 => stream::<i32>(
            &device,
            &config.into(),
            channels,
            captured.clone(),
            on_error,
            wake,
        ),
        other => {
            return Err(format!(
                "The microphone's format ({other}) is not supported."
            ));
        }
    }?;
    stream
        .play()
        .map_err(|error| format!("The microphone could not be started: {error}"))?;
    Ok(InputStream {
        name,
        rate,
        _stream: Some(stream),
    })
}

fn pause_elapsed(mode: Mode, last_heard: Option<Instant>, now: Instant) -> bool {
    let pause = match mode {
        Mode::Dictation => None,
        Mode::Conversation => Some(PAUSE),
        Mode::Wake => Some(WAKE_PAUSE),
    };
    pause.is_some_and(|pause| last_heard.is_some_and(|at| now.duration_since(at) >= pause))
}

fn captured_pcm(state: &Captured, rate: u32, mode: Mode, elapsed: Duration) -> Vec<i16> {
    if !state.heard || state.overlong || (mode == Mode::Wake && elapsed >= MAX) {
        return Vec::new();
    }
    resample(&state.samples, rate)
}

fn mono_frames<T: cpal::SizedSample>(data: &[T], channels: usize) -> Vec<f32>
where
    f32: cpal::FromSample<T>,
{
    data.chunks(channels)
        .map(|frame| {
            frame
                .iter()
                .map(|sample| <f32 as cpal::FromSample<T>>::from_sample_(*sample))
                .sum::<f32>()
                / frame.len() as f32
        })
        .collect()
}

fn stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    captured: Arc<Mutex<Captured>>,
    on_error: impl FnMut(cpal::StreamError) + Send + 'static,
    wake: Option<usize>,
) -> Result<cpal::Stream, String>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    device
        .build_input_stream(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                let mono = mono_frames(data, channels);
                add(&mut captured.lock().unwrap(), &mono, wake);
            },
            on_error,
            None,
        )
        .map_err(|error| format!("The microphone could not be opened: {error}"))
}

fn add(captured: &mut Captured, mono: &[f32], wake: Option<usize>) {
    if mono.is_empty() {
        return;
    }
    let level = (mono.iter().map(|sample| sample * sample).sum::<f32>() / mono.len() as f32).sqrt();
    captured.peak = captured.peak.max(level);
    if level >= SPEECH {
        captured.heard = true;
        captured.unheard = true;
        captured.last_heard = Some(Instant::now());
    }
    if let Some(rate) = wake {
        if captured.overlong {
            return;
        }
        if captured.heard && captured.samples.len().saturating_add(mono.len()) > rate * WAKE_SECONDS
        {
            // Do not treat a later part of this same utterance as a fresh prefix.
            captured.overlong = true;
            captured.samples.clear();
            return;
        }
        if !captured.heard {
            let keep = rate / 3;
            let mono = &mono[mono.len().saturating_sub(keep)..];
            let trim = (captured.samples.len() + mono.len()).saturating_sub(keep);
            captured.samples.drain(..trim);
            captured.samples.extend_from_slice(mono);
            return;
        }
    }
    captured.samples.extend_from_slice(mono);
}

/// Average down (or interpolate up) to the recognizer's rate.
fn resample(samples: &[f32], rate: u32) -> Vec<i16> {
    let step = f64::from(rate) / f64::from(RATE);
    let count = (samples.len() as f64 / step) as usize;
    (0..count)
        .map(|index| {
            let from = (index as f64 * step) as usize;
            let to = (((index + 1) as f64 * step) as usize)
                .max(from + 1)
                .min(samples.len());
            let window = &samples[from..to];
            let mean = window.iter().sum::<f32>() / window.len().max(1) as f32;
            (mean.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_local_capture_mode_uses_the_resolved_device_and_its_own_rate() {
        let microphone = Microphone(|_, _, device| {
            let (name, rate) = device.resolve(
                "microphone",
                || Some(("Laptop", 44_100)),
                || {
                    Ok(vec![
                        ("Laptop".into(), ("Laptop", 44_100)),
                        ("Headset".into(), ("Headset", 48_000)),
                    ])
                },
            )?;
            Ok(InputStream {
                name: name.into(),
                rate,
                _stream: None,
            })
        });
        let stop = AtomicBool::new(true);
        for mode in [Mode::Wake, Mode::Dictation, Mode::Conversation] {
            for (choice, expected) in [
                (Choice::Named("Headset".into()), ("Headset".into(), 48_000)),
                (Choice::Default, ("Laptop".into(), 44_100)),
            ] {
                let mut opened = None;
                record(
                    &stop,
                    mode,
                    microphone,
                    &choice,
                    |name, rate| opened = Some((name, rate)),
                    |_, _| {},
                )
                .unwrap();
                assert_eq!(opened, Some(expected));
            }
            assert!(
                record(
                    &stop,
                    mode,
                    microphone,
                    &Choice::Named("Missing".into()),
                    |_, _| panic!(),
                    |_, _| {},
                )
                .is_err()
            );
        }
    }

    #[test]
    fn completed_capture_resamples_the_microphone_input() {
        let microphone = Microphone(|mode, captured, _| {
            assert!(mode == Mode::Dictation);
            let mut captured = captured.lock().unwrap();
            add(&mut captured, &[0.25, -0.5], None);
            captured.failure = Some("fixture device disconnected during stop".into());
            Ok(InputStream {
                name: "Test".into(),
                rate: 8_000,
                _stream: None,
            })
        });
        let stop = AtomicBool::new(true);
        assert_eq!(
            record(
                &stop,
                Mode::Dictation,
                microphone,
                &Choice::Default,
                |_, _| {},
                |_, _| {},
            )
            .unwrap(),
            [8191, 8191, -16383, -16383]
        );
    }

    #[tokio::test]
    async fn recorder_reports_the_device_failure_to_the_current_session() {
        let home = tempfile::tempdir().unwrap();
        let blocked_profile = home.path().join("profile");
        std::fs::write(&blocked_profile, []).unwrap();
        let (sender, receiver) = async_channel::unbounded();
        let _recording = Recording::start(
            blocked_profile,
            Speech::default(),
            String::new(),
            Mode::Wake,
            42,
            sender,
            Microphone(|_, _, _| Err("fixture device unavailable".into())),
            Choice::Default,
        );
        let (epoch, signal) = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(epoch, 42);
        assert!(
            matches!(signal, Signal::InputFailure(error) if error == "fixture device unavailable")
        );
    }

    #[test]
    fn a_disconnected_stream_reports_input_failure_even_during_finish() {
        let removed = Microphone(|_, state, _| {
            state.lock().unwrap().failure = Some("Microphone disconnected".into());
            Ok(InputStream {
                name: "Test".into(),
                rate: RATE,
                _stream: None,
            })
        });
        for stopping in [false, true] {
            let error = record(
                &AtomicBool::new(stopping),
                Mode::Wake,
                removed,
                &Choice::Default,
                |_, _| {},
                |_, _| {},
            )
            .unwrap_err();
            assert_eq!(error, "Microphone disconnected");
        }
    }

    #[test]
    fn only_wake_with_an_empty_locale_uses_english() {
        let cancelled = CancellationToken::new();
        let locale = |mode, locale: &str| {
            transcription_input(vec![1], locale.into(), mode, &cancelled)
                .unwrap()
                .1
        };
        assert_eq!(locale(Mode::Wake, " "), "en");
        assert_eq!(locale(Mode::Wake, "fr"), "fr");
        assert_eq!(locale(Mode::Dictation, ""), "");
        assert_eq!(locale(Mode::Conversation, ""), "");
    }

    #[test]
    fn empty_or_cancelled_capture_skips_transcription() {
        let cancelled = CancellationToken::new();
        assert!(transcription_input(Vec::new(), "en".into(), Mode::Wake, &cancelled).is_none());
        cancelled.cancel();
        assert!(transcription_input(vec![1], "en".into(), Mode::Wake, &cancelled).is_none());
    }

    #[test]
    fn only_wake_capture_uses_the_wake_sample_limit() {
        assert_eq!(wake_sample_rate(Mode::Wake, 48_000), Some(48_000));
        assert_eq!(wake_sample_rate(Mode::Dictation, 48_000), None);
        assert_eq!(wake_sample_rate(Mode::Conversation, 48_000), None);
    }

    #[test]
    fn audio_is_converted_to_what_the_recognizer_takes() {
        let second: Vec<f32> = (0..48_000)
            .map(|n| (n as f32 / 48_000.0 * 440.0 * std::f32::consts::TAU).sin() * 0.5)
            .collect();
        let samples = resample(&second, 48_000);
        assert_eq!(samples.len(), 16_000);
        let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!((14_000..=16_500).contains(&peak), "{peak}");
        assert_eq!(resample(&second[..8_000], 8_000).len(), 16_000);
        assert!(resample(&[], 44_100).is_empty());
    }

    #[test]
    fn resampling_averages_input_windows_and_saturates() {
        assert_eq!(
            resample(&[0.0, 1.0, 0.5, -1.0, -0.25, -0.25], 48_000),
            [16383, -16383]
        );
        assert_eq!(
            resample(&[0.25, -0.5, 1.5, -1.5], 8_000),
            [8191, 8191, -16383, -16383, 32767, 32767, -32767, -32767]
        );
        assert_eq!(
            resample(&[0.0, 1.0, -1.0, 0.5, 0.25, -0.5], 24_000),
            [0, 0, 16383, -4095]
        );
    }

    #[test]
    fn mono_conversion_averages_each_input_frame_without_changing_channels() {
        assert_eq!(
            mono_frames(&[1.0_f32, -1.0, 0.25, 0.75, 0.125], 2),
            [0.0, 0.5, 0.125]
        );
        assert_eq!(mono_frames(&[0.25_f32, -0.5], 1), [0.25, -0.5]);
    }

    #[test]
    fn wake_and_conversation_stop_on_distinct_pause_boundaries() {
        let heard = Instant::now();
        for (mode, pause) in [(Mode::Wake, WAKE_PAUSE), (Mode::Conversation, PAUSE)] {
            assert!(!pause_elapsed(mode, None, heard + pause));
            assert!(!pause_elapsed(
                mode,
                Some(heard),
                heard + pause - Duration::from_millis(1)
            ));
            assert!(pause_elapsed(mode, Some(heard), heard + pause));
        }
        assert!(!pause_elapsed(Mode::Dictation, Some(heard), heard + MAX));
    }

    #[test]
    fn valid_speech_is_kept_but_quiet_clipped_and_expired_wakes_are_empty() {
        let mut state = Captured {
            samples: vec![0.5, -0.25],
            ..Captured::default()
        };
        assert!(captured_pcm(&state, RATE, Mode::Wake, Duration::ZERO).is_empty());
        state.heard = true;
        assert_eq!(
            captured_pcm(&state, RATE, Mode::Wake, MAX - Duration::from_millis(1)),
            [16383, -8191]
        );
        assert!(captured_pcm(&state, RATE, Mode::Wake, MAX).is_empty());
        assert_eq!(
            captured_pcm(&state, RATE, Mode::Dictation, MAX),
            [16383, -8191]
        );
        state.overlong = true;
        assert!(captured_pcm(&state, RATE, Mode::Wake, Duration::ZERO).is_empty());
    }

    #[test]
    fn dropping_a_recording_cancels_transcription_and_stops_capture() {
        let stop = Arc::new(AtomicBool::new(false));
        let discard = CancellationToken::new();
        let recording = Recording {
            stop: stop.clone(),
            discard: discard.clone(),
        };
        assert!(!stop.load(Ordering::Relaxed));
        assert!(!discard.is_cancelled());
        drop(recording);
        assert!(stop.load(Ordering::Relaxed));
        assert!(discard.is_cancelled());
    }

    #[test]
    fn wake_capture_keeps_preroll_and_discards_overlong_utterances() {
        let rate = 16_000;
        let mut capture = Captured::default();
        for _ in 0..100 {
            add(&mut capture, &[0.002; 480], Some(rate));
        }
        assert_eq!(capture.samples.len(), rate / 3);
        assert!(!capture.heard);
        add(&mut capture, &[0.2; 480], Some(rate));
        assert_eq!(capture.samples.len(), rate / 3 + 480);
        for _ in 0..400 {
            add(&mut capture, &[0.2; 480], Some(rate));
        }
        assert!(capture.overlong);
        assert!(capture.samples.is_empty());
        assert!(capture.last_heard.is_some());
    }

    #[test]
    fn wake_capture_accepts_exactly_ten_seconds() {
        let mut captured = Captured::default();
        add(&mut captured, &[0.2; 80], Some(8));
        assert!(!captured.overlong);
        assert_eq!(captured.samples.len(), 80);
        add(&mut captured, &[0.2], Some(8));
        assert!(captured.overlong);
        assert!(captured.samples.is_empty());
    }

    #[test]
    fn silence_shows_no_level_and_asks_for_no_preview() {
        let start = Instant::now();
        let mut feedback = Feedback::new(Mode::Dictation);
        let mut state = Captured::default();
        add(&mut state, &[0.002; 480], None);
        assert_eq!(feedback.level(&mut state, start), Some(0));
        add(&mut state, &[0.002; 480], None);
        // An unchanged level is not repeated, however long the room stays quiet.
        assert_eq!(feedback.level(&mut state, start + LEVEL_EVERY), None);
        assert!(feedback.preview(&mut state, RATE, start + PREVIEW_EVERY * 5, true).is_none());
    }

    #[test]
    fn speech_moves_the_level_and_previews_stay_bounded() {
        let start = Instant::now();
        let mut feedback = Feedback::new(Mode::Dictation);
        let mut state = Captured::default();
        assert_eq!(feedback.level(&mut state, start), Some(0));
        add(&mut state, &[0.1; 480], None);
        // Reports are spaced out, and the loudest block since the last one is shown.
        assert_eq!(feedback.level(&mut state, start + LEVEL_EVERY - Duration::from_millis(1)), None);
        add(&mut state, &[0.002; 480], None);
        assert_eq!(feedback.level(&mut state, start + LEVEL_EVERY), Some(4));
        add(&mut state, &[0.9; 480], None);
        assert_eq!(feedback.level(&mut state, start + LEVEL_EVERY * 2), Some(LEVEL_STEPS));
        assert_eq!(feedback.level(&mut state, start + LEVEL_EVERY * 3), Some(0));

        // A busy recognizer is never handed a second preview.
        assert!(feedback.preview(&mut state, RATE, start, false).is_none());
        let first = feedback.preview(&mut state, RATE, start, true).unwrap();
        assert_eq!(first.len(), 480 * 3);
        // Nothing new was said, so nothing is recognized again.
        assert!(feedback.preview(&mut state, RATE, start + PREVIEW_EVERY, true).is_none());
        add(&mut state, &[0.002; 480], None);
        assert!(feedback.preview(&mut state, RATE, start + PREVIEW_EVERY, true).is_none());
        // A final partial chunk is previewed once the spacing allows it.
        add(&mut state, &[0.2; 160], None);
        let early = start + PREVIEW_EVERY - Duration::from_millis(1);
        assert!(feedback.preview(&mut state, RATE, early, true).is_none());
        let last = feedback.preview(&mut state, RATE, start + PREVIEW_EVERY, true).unwrap();
        assert_eq!(last.len(), 480 * 4 + 160);
        assert!(feedback.preview(&mut state, RATE, start + PREVIEW_EVERY * 2, true).is_none());

        // A long recording keeps its level and leaves the words to the final transcript.
        state.samples.resize(RATE as usize * PREVIEW_SECONDS, 0.0);
        add(&mut state, &[0.2; 1], None);
        assert!(feedback.preview(&mut state, RATE, start + PREVIEW_EVERY * 9, true).is_none());
        state.samples.truncate(RATE as usize * PREVIEW_SECONDS);
        assert!(feedback.preview(&mut state, RATE, start + PREVIEW_EVERY * 9, true).is_some());
    }

    #[test]
    fn only_dictation_previews_and_wake_listening_shows_no_level() {
        let now = Instant::now();
        for (mode, level, preview) in [
            (Mode::Dictation, Some(LEVEL_STEPS), true),
            (Mode::Conversation, Some(LEVEL_STEPS), false),
            (Mode::Wake, None, false),
        ] {
            let mut feedback = Feedback::new(mode);
            let mut state = Captured::default();
            add(&mut state, &[0.5; 480], None);
            assert!(feedback.level(&mut state, now) == level);
            assert_eq!(feedback.preview(&mut state, RATE, now, true).is_some(), preview);
        }
    }

    #[test]
    fn the_capture_loop_polls_the_one_open_stream() {
        static OPENED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let microphone = Microphone(|_, captured, _| {
            OPENED.fetch_add(1, Ordering::SeqCst);
            add(&mut captured.lock().unwrap(), &[0.2; 480], None);
            Ok(InputStream { name: "Test".into(), rate: RATE, _stream: None })
        });
        let stop = AtomicBool::new(false);
        let mut feedback = Feedback::new(Mode::Dictation);
        let (mut levels, mut previews) = (Vec::new(), Vec::new());
        let samples = record(&stop, Mode::Dictation, microphone, &Choice::Default, |_, _| {}, |state, rate| {
            let now = Instant::now();
            levels.extend(feedback.level(state, now));
            previews.extend(feedback.preview(state, rate, now, true));
            stop.store(true, Ordering::Release);
        })
        .unwrap();
        assert_eq!(OPENED.load(Ordering::SeqCst), 1);
        assert_eq!(levels, [LEVEL_STEPS]);
        assert_eq!(previews, [samples]);
    }

    #[test]
    fn previews_run_one_at_a_time_and_reach_only_a_capturing_recording() {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (shown, seen) = std::sync::mpsc::channel::<String>();
        let wait = Mutex::new(wait);
        let previews = Previews::start(
            move |samples| {
                wait.lock().unwrap().recv().ok()?;
                (!samples.is_empty()).then(|| format!("{} samples", samples.len()))
            },
            move |text| shown.send(text).unwrap(),
        );
        assert!(previews.idle());
        previews.submit(vec![1, 2, 3]);
        assert!(!previews.idle());
        release.send(()).unwrap();
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "3 samples");
        let settle = Instant::now();
        while !previews.idle() {
            assert!(settle.elapsed() < Duration::from_secs(2));
            std::thread::yield_now();
        }
        // Recognition that finds no words shows nothing and frees the recognizer.
        previews.submit(Vec::new());
        release.send(()).unwrap();
        while !previews.idle() {
            assert!(settle.elapsed() < Duration::from_secs(4));
            std::thread::yield_now();
        }
        assert!(seen.try_recv().is_err());

        let (sender, receiver) = async_channel::unbounded();
        let (stop, discard) = (Arc::new(AtomicBool::new(false)), CancellationToken::new());
        let sink = preview_sink(7, &sender, &stop, &discard);
        sink("heard so far".into());
        let (epoch, signal) = receiver.try_recv().unwrap();
        assert!(epoch == 7 && matches!(signal, Signal::Preview(text) if text == "heard so far"));
        stop.store(true, Ordering::Release);
        sink("after stop".into());
        stop.store(false, Ordering::Release);
        discard.cancel();
        sink("after discard".into());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn quiet_rooms_are_not_speech() {
        let mut captured = Captured::default();
        add(&mut captured, &[0.002; 480], None);
        assert!(!captured.heard);
        add(&mut captured, &[0.2; 480], None);
        assert!(captured.heard && captured.last_heard.is_some());
    }
}
