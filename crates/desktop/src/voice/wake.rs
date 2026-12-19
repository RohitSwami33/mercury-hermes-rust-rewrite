//! A lost input device is a stop, whereas a recognizer can finish normally
//! and rearm. Save the stop so relaunching the app will not reopen the device.
use super::*;

impl State {
    pub(crate) fn cancel_input(&mut self) {
        self.devices.active_input = None;
        self.wake_listening = false;
        self.epoch = self.epoch.wrapping_add(1);
        self.recording = false;
        self.finishing = false;
        self.authorizing = false;
        self.transcript.clear();
        self.clear_feedback();
        self.input.take();
        self.pending_speech = None;
    }
}

impl Mercury {
    pub(super) fn set_wake(&mut self, on: bool) -> Task<Message> {
        // Closing the device must not depend on a successful settings write.
        if !on {
            self.voice.preferences.wake_word = false;
            if self.voice.wake_listening {
                self.voice.cancel_input();
            }
        }
        if let Err(error) = State::save(|saved| saved.wake_word = on) {
            self.voice.error = Some(error);
            return Task::none();
        }
        self.voice.preferences.wake_word = on;
        self.voice.wake_failure = None;
        self.voice.wake_retry_after = None;
        if on {
            self.note(crate::tr_format!(
                "Wake word on · say “{}”. Listening happens on this computer.",
                "已启用唤醒词 · 请说“{}”。设备在本地监听。",
                "已啟用喚醒詞 · 請說「{}」。裝置在本機監聽。",
                self.voice.preferences.active_wake_phrase()
            ));
            return self.voice_update(Action::WakeArm);
        }
        self.note(tr("Wake word off."));
        Task::none()
    }

    pub(super) fn input_failed(&mut self, reason: String) {
        let listening = self.voice.wake_listening;
        if listening {
            self.voice.cancel_input();
        } else {
            // Preserve a partial manual transcript, never a wake transcript.
            self.finish_dictation();
        }
        if listening || self.voice.preferences.wake_word {
            self.voice.preferences.wake_word = false;
            self.voice.wake_retry_after = None;
            self.voice.wake_failure = Some(crate::tr_format!(
                "Wake listening stopped. {reason}",
                "唤醒监听已停止。{reason}",
                "喚醒監聽已停止。{reason}"
            ));
            self.voice.error = State::save(|saved| saved.wake_word = false).err();
            self.note(tr("Wake listening stopped. Check Voice & Audio and retry when ready."));
        } else {
            self.voice.error = Some(reason);
        }
    }
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn check_recognizer(on_device: bool, available: bool) -> Result<(), Signal> {
    if !on_device {
        return Err(Signal::Failure(tr("No on-device dictation model is available for this language. Enable or download its dictation language in macOS System Settings, then try again. Audio was not sent to a server.").into()));
    }
    if !available {
        return Err(Signal::Failure(
            tr("On-device speech recognition is temporarily unavailable.").into(),
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn check_stream(epoch: u64) -> Task<Message> {
    Task::perform(
        async { tokio::time::sleep(Duration::from_secs(2)).await },
        move |_| Message::Voice(Action::CheckInputStream(epoch)),
    )
}
