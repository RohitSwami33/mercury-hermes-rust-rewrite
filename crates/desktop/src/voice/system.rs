//! Installed operating-system speech services. No shell interprets message text:
//! the fixed native-service invocation receives UTF-8 content through stdin.
use crate::i18n::tr;
use super::Voice;
use std::{
    cell::RefCell,
    io::Write,
    path::PathBuf,
    process::{Child, Command, Stdio},
};

#[cfg(target_os = "windows")]
fn program() -> Option<PathBuf> {
    let root = std::env::var_os("SystemRoot")?;
    let path = PathBuf::from(root).join("System32/WindowsPowerShell/v1.0/powershell.exe");
    path.is_file().then_some(path)
}
#[cfg(target_os = "linux")]
fn program() -> Option<PathBuf> {
    [
        "/usr/bin/espeak-ng",
        "/usr/local/bin/espeak-ng",
        "/usr/bin/espeak",
        "/usr/local/bin/espeak",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|path| path.is_file())
}
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn program() -> Option<PathBuf> {
    None
}

#[cfg(target_os = "windows")]
fn powershell(path: PathBuf, script: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut command = Command::new(path);
    command
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .creation_flags(0x0800_0000);
    command
}

pub(super) fn voices() -> Vec<Voice> {
    let Some(path) = program() else {
        return Vec::new();
    };
    #[cfg(target_os = "windows")]
    {
        let script = r#"$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[System.Text.UTF8Encoding]::new(); Add-Type -AssemblyName System.Speech; $s=New-Object System.Speech.Synthesis.SpeechSynthesizer; $v=@($s.GetInstalledVoices() | Where-Object Enabled | ForEach-Object { @{ id=$_.VoiceInfo.Name; name=($_.VoiceInfo.Name+' ('+$_.VoiceInfo.Culture.Name+')'); locale=$_.VoiceInfo.Culture.Name } }); ConvertTo-Json -Compress -InputObject $v; $s.Dispose()"#;
        let Ok(output) = powershell(path, script)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        #[derive(serde::Deserialize)]
        struct Installed {
            id: String,
            name: String,
            locale: String,
        }
        let Ok(installed) = serde_json::from_slice::<Vec<Installed>>(&output.stdout) else {
            return Vec::new();
        };
        if installed.is_empty() {
            return Vec::new();
        }
        let mut voices = vec![Voice {
            id: String::new(),
            name: "System voice".into(),
            locale: String::new(),
        }];
        voices.extend(installed.into_iter().map(|v| Voice {
            id: v.id,
            name: v.name,
            locale: v.locale,
        }));
        voices
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(output) = Command::new(path)
            .arg("--voices")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        let mut voices = vec![Voice {
            id: String::new(),
            name: "System voice".into(),
            locale: String::new(),
        }];
        for line in String::from_utf8_lossy(&output.stdout).lines().skip(1) {
            let columns: Vec<_> = line.split_whitespace().collect();
            if columns.len() >= 5 {
                voices.push(Voice {
                    id: columns[4].into(),
                    name: format!("{} ({})", columns[3].replace('_', " "), columns[1]),
                    locale: columns[1].into(),
                });
            }
        }
        voices.dedup_by(|a, b| a.id == b.id);
        voices
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = path;
        Vec::new()
    }
}

