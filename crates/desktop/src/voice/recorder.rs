//! Microphone recording for platforms without a native dictation service. The recording is
//! transcribed on this computer and then discarded.
use super::{
    Signal,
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
            let transcribe = |samples, locale| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?;
                runtime
                    .block_on(speech.transcribe(data, samples, locale, discard.clone()))
                    .map_err(|e| format!("{e:#}"))
            };
            run(&stop, &discard, mode, microphone, &device, locale, epoch, &sender, transcribe);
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

/// One recording from open microphone to its single result. A discarded recording sends nothing.
fn run(
    stop: &AtomicBool,
    discard: &CancellationToken,
    mode: Mode,
    microphone: Microphone,
    device: &Choice,
    locale: String,
    epoch: u64,
    sender: &async_channel::Sender<(u64, Signal)>,
    transcribe: impl FnOnce(Vec<i16>, String) -> Result<String, String>,
) {
    let take = record(stop, mode, microphone, device, |name, rate| {
        let _ = sender.try_send((epoch, Signal::InputOpened(name, rate)));
    });
    let signal = outcome(take, locale, mode, discard, transcribe);
    if !discard.is_cancelled() {
        let _ = sender.send_blocking((epoch, signal));
    }
}

/// The result of a take, transcribing it at most once. When the device ended the take and its
/// speech then cannot be transcribed, both causes are reported as the device failure they began
/// with, so the caller stops using that input instead of treating it as a recognizer fault.
fn outcome(
    take: Result<Take, String>,
    locale: String,
    mode: Mode,
    discard: &CancellationToken,
    transcribe: impl FnOnce(Vec<i16>, String) -> Result<String, String>,
) -> Signal {
    let take = match take {
        Ok(take) => take,
        Err(failure) => return Signal::InputFailure(failure),
    };
    let Some((samples, locale)) = transcription_input(take.samples, locale, mode, discard) else {
        return heard(String::new(), take.interrupted);
    };
    match (transcribe(samples, locale), take.interrupted) {
        (Ok(text), interrupted) => heard(text, interrupted),
        (Err(error), None) => Signal::Failure(error),
        (Err(error), Some(reason)) => Signal::InputFailure(format!("{reason} {error}")),
    }
}

/// What one recording captured.
#[derive(Debug, PartialEq, Eq)]
struct Take {
    samples: Vec<i16>,
    /// The device failure that ended a manual take before the user stopped it.
    interrupted: Option<String>,
}

/// The words of a finished take. One the device cut short carries the reason, and one with no
/// words is only the device failure.
fn heard(text: String, interrupted: Option<String>) -> Signal {
    match interrupted {
        None => Signal::Transcript(text, true),
        Some(reason) if text.trim().is_empty() => Signal::InputFailure(reason),
        Some(reason) => Signal::Interrupted(text, reason),
    }
}

