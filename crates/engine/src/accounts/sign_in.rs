//! The CLI-backed providers' own sign-in, run from the Accounts list.
//!
//! A provider that declares a [`Login`](super::Login) can be signed in without a terminal: this
//! module runs its CLI in the profile's own login directory with an environment that carries no
//! credential, surfaces the sign-in page it prints, forwards a pasted code to its stdin, and judges
//! the outcome from the exit status plus the login the CLI left behind. Retrying reuses the same
//! directory, so a half-finished attempt does not lose what the CLI already wrote.
use super::{Login, Provider, Status, provider, status_at};
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// Where a CLI keeps one login for this profile: the same directory on every attempt and retry.
pub fn login_dir(root: &Path, id: &str) -> PathBuf { root.join("cli-logins").join(id) }

/// The environment a sign-in keeps: enough to find and run the CLI, and nothing that carries a
/// credential. `HOME`/`USERPROFILE` are replaced by the login directory in [`SignIn::start`].
const INHERITED: &[&str] = &[
    "PATH", "PATHEXT", "SYSTEMROOT", "WINDIR", "SYSTEMDRIVE", "COMSPEC", "APPDATA", "LOCALAPPDATA",
    "PROGRAMDATA", "PROGRAMFILES", "PROGRAMFILES(X86)", "PROGRAMW6432", "USERNAME", "USERDOMAIN",
    "TEMP", "TMP", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE",
];

/// The longest line this app keeps from a CLI; a progress bar or a dumped banner can run forever.
const LINE_LIMIT: usize = 400;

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

/// One line of the CLI's output, already bounded and stripped of credentials, plus the sign-in
/// page when the line carries one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event { pub line: String, pub url: Option<String> }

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
    root: PathBuf,
    dir: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Lines<BufReader<ChildStdout>>,
    stdout_open: bool,
    stderr: async_channel::Receiver<String>,
    stderr_open: bool,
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
        let dir = login_dir(root, id);
        std::fs::create_dir_all(&dir).map_err(|error| Start::Failed(error.to_string()))?;
        let mut command = Command::new(login.program);
        command.args(login.args).current_dir(&dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .env_clear();
        for key in INHERITED {
            if let Some(value) = std::env::var_os(key) { command.env(key, value); }
        }
        command.env("HOME", &dir)
            .env("USERPROFILE", &dir)
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("TERM", "dumb");
        if let Some(key) = login.dir_env { command.env(key, &dir); }
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(Start::Missing),
            Err(error) => return Err(Start::Failed(error.to_string())),
        };
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
        let stderr_pipe = child.stderr.take();
        let (sender, receiver) = async_channel::bounded(64);
        if let Some(pipe) = stderr_pipe {
            let mut lines = BufReader::new(pipe).lines();
            tokio::spawn(async move {
                while let Ok(Some(line)) = lines.next_line().await {
                    if sender.send(line).await.is_err() { break; }
                }
            });
        }
        Ok(Self {
            provider: id, login, root: root.to_owned(), dir, child, stdin, stdout, stdout_open: true,
            stderr: receiver, stderr_open: true, cancelled: false, finished: None,
        })
    }

    /// The provider this attempt signs in.
    pub fn provider(&self) -> Option<&'static Provider> { provider(self.provider) }
    /// The directory the CLI runs in, reused by a retry.
    pub fn dir(&self) -> &Path { &self.dir }

    /// The next line the CLI prints, or how it ended. Lines are redacted and bounded here, so no
    /// caller has to remember to do it.
    pub async fn next(&mut self) -> Step {
        if let Some(outcome) = self.finished.clone() { return Step::Exited(outcome); }
        loop {
            let stdout = &mut self.stdout;
            let stderr = &mut self.stderr;
            let child = &mut self.child;
            let stdout_open = &mut self.stdout_open;
            let stderr_open = &mut self.stderr_open;
            // Biased: the lines the CLI wrote before it exited are already in the pipes, so read
            // them before the exit report ends the attempt and drops them.
            tokio::select! {
                biased;
                line = stdout.next_line(), if *stdout_open => match line {
                    Ok(Some(line)) => if let Some(event) = event(&line) { return Step::Event(event) },
                    // A read error and the end of the stream both leave nothing more to read.
                    _ => *stdout_open = false,
                },
                line = stderr.recv(), if *stderr_open => match line {
                    Ok(line) => if let Some(event) = event(&line) { return Step::Event(event) },
                    Err(_) => *stderr_open = false,
                },
                status = child.wait() => {
                    let outcome = outcome(status, self.cancelled, &self.root, self.provider, self.login);
                    self.finished = Some(outcome.clone());
                    return Step::Exited(outcome);
                }
            }
        }
    }

    /// Type a code into the waiting CLI.
    pub async fn submit(&mut self, code: &str) -> Result<()> {
        let Some(stdin) = self.stdin.as_mut() else { bail!("The sign-in is no longer waiting for a code") };
        let code = code.trim();
        if code.is_empty() { bail!("Enter the code the sign-in page shows") }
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

fn outcome(status: std::io::Result<std::process::ExitStatus>, cancelled: bool, root: &Path, id: &str, login: Login) -> Outcome {
    if cancelled { return Outcome::Cancelled; }
    match status {
        Err(_) => Outcome::Failed(None),
        Ok(status) if status.success() => {
            let status = status_at(root, id);
            // The login file is evidence too: a CLI may save it in its login directory while the
            // provider's status checks a home this process does not share.
            if status.logged_in || login_dir(root, id).join(login.credential).is_file() {
                Outcome::SignedIn(Status { logged_in: true, source: status.source })
            } else {
                Outcome::Unconfirmed
            }
        }
        Ok(status) => Outcome::Failed(status.code()),
    }
}

/// A line as the app may show it: bounded, with every credential-shaped value replaced.
fn event(line: &str) -> Option<Event> {
    let mut text = line.to_owned();
    crate::privacy::redact(&mut text);
    let text = bound(text.trim_end());
    if text.is_empty() { return None; }
    let url = sign_in_url(&text);
    Some(Event { line: text, url })
}

fn bound(line: &str) -> String {
    match line.char_indices().nth(LINE_LIMIT) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line.to_owned(),
    }
}

/// The sign-in page a line names: the first http(s) URL, without the punctuation prose puts after it.
pub fn sign_in_url(line: &str) -> Option<String> {
    let start = line.find("https://").or_else(|| line.find("http://"))?;
    let rest = &line[start..];
    let end = rest.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`')).unwrap_or(rest.len());
    let url = rest[..end].trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | ')' | ']' | '}'));
    // A bare scheme is not a page: what follows `://` must start like a host.
    let host = url.split_once("://").map_or("", |(_, host)| host);
    host.chars().next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '[').then(|| url.to_owned())
}

#[cfg(test)]
mod tests;
