# Use local voice

[Mercury documentation](INDEX.md)

## Purpose

Dictate, have a voice conversation, or turn on a wake phrase without a Python recognizer.

## Overview

Windows and Linux use Mercury's Rust recognizer for dictation and conversation input. It runs quantized Whisper base on the CPU, without taking graphics memory. macOS desktop uses the system's on-device speech recognizer. The gateway uses the Rust recognizer for eligible voice notes. None of these paths use the Python plugin host.

While the Rust recorder is listening for dictation or a conversation, the composer shows a small level meter beside the microphone, so you can tell whether sound is reaching Mercury. During dictation it also shows the words heard so far. These words are temporary: they come from the same recording and the same local model, appear only once the model is installed, and are replaced by the transcript when you finish. A preview never downloads or repairs the model: if a file is missing or damaged there are no previews, and the final transcript fetches it as usual. When the recording ends, by you or because the microphone stopped, a preview still being recognized is cancelled so the final transcript does not wait for it. A preview is never added to your draft or sent. Stopping, cancelling, changing chats or switching microphones clears it. Silence asks for no preview, one preview runs at a time at most every two seconds, and a recording longer than thirty seconds keeps its level meter and leaves the words to the final transcript.

## Get started

1. Review **Settings → Voice** and use the microphone button in chat. On Windows and Linux, Mercury downloads about 77 MiB of model files on first use and verifies them before loading. Subsequent recognition works offline.
2. On Windows or Linux, leave **Wake phrase** blank for the language default or enter a custom phrase. Select **Save voice settings**, then turn on **Listen for a wake phrase**. Mercury listens at startup only if you enabled this option.
3. Say the phrase on its own to start a voice conversation, or continue with your request in the same breath. If you already have a draft, the request is appended without sending it. On macOS, enable `/wake on`, say the default phrase, then wait for recording to start before speaking your request.

Leave **Language** blank to follow the app language. In English, Whisper detects the dictation language and uses English for wake detection. macOS uses its system recognizer. Enter a locale such as `fr` to override these defaults.

On Windows and Linux, the **Hey Mercury** default saved by older versions follows the app language when **Language** is blank. To keep that exact phrase across language changes, type **Hey Mercury** in **Wake phrase** and save. Clear the field and save to restore the automatic choice.

## Chinese speech · 中文语音 / 中文語音

The Simplified and Traditional Chinese interfaces default to `zh-CN` and `zh-TW` respectively. Both use **你好水星** as the default wake phrase. Windows and Linux accept a continuous request such as **你好水星打开笔记** or **你好水星打開筆記**.

Whisper uses the same Chinese model token for both locales and may transcribe either script. For macOS, install the appropriate on-device dictation language. Read-aloud prefers an installed Mandarin voice for the selected region, then another Mandarin voice, then the system default. Choosing a specific voice overrides this selection.

If a microphone disconnects, cannot open, or loses permission, Mercury turns off wake listening. **Settings → Voice** shows the reason. Reconnect the device or grant permission, then choose **Retry wake listening** or enter `/wake on`. Changing chats and restarting the app leave listening off. A quiet recording or a temporary recognizer error can still rearm automatically. If this app build cannot start dictation, automatic listening pauses for this launch and your saved preference stays intact.

The recognizer works in memory. Only the model files are downloaded. Audio is not uploaded by the recognizer. Once you submit a transcribed command, its text is handled like any other message and may be sent to your configured model provider.

Turn off **Read replies aloud** to stop automatic playback and clear a reply waiting for dictation to finish. The read button on an individual message remains available. **Stop speaking** cancels the current and queued audio. In a voice conversation, starting another spoken turn interrupts the previous reply. Switching chats or signing out ends playback. Turning off automatic reading during a spoken reply ends the conversation so the microphone stays off. A speaker failure ends the conversation without reopening the microphone. Changing speakers during playback also ends the conversation. A manual recording keeps running.

Starting a voice conversation needs an installed speech voice. Without one Mercury explains the missing output instead of starting a silent conversation: ordinary dictation still works, and a wake request goes to the end of the draft and preserves selected text. A conversation whose speech output disappears ends with the reason.

## Choose audio devices

Open **Voice & Audio** and choose **Refresh devices**. Choose **System default** to follow the operating system, or select a microphone by name. Dictation, conversations and wake listening use the same input. The active input and sample rate appear while listening. Selections are saved on this computer outside profile settings.

If the microphone stops during a manual recording on Windows or Linux, Mercury transcribes what it had already heard, adds those words to the draft and shows why the recording ended. Nothing is sent until you send it. A recording with no speech shows only the failure. If the words it had heard cannot be transcribed, both reasons are shown and it is still treated as a microphone failure, so wake listening stays off until you enable it again. If the microphone is missing or several inputs share its name, recording stops. Reconnect or rename the device, refresh the list, and select a unique input. Changing the microphone turns off wake listening. Enable it again when ready. When dictation is already finishing, Mercury keeps the transcript and uses the new input for the next recording.

On Linux you can also select a speaker. Mercury routes local eSpeak audio to the selected output. On macOS and Windows the system speech service manages the speaker. Use the operating system sound settings to switch it.

## Offline setup

You can preinstall the three pinned files below under `speech-models/whisper-base-q8` in the active profile data directory, or set `MERCURY_NATIVE_VOICE_MODEL` to a directory containing them. Rename the downloaded weights file to `model.gguf`. Mercury verifies all three checksums before loading them.

| File | Source | SHA-256 |
| --- | --- | --- |
| `config.json` | [OpenAI Whisper base](https://huggingface.co/openai/whisper-base/tree/e37978b90ca9030d5170a5c07aadb050351a65bb) | `a153c53883a6799b6f056b4a8d1a515c9926d03994682ba88a7616618d7da0c1` |
| `tokenizer.json` | [OpenAI Whisper base](https://huggingface.co/openai/whisper-base/tree/e37978b90ca9030d5170a5c07aadb050351a65bb) | `27fc476bfe7f17299480be2273fc0608e4d5a99aba2ab5dec5374b4482d1a566` |
| `model.gguf` | [Whisper base Q8_0 conversion](https://huggingface.co/oxide-lab/whisper-base-GGUF/blob/f4721d8552658ff921f4a572eb19f7fa5739e4cc/whisper-base-q8_0.gguf) | `7073e51db7ab02b38cc4fceeac39adc2d7a19beb98badf66aa708f4f0ac71aa9` |

## Test it

- Recognizer: `cargo test --locked -p mercury-native-speech`.
- Desktop voice: `cargo test --locked -p mercury-desktop --lib voice::`.
- Warm-model probe: `cargo run --locked --release -p mercury-native-speech --example wake_probe -- MODEL_DIR "Hey Jerry" CLIP.pcm ...`. Use 16 kHz signed 16-bit little-endian mono PCM. The probe reports each transcript, match and inference time. Compare first-use setup and a warm recognizer separately.

## Related docs

- [Run your first chat](first-chat.md)
- [Desktop verification](verification.md)

## Notes

Windows and Linux match the wake phrase at the start of an utterance, ignoring punctuation and case. They wait for a pause before processing the request. The quantized model stays in RAM after first use. macOS looks for the greeting anywhere in the live transcript.

Wake listening pauses during inference, dictation and speech playback. Quiet or very long utterances and names that the model spells differently can still be missed. Turn off the wake listener with `/wake off` or, on Windows and Linux, under **Settings → Voice**.
