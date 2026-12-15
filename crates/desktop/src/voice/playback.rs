//! Keep user-initiated playback independent of the automatic reply preference.
//! Polls belong to a single utterance and the chat that requested it.
use super::*;

#[cfg(target_os = "macos")]
use mac::Output;
#[cfg(not(target_os = "macos"))]
use system::Output;

#[cfg(test)]
mod tests;

pub(super) trait Sink {
    fn play(
        &self,
        body: &str,
        voice_id: &str,
        speed: f32,
        output: &devices::Choice,
    ) -> Result<(), String>;
    fn busy(&self) -> Result<bool, String>;
    fn stop(&self);
}

impl Sink for Output {
    fn play(
        &self,
        body: &str,
        voice_id: &str,
        speed: f32,
        output: &devices::Choice,
    ) -> Result<(), String> {
        #[cfg(not(target_os = "linux"))]
        {
            output.require_system_output()?;
            self.speak(body, voice_id, speed)
        }
        #[cfg(target_os = "linux")]
        self.speak(body, voice_id, speed, output)
    }

    fn busy(&self) -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            Ok(self.speaking())
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.speaking()
        }
    }

    fn stop(&self) {
        Output::stop(self);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    Message,
    Reply,
}

pub(super) struct Owner {
    pub(super) origin: Origin,
    directory: Option<std::path::PathBuf>,
}

pub(super) struct PendingSpeech {
    pub(super) id: String,
    pub(super) body: String,
    pub(super) owner: Owner,
}

impl Owner {
    pub(super) fn matches(&self, app: &Mercury) -> bool {
        self.directory.as_deref() == app.current.as_ref().map(|s| s.directory.as_path())
    }
}

impl State {
    pub(crate) fn defer_automatic_reply(&self) -> bool {
        self.finishing
            && self.preferences.auto_read
            && !self.conversation
            && self.speech_unavailable().is_none()
    }

    fn resume_after_speech(&self, running: bool) -> bool {
        self.conversation && !running && !self.has_active_input() && !self.finishing
    }

    /// A conversation whose speech output disappeared cannot speak the reply or listen again.
    /// End it with the reason instead of leaving it on with no next step.
    pub(crate) fn end_unspoken_conversation(&mut self) {
        if !self.conversation {
            return;
        }
        if let Some(reason) = self.speech_unavailable() {
            self.conversation = false;
            self.error = Some(reason.into());
        }
    }

    pub(super) fn interrupt_speech(&mut self) {
        self.pending_speech = None;
        self.stop_output();
    }

    fn stop_output(&mut self) {
        self.speech_epoch = self.speech_epoch.wrapping_add(1);
        if let Some(output) = &self.output {
            output.stop();
        }
        self.speaking = None;
        self.speech_owner = None;
    }

    pub(super) fn stop_automatic_reading(&mut self) -> bool {
        self.pending_speech
            .take_if(|s| s.owner.origin == Origin::Reply);
        if self
            .speech_owner
            .as_ref()
            .is_some_and(|s| s.origin == Origin::Reply)
        {
            self.stop_output();
            return true;
        }
        false
    }
}

fn poll(epoch: u64) -> Task<Message> {
    Task::perform(
        async { tokio::time::sleep(Duration::from_millis(250)).await },
        move |_| Message::Voice(Action::PollSpeech(epoch)),
    )
}

impl Mercury {
    pub(crate) fn read_reply(&mut self, id: String, body: String) -> Task<Message> {
        self.play_speech(id, body, Origin::Reply)
    }

    pub(super) fn play_speech(
        &mut self,
        id: String,
        body: String,
        origin: Origin,
    ) -> Task<Message> {
        if origin == Origin::Reply && !(self.voice.preferences.auto_read || self.voice.conversation)
        {
            return Task::none();
        }
        if let Some(reason) = self.voice.speech_unavailable() {
            self.voice.conversation = false;
            self.voice.error = Some(reason.into());
            return Task::none();
        }
        if self.voice.wake_listening {
            self.voice.cancel_input();
        }
        let owner = Owner {
            origin,
            directory: self.current.as_ref().map(|s| s.directory.clone()),
        };
        if self.voice.recording || self.voice.finishing {
            // Never cut off the first words of a new turn to play an older answer.
            if origin == Origin::Reply
                && (self.voice.conversation
                    || self.voice.recording
                    || self
                        .voice
                        .pending_speech
                        .as_ref()
                        .is_some_and(|s| s.owner.origin == Origin::Message))
            {
                return Task::none();
            }
            self.voice.pending_speech = Some(PendingSpeech { id, body, owner });
            return if self.voice.recording {
                self.voice_update(Action::StopRecord)
            } else {
                Task::none()
            };
        }
        if self.voice.authorizing {
            if origin == Origin::Reply {
                return Task::none();
            }
            self.voice.cancel_input();
        }
        self.voice.interrupt_speech();
        self.voice.error = None;
        let output = self
            .voice
            .output
            .get_or_insert_with(|| Box::new(Output::new()));
        let route = match self.voice.devices.output() {
            Ok(route) => route,
            Err(reason) => {
                self.voice.conversation = false;
                self.voice.error = Some(reason.into());
                return Task::none();
            }
        };
        let voice_id = self.voice.preferences.output_voice_id(&self.voice.voices);
        match output.play(&body, voice_id, self.voice.preferences.speed, route) {
            Ok(()) => {
                self.voice.speaking = Some(id);
                self.voice.speech_owner = Some(owner);
                poll(self.voice.speech_epoch)
            }
            Err(error) => {
                self.voice.conversation = false;
                self.voice.error = Some(error);
                Task::none()
            }
        }
    }

    pub(super) fn poll_speech(&mut self, epoch: u64) -> Task<Message> {
        if epoch != self.voice.speech_epoch || self.voice.speaking.is_none() {
            return Task::none();
        }
        if !self
            .voice
            .speech_owner
            .as_ref()
            .is_some_and(|owner| owner.matches(self))
        {
            self.voice.interrupt_speech();
            return Task::none();
        }
        if let Some(output) = &self.voice.output {
            match output.busy() {
                Ok(true) => return poll(epoch),
                Err(error) => {
                    self.voice.error = Some(error);
                    self.voice.conversation = false;
                    self.voice.stop_output();
                    return Task::none();
                }
                Ok(false) => {}
            }
        }
        self.voice.speaking = None;
        self.voice.speech_owner = None;
        if self.voice.resume_after_speech(self.running) {
            return self.voice_update(Action::Record);
        }
        Task::none()
    }
}
