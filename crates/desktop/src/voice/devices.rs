//! Device routes belong to this computer, independent of the current profile.
//! A saved name must resolve uniquely when opening a stream, even after a refresh.
use super::*;
use crate::credential_files;
use cpal::traits::DeviceTrait;
#[cfg(not(target_os = "macos"))]
use cpal::traits::HostTrait;
use iced::widget::column;
use std::path::PathBuf;

#[cfg(target_os = "macos")]
pub(super) mod apple;
#[cfg(any(target_os = "macos", test))]
pub(super) mod routing;
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) mod speaker;
#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Choice {
    #[default]
    Default,
    Named(String),
}

impl std::fmt::Display for Choice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Default => f.write_str("System default"),
            Self::Named(name) => write!(f, "Device · {name}"),
        }
    }
}

const RESET: &str =
    "Saved audio devices are unreadable. Choose Reset devices before recording or playing speech.";
const SAVE_ERROR: &str = "Could not save device settings on this computer.";
const LIST_ERROR: &str = "Could not list audio devices. Check your audio settings and refresh.";

pub(super) fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 512 && !name.chars().any(char::is_control)
}

impl Choice {
    #[cfg(any(not(target_os = "linux"), test))]
    pub(super) fn require_system_output(&self) -> Result<(), String> {
        match self {
            Self::Default => Ok(()),
            Self::Named(_) => {
                Err("Speech uses the system-managed speaker on this platform.".into())
            }
        }
    }

    fn valid(&self) -> bool {
        match self {
            Self::Default => true,
            Self::Named(name) => valid_name(name),
        }
    }

    pub(super) fn resolve<T>(
        &self,
        kind: &str,
        default: impl FnOnce() -> Option<T>,
        all: impl FnOnce() -> Result<Vec<(String, T)>, String>,
    ) -> Result<T, String> {
        let Self::Named(name) = self else {
            return default().ok_or_else(|| format!("No default {kind} was found."));
        };
        let mut matches = all()?.into_iter().filter(|(found, _)| found == name);
        let Some((_, device)) = matches.next() else {
            return Err(format!(
                "Selected {kind} is missing. Reconnect it or choose a different device."
            ));
        };
        if matches.next().is_some() {
            return Err(format!(
                "Selected {kind} is ambiguous. Rename one device or choose System default."
            ));
        }
        Ok(device)
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Routes {
    input: Choice,
    output: Choice,
}

#[derive(Clone, Default)]
pub(crate) struct Inventory {
    inputs: Vec<String>,
    outputs: Vec<String>,
}

#[derive(Clone)]
pub(crate) enum Change {
    Refresh,
    Found(u64, Result<Inventory, String>),
    Input(Choice),
    Output(Choice),
    Reset,
}

#[derive(Default)]
pub(super) struct Devices {
    routes: Routes,
    inventory: Option<Inventory>,
    path: Option<PathBuf>,
    invalid: bool,
    refresh: u64,
    scanning: bool,
    pub(super) active_input: Option<String>,
}

fn path() -> Option<PathBuf> {
    #[cfg(not(test))]
    let directory = directories::ProjectDirs::from("io.github", "itsflownium", "Mercury Audio")?
        .data_local_dir()
        .to_owned();
    #[cfg(test)]
    let directory = Session::default_dir().ok()?.join("test-machine");
    Some(directory.join("devices.json"))
}

impl Devices {
    pub(super) fn open() -> Self {
        Self::load(path())
    }

    fn load(path: Option<PathBuf>) -> Self {
        let mut devices = Self {
            path,
            ..Self::default()
        };
        let Some(path) = devices.path.as_ref() else {
            return devices;
        };
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return devices,
            Ok(meta) if meta.is_file() && meta.len() <= 8192 => {}
            _ => {
                devices.invalid = true;
                return devices;
            }
        }
        match std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Routes>(&bytes).ok())
        {
            Some(routes) if routes.input.valid() && routes.output.valid() => {
                devices.routes = routes
            }
            _ => devices.invalid = true,
        }
        devices
    }

