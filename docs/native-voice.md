# Use local voice

[Mercury documentation](INDEX.md)

## Purpose

Dictate, have a voice conversation, or turn on a wake phrase without a Python recognizer.

## Overview

Windows and Linux use Mercury's Rust recognizer for dictation and conversation input. It runs quantized Whisper base on the CPU, without taking graphics memory. macOS desktop uses the system's on-device speech recognizer. The gateway uses the Rust recognizer for eligible voice notes. None of these paths use the Python plugin host.

## Get started

1. Open **Voice & Audio** and use the microphone button. Mercury downloads about 77 MiB of model files on first use and verifies them before loading. Subsequent recognition works offline.
2. To listen while Mercury is idle on Windows or Linux, enter a phrase like **Hey Mercury**, save, and turn on **Listen for a wake phrase**. The microphone is not armed at startup unless wake listening was enabled. Existing wake preferences are preserved.
3. Say the phrase on its own to start a voice conversation, or continue with your request in the same breath. If you already have a draft, the request is appended without sending it. On macOS, enable `/wake on`, say the default phrase, then wait for recording to start before speaking your request.

Leave **Language** blank to follow the app language. In English, Whisper detects the dictation language and uses English for wake detection. macOS uses its system recognizer. Enter a locale such as `fr` to override these defaults.

## Chinese speech · 中文语音 / 中文語音

The Simplified and Traditional Chinese interfaces default to `zh-CN` and `zh-TW` respectively. Both use **你好水星** as the default wake phrase. Windows and Linux accept a continuous request such as **你好水星打开笔记** or **你好水星打開筆記**. Clear a custom wake phrase and save to restore the default.

Whisper uses the same Chinese model token for both locales and may transcribe either script. For macOS, install the appropriate on-device dictation language. Read-aloud prefers an installed Mandarin voice for the selected region, then another Mandarin voice, then the system default. Choosing a specific voice overrides this selection.

If a microphone disconnects, cannot open, or loses permission, Mercury turns off wake listening. **Voice & Audio** shows the reason. Reconnect the device or grant permission, then choose **Retry wake listening** or enter `/wake on`. Changing chats and restarting the app leave listening off. A quiet recording or a temporary recognizer error can still rearm automatically. If this app build cannot start dictation, automatic listening pauses for this launch and your saved preference stays intact.

The recognizer works in memory. Only the model files are downloaded. Audio is not uploaded by the recognizer. Once you submit a transcribed command, its text is handled like any other message and may be sent to your configured model provider.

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
