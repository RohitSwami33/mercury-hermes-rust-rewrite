//! The CLI-backed providers' own sign-in, run from the Accounts list.
//!
//! A provider that declares a [`Login`](super::Login) can be signed in without a terminal: this
//! module runs its CLI in the profile's own login directory with an environment that carries no
//! credential, surfaces the sign-in page it prints, forwards a pasted code to its stdin, and judges
//! the outcome from the exit status and a fresh CLI status check. Retrying reuses the same
//! directory, so a half-finished attempt does not lose what the CLI already wrote.
use super::{Login, Provider, Status, provider};
use anyhow::{Result, bail};
use std::{path::{Path, PathBuf}, process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};

/// Where a CLI keeps one login for this profile: the same directory on every attempt and retry.
fn login_dir(root: &Path, id: &str) -> PathBuf { root.join("cli-logins").join(id) }

// A restored profile must not redirect sign-in or sign-out to another profile.
fn checked_dir(root: &Path, id: &str, create: bool) -> std::io::Result<PathBuf> {
    use std::io::{Error, ErrorKind};
    if Path::new(id).file_name() != Some(id.as_ref()) {
        return Err(Error::new(ErrorKind::InvalidInput, "Invalid provider name"));
    }
    let dir = login_dir(root, id);
    let mut expected = root.canonicalize()?;
    for name in ["cli-logins", id] {
        expected.push(name);
        if create {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.recursive(true).create(&expected)?;
        }
        if expected.canonicalize()? != expected {
            return Err(Error::new(ErrorKind::InvalidInput, "Sign-in directory points outside this profile"));
        }
    }
    Ok(dir)
}

/// The environment a sign-in keeps: enough to find and run the CLI, and nothing that carries a
/// credential. `HOME`/`USERPROFILE` are replaced by the login directory in [`SignIn::start`].
const INHERITED: &[&str] = &[
    "PATH", "PATHEXT", "SYSTEMROOT", "WINDIR", "SYSTEMDRIVE", "COMSPEC",
    "PROGRAMDATA", "PROGRAMFILES", "PROGRAMFILES(X86)", "PROGRAMW6432", "USERNAME", "USERDOMAIN",
    "TEMP", "TMP", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE",
];

fn command(login: Login, args: &[&str], dir: &Path) -> Command {
    let mut command = Command::new(login.program);
    command.args(args).current_dir(dir).kill_on_drop(true).env_clear();
    for key in INHERITED {
        if let Some(value) = std::env::var_os(key) { command.env(key, value); }
    }
    command.env("HOME", dir).env("USERPROFILE", dir)
        .env("APPDATA", dir.join("config")).env("LOCALAPPDATA", dir.join("data"))
        .env("XDG_CONFIG_HOME", dir.join("config")).env("XDG_DATA_HOME", dir.join("data"))
        .env("XDG_STATE_HOME", dir.join("state")).env("TERM", "dumb")
        .env(login.dir_env, dir);
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    command
}

// Only the provider can confirm its own login, including one saved in the OS keychain.
// Keep status and logout output (which can identify the account) out of the app entirely.
async fn succeeds(login: Login, args: &[&str], dir: &Path) -> bool {
    let mut command = command(login, args, dir);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    matches!(tokio::time::timeout(Duration::from_secs(15), command.status()).await, Ok(Ok(status)) if status.success())
}

pub async fn cli_connected(root: &Path, account: &Provider) -> bool {
    let Some(login) = account.login else { return false };
    let Ok(dir) = checked_dir(root, account.id, false) else { return false };
    succeeds(login, login.status, &dir).await
}

pub async fn cli_disconnect(root: &Path, account: &Provider) -> bool {
    let Some(login) = account.login else { return false };
    let Ok(dir) = checked_dir(root, account.id, false) else { return false };
    succeeds(login, login.logout, &dir).await
}

/// Why a sign-in could not start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Start {
    /// The provider's CLI is not on this machine.
    Missing,
    /// This provider has no sign-in Mercury can run (it keeps its terminal flow).
    Unsupported,
    /// Anything else: a directory that cannot be made, a refused launch.
    Failed(String),
}

impl std::fmt::Display for Start {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("The provider CLI is not installed"),
            Self::Unsupported => f.write_str("This provider signs in from its own terminal"),
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

/// CLI output can include pasted codes and tokens. Only expose the provider's sign-in link.
#[derive(Clone, PartialEq, Eq)]
pub struct Event { pub url: String }

impl std::fmt::Debug for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Event").finish_non_exhaustive()
    }
}

/// One step of a running sign-in.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Event(Event),
    Exited(Outcome),
}

/// How a sign-in ended.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// The user cancelled: the CLI was stopped.
    Cancelled,
    /// The CLI stopped with this exit code (`None` when it was killed without one).
    Failed(Option<i32>),
    /// The CLI exited cleanly and the provider now reports an account.
    SignedIn(Status),
    /// The CLI exited cleanly but no login was saved: installed is not signed in.
    Unconfirmed,
}

