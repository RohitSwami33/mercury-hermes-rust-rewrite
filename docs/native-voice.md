# Use local voice

[Mercury documentation](INDEX.md)

## Purpose

Dictate, have a voice conversation, or turn on a wake phrase without a Python recognizer.

## Overview

Windows and Linux use Mercury's Rust recognizer for dictation and conversation input. It runs quantized Whisper base on the CPU, without taking graphics memory. macOS desktop uses the system's on-device speech recognizer. The gateway uses the Rust recognizer for eligible voice notes. None of these paths use the Python plugin host.

## Get started

1. Open **Voice & Audio** and use the microphone button. Mercury downloads about 77 MiB of model files on first use and verifies them before loading. Subsequent recognition works offline.
2. To listen while Mercury is idle on Windows or Linux, enter a phrase like **Hey Mercury**, save, and turn on **Listen for a wake phrase**. The microphone is not armed at startup unless wake listening was enabled. Existing wake preferences are preserved.
3. Say the phrase on its own to start a voice conversation, or continue with your request in the same breath. If you already have a draft, the request is appended without sending it. On macOS, use the fixed **Hey Mercury** phrase via `/wake on` if the system recognizer is available.

For dictation, leave Language blank for language detection, or set a code such as `fr`. For wake detection, blank uses English; set the language explicitly for a phrase in another language.

If a microphone disconnects, cannot open, or loses permission, Mercury turns off wake listening. **Voice & Audio** shows the reason. Reconnect the device or grant permission, then choose **Retry wake listening** or enter `/wake on`. Changing chats and restarting the app leave listening off. A quiet recording or a temporary recognizer error can still rearm automatically. If this app build cannot start dictation, automatic listening pauses for this launch and your saved preference stays intact.

The recognizer works in memory. Only the model files are downloaded. Audio is not uploaded by the recognizer. Once you submit a transcribed command, its text is handled like any other message and may be sent to your configured model provider.

Turn off **Read replies aloud** to stop automatic playback and clear a reply waiting for dictation to finish. The read button on an individual message remains available. **Stop speaking** cancels the current and queued audio. In a voice conversation, starting another spoken turn interrupts the previous reply. Switching chats or signing out ends playback. Turning off automatic reading during a spoken reply ends the conversation so the microphone stays off. A speaker failure ends the conversation without reopening the microphone. Changing speakers during playback also ends the conversation. A manual recording keeps running.

## Choose audio devices

Open **Voice & Audio** and choose **Refresh devices**. Choose **System default** to follow the operating system, or select a microphone by name. Dictation, conversations and wake listening use the same input. The active input and sample rate appear while listening. Selections are saved on this computer outside profile settings.

If the microphone is missing or several inputs share its name, recording stops. Reconnect or rename the device, refresh the list, and select a unique input. Changing the microphone turns off wake listening. Enable it again when ready. When dictation is already finishing, Mercury keeps the transcript and uses the new input for the next recording.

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

Wake matching uses the exact words at the start of the transcript, ignoring punctuation and case. It waits for a pause and stops listening during inference, dictation and speech playback. Quiet or very long utterances and names that the model spells differently can still be missed. Turn off the wake listener in Voice & Audio or with `/wake off`. The quantized model stays in RAM after first use.
