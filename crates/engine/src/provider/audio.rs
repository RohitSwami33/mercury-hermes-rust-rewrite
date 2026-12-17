//! Whether a route is sent an attached audio clip.
use super::{Protocol, Provider};
use crate::settings::AudioInput;

impl Provider {
    /// Why this route is not sent an attached audio clip, when it is not. The profile's
    /// `audio_input` decides: `text` never sends one, `native` sends one wherever the protocol can
    /// carry it, and `auto` also needs the provider's catalog to list audio input for the model.
    pub(crate) async fn audio_refusal(&self) -> Option<&'static str> {
        match self.options().audio_input {
            AudioInput::Text => Some("audio input is set to text for this profile"),
            _ if self.protocol_kind() == Protocol::Anthropic => Some("this model's API does not accept audio"),
            AudioInput::Native => None,
            AudioInput::Auto => (crate::models::accepts_audio(self.config()).await != Some(true))
                .then_some("this model is not known to accept audio"),
        }
    }
}