    pub(super) fn input(&self) -> Result<&Choice, &'static str> {
        if self.invalid {
            Err(RESET)
        } else {
            Ok(&self.routes.input)
        }
    }

    pub(super) fn output(&self) -> Result<&Choice, &'static str> {
        if self.invalid {
            Err(RESET)
        } else {
            Ok(&self.routes.output)
        }
    }

    fn save(&mut self, change: Change) -> Result<(), String> {
        let path = self.path.as_ref().ok_or(SAVE_ERROR)?;
        if matches!(change, Change::Reset) {
            let parent = path.parent().ok_or(SAVE_ERROR)?;
            std::fs::create_dir_all(parent).map_err(|_| SAVE_ERROR)?;
            let _lock = credential_files::lock(path).map_err(|_| SAVE_ERROR)?;
            if std::fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
                return Err(SAVE_ERROR.into());
            }
            let routes = Routes::default();
            let bytes = serde_json::to_vec(&routes).map_err(|_| SAVE_ERROR)?;
            credential_files::replace(path, &bytes).map_err(|_| SAVE_ERROR)?;
            self.routes = routes;
            self.invalid = false;
            return Ok(());
        }
        if self.invalid {
            return Err(RESET.into());
        }
        self.routes = credential_files::try_update_json(path, |routes: &mut Routes| {
            match change {
                Change::Input(value) => routes.input = value,
                Change::Output(value) => routes.output = value,
                _ => return Err(SAVE_ERROR.into()),
            }
            if !routes.input.valid() || !routes.output.valid() {
                return Err(SAVE_ERROR.into());
            }
            Ok(())
        })
        .map_err(|_| SAVE_ERROR)?;
        Ok(())
    }
}

pub(super) fn endpoints(
    result: Result<impl Iterator<Item = cpal::Device>, cpal::DevicesError>,
) -> Result<Vec<(String, cpal::Device)>, String> {
    result
        .map_err(|_| LIST_ERROR)?
        .map(|device| {
            let name = device.name().map_err(|_| LIST_ERROR)?;
            Ok((name, device))
        })
        .collect()
}

// This adapter enumerates the operating system's live audio devices.
#[cfg_attr(test, mutants::skip)]
fn scan() -> Result<Inventory, String> {
    #[cfg(target_os = "macos")]
    let inputs = apple::inputs()?.into_iter().map(|(name, _)| name).collect();
    #[cfg(not(target_os = "macos"))]
    let inputs = endpoints(cpal::default_host().input_devices())?
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    #[cfg(target_os = "linux")]
    let outputs = endpoints(cpal::default_host().output_devices())?
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    #[cfg(not(target_os = "linux"))]
    let outputs = Vec::new();
    Ok(Inventory { inputs, outputs })
}

impl State {
    fn preserve_dictation(&self) -> bool {
        self.recording && !self.wake_listening && !self.transcript.is_empty()
    }
}