#[derive(Default)]
struct Captured {
    samples: Vec<f32>,
    heard: bool,
    last_heard: Option<Instant>,
    failure: Option<String>,
    overlong: bool,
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
) -> Result<Take, String> {
    let captured = Arc::new(Mutex::new(Captured::default()));
    let stream = (microphone.0)(mode, captured.clone(), device)?;
    opened(stream.name.clone(), stream.rate);
    let started = Instant::now();
    let mut interrupted = None;
    while !stop.load(Ordering::Acquire) && started.elapsed() < MAX {
        std::thread::sleep(Duration::from_millis(50));
        let state = captured.lock().unwrap();
        if let Some(failure) = &state.failure {
            // Only a manual take is offered as a draft. A conversation would send what it
            // heard, and wake audio never reaches the composer.
            if mode != Mode::Dictation {
                return Err(failure.clone());
            }
            interrupted = Some(failure.clone());
            break;
        }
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
    let samples = captured_pcm(&state, rate, mode, started.elapsed());
    match interrupted {
        // Nothing usable was heard, so this is only a device failure.
        Some(failure) if samples.is_empty() => Err(failure),
        interrupted => Ok(Take {
            samples,
            interrupted,
        }),
    }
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
    if level >= SPEECH {
        captured.heard = true;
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
                record(&stop, mode, microphone, &choice, |name, rate| {
                    opened = Some((name, rate))
                })
                .unwrap();
                assert_eq!(opened, Some(expected));
            }
            assert!(
                record(
                    &stop,
                    mode,
                    microphone,
                    &Choice::Named("Missing".into()),
                    |_, _| panic!()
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
                |_, _| {}
            )
            .unwrap(),
            Take {
                samples: vec![8191, 8191, -16383, -16383],
                interrupted: None,
            }
        );
    }

    #[test]
    fn a_manual_take_keeps_its_speech_when_the_device_ends_before_stop() {
        let ended_after_speech = Microphone(|_, captured, _| {
            let mut captured = captured.lock().unwrap();
            add(&mut captured, &[0.25, -0.5], None);
            captured.failure = Some("fixture device ended".into());
            Ok(InputStream {
                name: "Test".into(),
                rate: RATE,
                _stream: None,
            })
        });
        let take = |mode, microphone| {
            record(
                &AtomicBool::new(false),
                mode,
                microphone,
                &Choice::Default,
                |_, _| {},
            )
        };
        assert_eq!(
            take(Mode::Dictation, ended_after_speech).unwrap(),
            Take {
                samples: vec![8191, -16383],
                interrupted: Some("fixture device ended".into()),
            }
        );
        // A conversation would send what it heard, and wake audio is never a draft.
        for mode in [Mode::Conversation, Mode::Wake] {
            assert_eq!(
                take(mode, ended_after_speech).unwrap_err(),
                "fixture device ended"
            );
        }
        let ended_in_silence = Microphone(|_, captured, _| {
            let mut captured = captured.lock().unwrap();
            add(&mut captured, &[0.0, 0.0], None);
            captured.failure = Some("fixture device ended".into());
            Ok(InputStream {
                name: "Test".into(),
                rate: RATE,
                _stream: None,
            })
        });
        assert_eq!(
            take(Mode::Dictation, ended_in_silence).unwrap_err(),
            "fixture device ended"
        );
    }

    #[test]
    fn an_interrupted_take_is_offered_only_when_it_has_words() {
        assert!(matches!(heard("words".into(), None), Signal::Transcript(text, true) if text == "words"));
        assert!(matches!(heard(String::new(), None), Signal::Transcript(text, true) if text.is_empty()));
        assert!(matches!(
            heard("words".into(), Some("ended".into())),
            Signal::Interrupted(text, reason) if text == "words" && reason == "ended"
        ));
        assert!(matches!(heard(" \n".into(), Some("ended".into())), Signal::InputFailure(reason) if reason == "ended"));
    }

    /// Speech, then the device ends on its own a moment after the stream opens.
    const ENDS_AFTER_SPEECH: Microphone = Microphone(|_, captured, _| {
        add(&mut captured.lock().unwrap(), &[0.25, -0.5], None);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            captured.lock().unwrap().failure = Some("fixture device ended".into());
        });
        Ok(InputStream {
            name: "Test".into(),
            rate: RATE,
            _stream: None,
        })
    });

    #[test]
    fn a_device_end_stays_an_input_failure_when_the_speech_cannot_be_transcribed() {
        let live = CancellationToken::new();
        let take = |interrupted: Option<&str>| {
            Ok(Take {
                samples: vec![1, 2],
                interrupted: interrupted.map(str::to_owned),
            })
        };
        let failing = |_, _| Err("The local speech model is unavailable".to_owned());
        // Both causes are shown, and the caller follows the input-failure path.
        assert!(matches!(
            outcome(take(Some("fixture device ended")), String::new(), Mode::Dictation, &live, failing),
            Signal::InputFailure(reason) if reason == "fixture device ended The local speech model is unavailable"
        ));
        // A recognizer fault on a take the user stopped is still only that.
        assert!(matches!(
            outcome(take(None), String::new(), Mode::Dictation, &live, failing),
            Signal::Failure(reason) if reason == "The local speech model is unavailable"
        ));
        assert!(matches!(
            outcome(Err("fixture device unavailable".into()), String::new(), Mode::Dictation, &live, failing),
            Signal::InputFailure(reason) if reason == "fixture device unavailable"
        ));
    }

    #[tokio::test]
    async fn a_failed_offline_recognizer_after_a_device_end_reports_the_device_and_a_second_take_opens() {
        let home = tempfile::tempdir().unwrap();
        // A file where the model folder belongs: the recognizer fails without any network.
        let blocked_profile = home.path().join("profile");
        std::fs::write(&blocked_profile, []).unwrap();
        let (sender, receiver) = async_channel::unbounded();
        let next = async || {
            tokio::time::timeout(Duration::from_secs(10), receiver.recv())
                .await
                .unwrap()
                .unwrap()
        };
        let start = |epoch| {
            Recording::start(
                blocked_profile.clone(),
                Speech::default(),
                String::new(),
                Mode::Dictation,
                epoch,
                sender.clone(),
                ENDS_AFTER_SPEECH,
                Choice::Default,
            )
        };

        let first = start(1);
        assert!(matches!(next().await, (1, Signal::InputOpened(..))));
        let (epoch, signal) = next().await;
        let Signal::InputFailure(reason) = signal else {
            panic!("a device end is an input failure even when transcription fails")
        };
        assert_eq!(epoch, 1);
        assert!(reason.starts_with("fixture device ended ") && reason.len() > "fixture device ended ".len(), "{reason}");
        drop(first);

        // The failed take is settled: a second one opens the microphone and reports once more.
        let _second = start(2);
        assert!(matches!(next().await, (2, Signal::InputOpened(..))));
        assert!(matches!(next().await, (2, Signal::InputFailure(_))));
        assert!(receiver.is_empty(), "each take reports exactly once");
    }

    /// Cancellation that arrives while the take is being transcribed wins: the transcriber is
    /// held until the recording is discarded, so the order is fixed and nothing is reported.
    #[test]
    fn a_take_cancelled_during_transcription_reports_nothing() {
        let stop = AtomicBool::new(false);
        let discard = CancellationToken::new();
        let (sender, receiver) = async_channel::unbounded();
        let (started, transcribing) = std::sync::mpsc::channel::<()>();
        let (cancelled, proceed) = std::sync::mpsc::channel::<()>();
        let canceller = {
            let discard = discard.clone();
            std::thread::spawn(move || {
                if transcribing.recv().is_ok() {
                    discard.cancel();
                    cancelled.send(()).unwrap();
                }
            })
        };
        let mut transcriptions = 0;
        run(&stop, &discard, Mode::Dictation, ENDS_AFTER_SPEECH, &Choice::Default, String::new(), 7, &sender, |samples, _| {
            transcriptions += 1;
            assert_eq!(samples, [8191, -16383]);
            started.send(()).unwrap();
            proceed.recv().unwrap();
            Ok("words".into())
        });
        // A take that never reached the transcriber releases the canceller instead of hanging.
        drop(started);
        canceller.join().unwrap();
        assert_eq!(transcriptions, 1);
        let mut signals = Vec::new();
        while let Ok(signal) = receiver.try_recv() {
            signals.push(signal);
        }
        assert!(matches!(&signals[..], [(7, Signal::InputOpened(..))]), "a cancelled take reports nothing");
    }

    /// Stop, cancellation and the device's own end land within the same poll of the capture loop.
    /// Whichever wins, the take is transcribed at most once and reports at most once. Cancellation
    /// that loses the race to delivery leaves the one result that was already sent.
    #[test]
    fn stop_and_cancellation_racing_the_device_end_transcribe_at_most_once() {
        use std::sync::atomic::AtomicUsize;
        for round in 0..24 {
            let (stops, cancels) = (round % 2 == 0, round % 3 == 0);
            let stop = Arc::new(AtomicBool::new(false));
            let discard = CancellationToken::new();
            let transcriptions = Arc::new(AtomicUsize::new(0));
            let (sender, receiver) = async_channel::unbounded();
            let racer = {
                let (stop, discard) = (stop.clone(), discard.clone());
                std::thread::spawn(move || {
                    // The fixture's device ends 60 ms after it opens.
                    std::thread::sleep(Duration::from_millis(50 + round % 4 * 5));
                    if stops {
                        stop.store(true, Ordering::Release);
                    }
                    if cancels {
                        discard.cancel();
                    }
                })
            };
            let counted = transcriptions.clone();
            run(&stop, &discard, Mode::Dictation, ENDS_AFTER_SPEECH, &Choice::Default, String::new(), 7, &sender, |samples, _| {
                counted.fetch_add(1, Ordering::SeqCst);
                assert_eq!(samples, [8191, -16383], "the speech heard before the end is what is transcribed");
                Ok("words".into())
            });
            racer.join().unwrap();
            let mut results = Vec::new();
            while let Ok((epoch, signal)) = receiver.try_recv() {
                assert_eq!(epoch, 7);
                if !matches!(signal, Signal::InputOpened(..)) {
                    results.push(signal);
                }
            }
            let transcribed = transcriptions.load(Ordering::SeqCst);
            assert!(transcribed <= 1 && results.len() <= 1, "round {round}: {transcribed} transcriptions, {} results", results.len());
            if !cancels {
                assert_eq!(transcribed, 1, "round {round}: the take is transcribed whoever ended it");
                assert!(matches!(
                    &results[..],
                    [Signal::Transcript(text, true)] | [Signal::Interrupted(text, _)] if text == "words"
                ), "round {round}");
            }
        }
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
    fn quiet_rooms_are_not_speech() {
        let mut captured = Captured::default();
        add(&mut captured, &[0.002; 480], None);
        assert!(!captured.heard);
        add(&mut captured, &[0.2; 480], None);
        assert!(captured.heard && captured.last_heard.is_some());
    }
}