/// A CLI sign-in in flight. Dropping it stops the CLI (`kill_on_drop`), which is what ends an
/// attempt replaced by another one or by a gateway shutdown.
pub struct SignIn {
    provider: &'static str,
    login: Login,
    dir: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    pages: async_channel::Receiver<Event>,
    exit: Option<std::io::Result<std::process::ExitStatus>>,
    cancelled: bool,
    finished: Option<Outcome>,
}

impl std::fmt::Debug for SignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignIn").field("provider", &self.provider).field("dir", &self.dir).finish_non_exhaustive()
    }
}

impl SignIn {
    /// Run `id`'s CLI sign-in against the profile at `root`.
    pub async fn start(root: &Path, id: &str) -> Result<Self, Start> {
        let provider = provider(id).ok_or(Start::Unsupported)?;
        let login = provider.login.ok_or(Start::Unsupported)?;
        Self::start_spec(root, provider.id, login).await
    }

    async fn start_spec(root: &Path, id: &'static str, login: Login) -> Result<Self, Start> {
        let dir = checked_dir(root, id, true).map_err(|error| Start::Failed(error.to_string()))?;
        let mut command = command(login, login.args, &dir);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(Start::Missing),
            Err(error) => return Err(Start::Failed(error.to_string())),
        };
        let stdin = child.stdin.take();
        let (sender, pages) = async_channel::bounded(2);
        tokio::spawn(read_pages(child.stdout.take().expect("piped stdout"), sender.clone()));
        tokio::spawn(read_pages(child.stderr.take().expect("piped stderr"), sender));
        Ok(Self {
            provider: id, login, dir, child, stdin, pages, exit: None, cancelled: false, finished: None,
        })
    }

    /// Drain both output pipes, even when the provider exits immediately after printing a link.
    pub async fn next(&mut self) -> Step {
        if let Some(outcome) = self.finished.clone() { return Step::Exited(outcome); }
        if self.exit.is_none() {
            tokio::select! {
                page = self.pages.recv(), if !self.cancelled => match page {
                    Ok(event) => return Step::Event(event),
                    Err(_) => self.exit = Some(self.child.wait().await),
                },
                status = self.child.wait() => self.exit = Some(status),
            }
        }
        if !self.cancelled && let Ok(Ok(event)) = tokio::time::timeout(Duration::from_secs(1), self.pages.recv()).await {
            return Step::Event(event);
        }
        let outcome = if self.cancelled {
            Outcome::Cancelled
        } else {
            match &self.exit {
                Some(Ok(status)) if status.success() => {
                    if succeeds(self.login, self.login.status, &self.dir).await {
                        Outcome::SignedIn(Status { logged_in: true, source: "CLI sign-in".into() })
                    } else {
                        Outcome::Unconfirmed
                    }
                }
                Some(Ok(status)) => Outcome::Failed(status.code()),
                _ => Outcome::Failed(None),
            }
        };
        self.finished = Some(outcome.clone());
        Step::Exited(outcome)
    }

    /// Type a code into the waiting CLI.
    pub async fn submit(&mut self, code: &str) -> Result<()> {
        let Some(stdin) = self.stdin.as_mut() else { bail!("The sign-in is no longer waiting for a code") };
        let code = code.trim();
        if code.is_empty() || code.len() > 1024 || code.contains(char::is_control) { bail!("Enter the code the sign-in page shows") }
        stdin.write_all(code.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        Ok(())
    }

    /// Stop the CLI. The next [`next`](Self::next) reports [`Outcome::Cancelled`].
    pub fn cancel(&mut self) {
        self.cancelled = true;
        let _ = self.child.start_kill();
    }
}

// A CLI may print progress forever without a newline. Bound each read before allocation.
async fn read_pages(pipe: impl AsyncRead + Unpin, pages: async_channel::Sender<Event>) {
    let mut reader = BufReader::new(pipe);
    let mut line = Vec::new();
    let mut skipping = false;
    loop {
        line.clear();
        let Ok(n) = (&mut reader).take(8193).read_until(b'\n', &mut line).await else { break };
        if n == 0 { break; }
        if skipping || n == 8193 {
            skipping = !line.ends_with(b"\n");
            continue;
        }
        if let Ok(text) = std::str::from_utf8(&line)
            && let Some(url) = sign_in_url(text)
            && pages.send(Event { url }).await.is_err()
        {
            break;
        }
    }
}

fn sign_in_url(line: &str) -> Option<String> {
    let start = line.find("https://")?;
    let rest = &line[start..];
    let end = rest.find(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '<' | '>' | '`')).unwrap_or(rest.len());
    let url = reqwest::Url::parse(rest[..end].trim_end_matches(['.', ',', ';', ':', ')', ']', '}'])).ok()?;
    if !matches!(url.host_str(), Some("claude.ai" | "console.anthropic.com" | "platform.claude.com"))
        || url.path() != "/oauth/authorize" || url.port().is_some()
        || !url.username().is_empty() || url.password().is_some()
    {
        return None;
    }
    Some(url.into())
}

#[cfg(test)]
mod tests;