impl Mercury {
    pub(super) fn change_device(&mut self, change: Change) -> Task<Message> {
        let devices = &mut self.voice.devices;
        match change {
            Change::Refresh => {
                devices.refresh = devices.refresh.wrapping_add(1);
                let ticket = devices.refresh;
                devices.scanning = true;
                return Task::perform(
                    async {
                        tokio::task::spawn_blocking(scan)
                            .await
                            .unwrap_or_else(|_| Err(LIST_ERROR.into()))
                    },
                    move |result| Message::Voice(Action::Devices(Change::Found(ticket, result))),
                );
            }
            Change::Found(ticket, result) => {
                if !devices.scanning || ticket != devices.refresh {
                    return Task::none();
                }
                devices.scanning = false;
                match result {
                    Ok(inventory) => {
                        devices.inventory = Some(inventory);
                        self.voice.error = None;
                    }
                    Err(error) => {
                        devices.inventory = None;
                        self.voice.error = Some(error);
                    }
                }
            }
            change => {
                let before = devices.routes.clone();
                let reset = matches!(change, Change::Reset);
                if let Err(reason) = devices.save(change) {
                    self.voice.error = Some(reason);
                    return Task::none();
                }
                let changed_input = reset || before.input != devices.routes.input;
                let changed_output = reset || before.output != devices.routes.output;
                self.voice.error = None;
                if changed_input {
                    // The saved route is for the next recording. A stopped
                    // manual input still owns its final transcript and timeout.
                    let awaiting_manual = self.voice.finishing
                        && !self.voice.conversation
                        && !self.voice.wake_listening;
                    if !awaiting_manual {
                        if self.voice.preserve_dictation() {
                            self.finish_dictation();
                        }
                        self.voice.cancel_input();
                    }
                    self.voice.conversation = false;
                    if self.voice.preferences.wake_word {
                        let _ = self.set_wake(false);
                    }
                }
                if changed_output {
                    // The old playback poll can no longer resume this conversation.
                    if self.voice.speaking.is_some() {
                        self.voice.conversation = false;
                    }
                    self.voice.interrupt_speech();
                }
            }
        }
        Task::none()
    }
}

fn options(names: &[String]) -> Vec<Choice> {
    let mut names = names.to_vec();
    names.retain(|name| valid_name(name));
    names.sort();
    names.dedup();
    std::iter::once(Choice::Default)
        .chain(names.into_iter().map(Choice::Named))
        .collect()
}

fn picker<'a>(
    label: &'static str,
    choice: &Choice,
    names: Option<&[String]>,
    edit: fn(Choice) -> Change,
) -> Element<'a, Message> {
    let mut body = column![
        row![
            text(label).size(13).width(110),
            pick_list(
                options(names.unwrap_or_default()),
                Some(choice.clone()),
                move |v| Message::Voice(Action::Devices(edit(v)))
            )
            .text_size(12)
            .padding(7)
            .width(Fill)
        ]
        .spacing(12)
        .align_y(Alignment::Center)
    ]
    .spacing(4);
    if let Some(names) = names
        && let Err(error) = choice.resolve(
            &label.to_lowercase(),
            || Some(()),
            || Ok(names.iter().map(|n| (n.clone(), ())).collect()),
        )
    {
        body = body.push(text(error).size(12));
    }
    body.into()
}

pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let d = &app.voice.devices;
    let mut body = column![
        row![
            text("Devices on this computer").size(14),
            Space::new().width(Fill),
            button(
                text(if d.scanning {
                    "Looking…"
                } else {
                    "Refresh devices"
                })
                .size(12)
            )
            .on_press_maybe(
                (!d.scanning).then_some(Message::Voice(Action::Devices(Change::Refresh)))
            )
            .style(button::secondary),
        ]
        .align_y(Alignment::Center),
    ]
    .spacing(8);
    if d.invalid {
        return body
            .push(text(RESET).size(12))
            .push(
                button(text("Reset devices").size(12))
                    .on_press(Message::Voice(Action::Devices(Change::Reset))),
            )
            .into();
    }
    body = body.push(picker(
        "Microphone",
        &d.routes.input,
        d.inventory.as_ref().map(|i| i.inputs.as_slice()),
        Change::Input,
    ));
    if let Some(name) = &d.active_input
        && (app.voice.recording || app.voice.wake_listening)
    {
        body = body.push(text(format!("Listening · {name}")).size(12));
    }
    if cfg!(target_os = "linux") {
        body = body.push(picker(
            "Speaker",
            &d.routes.output,
            d.inventory.as_ref().map(|i| i.outputs.as_slice()),
            Change::Output,
        ));
        if app.voice.speaking.is_some() {
            body = body.push(text(format!("Speaking · {}", d.routes.output)).size(12));
        }
    } else {
        body = body.push(text("Speaker · System-managed output").size(12));
    }
    if app.voice.preferences.wake_word {
        body = body.push(
            text("Changing the microphone turns off wake listening until you enable it again.")
                .size(12),
        );
    }
    body.into()
}