pub(super) struct Output {
    child: RefCell<Option<Child>>,
    #[cfg(target_os = "linux")]
    route: RefCell<Option<super::devices::speaker::Route>>,
}
impl Output {
    pub(super) fn new() -> Self {
        Self {
            child: RefCell::new(None),
            #[cfg(target_os = "linux")]
            route: RefCell::new(None),
        }
    }
    fn speech_request(
        path: Option<PathBuf>,
        text: &str,
        voice_id: &str,
        speed: f32,
    ) -> Result<(Command, Vec<u8>), String> {
        if text.trim().is_empty() {
            return Err(tr("This message has no text to read.").into());
        }
        if text.len() > 128 * 1024 {
            return Err(tr("This message exceeds the 128 KiB speech limit.").into());
        }
        let path = path.ok_or(tr("The installed system speech service is unavailable"))?;
        #[cfg(target_os = "windows")]
        let (command, input) = {
            let script = r#"$ErrorActionPreference='Stop'; [Console]::InputEncoding=[System.Text.UTF8Encoding]::new(); Add-Type -AssemblyName System.Speech; $p=([Console]::In.ReadToEnd() | ConvertFrom-Json); $s=New-Object System.Speech.Synthesis.SpeechSynthesizer; try { if ($p.voice.Length -gt 0) { $s.SelectVoice($p.voice) }; $s.Rate=[int]$p.rate; $s.Speak([string]$p.text) } finally { $s.Dispose() }"#;
            let rate = ((speed.log2() * 5.0).round() as i32).clamp(-10, 10);
            let input = serde_json::to_vec(
                &serde_json::json!({"text":text,"voice":voice_id,"rate":rate}),
            )
            .map_err(|e| e.to_string())?;
            (powershell(path, script), input)
        };
        #[cfg(target_os = "linux")]
        let (command, input) = {
            let mut command = Command::new(path);
            command.args([
                "--stdin",
                "-s",
                &(175.0 * speed).round().to_string(),
            ]);
            if !voice_id.is_empty() {
                command.arg("-v").arg(voice_id);
            }
            (command, text.as_bytes().to_vec())
        };
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let (command, input) = {
            let _ = (voice_id, speed);
            (Command::new(path), text.as_bytes().to_vec())
        };
        Ok((command, input))
    }
    pub(super) fn speak(
        &self,
        text: &str,
        voice_id: &str,
        speed: f32,
        #[cfg(target_os = "linux")] output: &super::devices::Choice,
    ) -> Result<(), String> {
        self.stop();
        let (mut command, input) = Self::speech_request(program(), text, voice_id, speed)?;
        let stdout = Stdio::null();
        #[cfg(target_os = "linux")]
        let (stdout, routed) = if matches!(output, super::devices::Choice::Named(_)) {
            let device = super::devices::speaker::resolve(output)?;
            command.arg("--stdout");
            (Stdio::piped(), Some(device))
        } else {
            (stdout, None)
        };
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(stdout)
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| crate::tr_format!("Could not start system speech: {e}", "无法启动系统语音。{e}", "無法啟動系統語音。{e}"))?;
        #[cfg(target_os = "linux")]
        if let Some(device) = routed {
            match super::devices::speaker::Route::start(device, child.stdout.take()) {
                Ok(route) => {
                    self.route.replace(Some(route));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error);
                }
            }
        }
        if let Some(mut stdin) = child.stdin.take() {
            std::thread::spawn(move || {
                let _ = stdin.write_all(&input);
            });
        }
        self.child.replace(Some(child));
        Ok(())
    }
    pub(super) fn speaking(&self) -> Result<bool, String> {
        #[cfg(target_os = "linux")]
        if let Some(route) = self.route.borrow().as_ref()
            && route.busy()?
        {
            return Ok(true);
        }
        #[cfg(target_os = "linux")]
        self.route.borrow_mut().take();
        let mut current = self.child.borrow_mut();
        let Some(child) = current.as_mut() else {
            return Ok(false);
        };
        match child.try_wait() {
            Ok(None) => Ok(true),
            Ok(Some(status)) => {
                current.take();
                if status.success() {
                    Ok(false)
                } else {
                    Err(tr("The system speech service could not read this message. Check the installed voice and audio output.").into())
                }
            }
            Err(error) => {
                if let Some(mut child) = current.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                Err(crate::tr_format!("Could not read system speech state: {error}", "无法读取系统语音状态。{error}", "無法讀取系統語音狀態。{error}"))
            }
        }
    }
    pub(super) fn stop(&self) {
        #[cfg(target_os = "linux")]
        self.route.borrow_mut().take();
        if let Some(mut child) = self.child.borrow_mut().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn stopping_the_system_sink_reaps_its_process_and_clears_busy_state() {
    use super::playback::Sink;
    let output = Output::new();
    assert!(!Sink::busy(&output).unwrap());
    // A pipe keeps the child alive without using the system speaker.
    let child = Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    output.child.replace(Some(child));
    assert!(Sink::busy(&output).unwrap());
    Sink::stop(&output);
    assert!(output.child.borrow().is_none());
    assert!(!Sink::busy(&output).unwrap());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Language, activate};

    #[test]
    fn speech_limit_counts_utf8_bytes_before_requesting_a_voice() {
        activate(Some(Language::Traditional));
        let request = |text: &str| Output::speech_request(None, text, "", 1.0).unwrap_err();
        assert_eq!(request("　"), "這則訊息沒有可朗讀的文字。");
        let mut message = "水".repeat(43690) + "!!";
        assert_eq!(message.len(), 131072);
        assert_eq!(request(&message), "已安裝的系統語音服務不可用");
        message.push('!');
        assert_eq!(request(&message), "這則訊息超過 128 KiB 的朗讀限制。");
        activate(None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn espeak_lists_the_system_default_and_installed_voice_locales() {
        activate(Some(Language::Simplified));
        let installed = voices();
        if program().is_some() {
            assert_eq!(installed[0].to_string(), "系统语音");
            assert!(installed[0].id.is_empty() && installed[0].locale.is_empty());
            assert!(installed.iter().any(|v| !v.id.is_empty() && !v.locale.is_empty()));
        } else {
            assert!(installed.is_empty());
        }
        activate(None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn espeak_sends_only_voice_and_speed_as_options() {
        let message = "你好，水星！ -v en";
        for (voice, expected) in [
            ("", vec!["--stdin", "-s", "350"]),
            ("sit/cmn", vec!["--stdin", "-s", "350", "-v", "sit/cmn"]),
        ] {
            let (command, input) =
                Output::speech_request(Some("espeak".into()), message, voice, 2.0).unwrap();
            assert_eq!(command.get_args().collect::<Vec<_>>(), expected);
            assert_eq!(input, message.as_bytes());
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_receives_the_selected_voice_and_chinese_text_in_json() {
        for (speed, rate) in [(0.5, -5), (2.0, 5)] {
            let (command, input) = Output::speech_request(
                Some("powershell.exe".into()), "早安，水星！", "中文語音", speed,
            ).unwrap();
            assert!(command.get_args().all(|arg| !arg.to_string_lossy().contains("水星")));
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&input).unwrap(),
                serde_json::json!({"text":"早安，水星！", "voice":"中文語音", "rate":rate})
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn speech_status_tracks_a_live_child_until_stopped() {
        let output = Output::new();
        assert!(!output.speaking().unwrap());
        let child = Command::new("/bin/cat").stdin(Stdio::piped()).spawn().unwrap();
        output.child.replace(Some(child));
        assert!(output.speaking().unwrap());
        output.stop();
        assert!(!output.speaking().unwrap());
    }
}
