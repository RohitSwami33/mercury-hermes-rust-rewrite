//! Settings › Gateways › SSH: reach the upstream agent on another machine the way the
//! desktop's SSH mode does (hermes_cli/gateway_connections_ssh_remote.py):
//! upload a one-use session token under ~/.hermes/desktop-ssh/<ownership>/,
//! start `hermes serve --isolated --host 127.0.0.1 --port 0` with that token
//! file and an owner nonce, read the port from its HERMES_*_READY log line,
//! then forward a local port to it with `ssh -L`. Chats then use the remote
//! gateway path (remote.rs) over http://127.0.0.1:<local port>.
use crate::i18n::tr;
use super::connections::Ssh;
use std::{io::Write, path::Path, process::{Child, Command, Stdio}, sync::{Arc, Mutex}, time::{Duration, Instant}};

/// A live tunnel: the local URL, its session token, and what to tear down.
#[derive(Clone)]
pub(super) struct Tunnel {
    pub url: String,
    pub token: String,
    pub host: String,
    _guard: Arc<Guard>,
}
/// Owns the forward and the remote serve; closes both when the last Tunnel copy goes away.
struct Guard { remote_pid: Mutex<Option<String>>, files: String, ssh: Ssh, forward: Mutex<Option<Child>> }
impl Drop for Guard {
    fn drop(&mut self) {
        if let Ok(mut forward) = self.forward.lock() && let Some(mut child) = forward.take() { let _ = child.kill(); let _ = child.wait(); }
        // A fixture owns nothing on the remote side, so it runs no ssh command when it goes.
        if self.files.is_empty() { return; }
        // Only consult the remote pid file if the launch reply was lost.
        // Even a remembered pid can be reused after the original agent exits.
        let known = self.remote_pid.lock().ok().and_then(|pid| pid.clone());
        let pid = known.or_else(|| run(&self.ssh, &format!("cat \"{}.pid\"", self.files), None).ok());
        let command = cleanup_command(&self.files, pid.as_deref().map(str::trim));
        let _ = run(&self.ssh, &command, None);
    }
}

/// Match the stock CLI's normalized profile IDs, including its explicit default alias.
pub(super) fn profile_flag(profile: &str) -> Result<String, String> {
    let name = profile.trim().to_ascii_lowercase();
    if name.is_empty() { return Ok(String::new()); }
    if name != "default" && (!mercury_library::profiles::valid_name(&name)
        || matches!(name.as_str(), "hermes" | "test" | "tmp" | "root" | "sudo"))
    {
        return Err(crate::tr_format!("“{name}” is not a profile name. Use up to 64 letters, digits, - or _, starting with a letter or digit. Avoid reserved names.", "「{name}」不是有效的配置文件名。请使用最多 64 个字母、数字、- 或 _，以字母或数字开头，避免使用保留名称。", "「{name}」不是有效的設定檔名稱。請使用最多 64 個字母、數字、- 或 _，以字母或數字開頭，避免使用保留名稱。"));
    }
    Ok(format!("-p {} ", quoted(&name)))
}

/// `value` as one POSIX shell word: an apostrophe in a path is kept, not dropped.
fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub(super) fn agent_command(ssh: &Ssh) -> String {
    if ssh.agent_path.trim().is_empty() { "\"$(command -v hermes || echo $HOME/.local/bin/hermes)\"".to_owned() }
        else { quoted(ssh.agent_path.trim()) }
}

fn hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}
fn getrandom(buf: &mut [u8]) {
    // uuid v4 is backed by the OS RNG.
    for chunk in buf.chunks_mut(16) { let id = uuid::Uuid::new_v4(); chunk.copy_from_slice(&id.as_bytes()[..chunk.len()]); }
}

/// ssh argv for `target`, with the saved user, port and identity file. Batch
/// mode never prompts; the first host key is pinned (accept-new).
fn base(ssh: &Ssh) -> Result<Command, String> {
    let host = ssh.host.trim();
    if host.is_empty() { return Err(tr("Enter an SSH host before connecting.").into()); }
    if host.starts_with('-') || ssh.user.starts_with('-') || ssh.key.starts_with('-') { return Err(tr("That host is not valid.").into()); }
    let mut command = Command::new("ssh");
    command.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "StrictHostKeyChecking=accept-new", "-o", "ServerAliveInterval=15"]);
    #[cfg(test)]
    if let Some(path) = tests::KNOWN_HOSTS.get() { command.args(["-o", &format!("UserKnownHostsFile={}", path.display()), "-F", "/dev/null"]); }
    if !ssh.port.trim().is_empty() { command.args(["-p", ssh.port.trim()]); }
    if !ssh.key.trim().is_empty() { command.args(["-i", ssh.key.trim()]); }
    Ok(command)
}
fn target(ssh: &Ssh) -> String {
    if ssh.user.trim().is_empty() { ssh.host.trim().to_owned() } else { format!("{}@{}", ssh.user.trim(), ssh.host.trim()) }
}
fn run(ssh: &Ssh, script: &str, stdin: Option<&str>) -> Result<String, String> {
    let mut command = base(ssh)?;
    command.arg("--").arg(target(ssh)).arg(script).stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|_| tr("ssh is not available on this computer.").to_owned())?;
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) { let _ = pipe.write_all(input.as_bytes()); }
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        return Err(if stderr.contains("timed out") { tr("SSH connection timed out. The host may be unreachable or asleep.").into() }
            else if stderr.contains("permission denied") { tr("The host refused this key. Check the user and identity file.").into() }
            else if stderr.contains("could not resolve") { tr("That host name could not be found.").into() }
            else { crate::tr_format!("The remote command failed: {}", "远程命令失败：{}", "遠端命令失敗：{}", String::from_utf8_lossy(&output.stderr).trim()) });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The 32-hex ownership id for this machine's connections (stable per library).
fn ownership_id(root: &Path) -> Result<String, String> {
    let path = root.join("ssh-ownership-id");
    let _lock = super::credential_files::lock(&path)?;
    if let Ok(id) = std::fs::read_to_string(&path)
        && id.trim().len() == 32 && id.trim().bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Ok(id.trim().to_owned());
    }
    let id = hex(16);
    super::credential_files::replace(&path, id.as_bytes())?;
    Ok(id)
}

/// The port in a serve log's ready line (READY_RE).
pub(super) fn ready_port(log: &str) -> Option<u16> {
    let regex = regex::Regex::new(r"(?:^|[^\w])HERMES_(?:BACKEND|DASHBOARD)_READY port=(\d+)").ok()?;
    regex.captures_iter(log).last().and_then(|c| c[1].parse().ok()).filter(|p| *p > 0)
}

fn startup_port(log: &str, now: Instant, deadline: Instant) -> Result<Option<u16>, String> {
    if let Some(port) = ready_port(log) { return Ok(Some(port)); }
    if log.contains("MERCURY_SERVE_EXITED") {
        let last = log.lines().rev().find(|l| !l.trim().is_empty() && !l.contains("MERCURY_SERVE_EXITED")).unwrap_or(tr("no output"));
        return Err(crate::tr_format!("The remote agent exited before announcing its port: {last}", "远程智能体在报告端口前已退出：{last}", "遠端代理程式在回報連接埠前已結束：{last}"));
    }
    if now > deadline { return Err(tr("Timed out waiting for the remote agent to announce its port (120s).").into()); }
    Ok(None)
}

fn check_pid(pid: &str) -> Result<(), String> {
    if !pid.parse::<i32>().is_ok_and(|value| value > 1 && value.to_string() == pid) {
        return Err(tr("The remote agent did not start.").into());
    }
    Ok(())
}

/// The final arguments of our isolated serve identify both the store and
/// this particular launch. If the remote host cannot confirm them, leave
/// the process alone. Only the per-launch files are ours to remove.
fn cleanup_command(files: &str, pid: Option<&str>) -> String {
    let nonce = files.rsplit('/').next().unwrap_or_default();
    let stop = match pid.filter(|pid| check_pid(pid).is_ok()) {
        Some(pid) => format!(
            "case \"$(ps -ww -p {pid} -o command= 2>/dev/null)\" in \
             *\" --ssh-session-token-file {files}.token --ssh-owner-nonce {nonce}\") kill {pid} 2>/dev/null ;; esac; "
        ),
        None => String::new(),
    };
    format!("{stop}rm -f \"{files}.token\" \"{files}.log\" \"{files}.pid\"; true")
}

/// The detached launch on the far side. Split out so the profile flag and its
/// quoting can be tested without an sshd.
fn serve_command(agent: &str, profile: &str, dir: &str, nonce: &str) -> String {
    format!("cd \"$HOME\" || exit 1; nohup env HERMES_DESKTOP=1 {agent} {profile}serve --isolated --host 127.0.0.1 --port 0 \
        --ssh-session-token-file \"{dir}/{nonce}.token\" --ssh-owner-nonce {nonce} </dev/null >> \"{dir}/{nonce}.log\" 2>&1 & echo $! > \"{dir}/{nonce}.pid\"; cat \"{dir}/{nonce}.pid\"")
}

/// Start the remote serve and the local forward. Blocking: run off the UI thread.
pub(super) fn connect(root: &Path, ssh: Ssh) -> Result<Tunnel, String> {
    let oid = ownership_id(root)?;
    let nonce = hex(8);
    let token = hex(32);
    let dir = format!("$HOME/.hermes/desktop-ssh/{oid}");
    let agent = agent_command(&ssh);
    let profile = profile_flag(&ssh.profile)?;
    // From the first remote write on, giving up removes what was left there, even if the launch
    // or its PID reply fails.
    let guard = Guard { remote_pid: Mutex::new(None), files: format!("{dir}/{nonce}"), ssh: ssh.clone(), forward: Mutex::new(None) };
    // 1. The token file: owner-only, written from stdin so the secret is never in argv.
    run(&ssh, &format!("umask 077 && mkdir -p \"{dir}\" && cat > \"{dir}/{nonce}.token\""), Some(&token))?;
    // 2. The serve, detached, logging its ready line.
    // `cd` stands alone: in `cd && nohup … &` a subshell would hold the session open until the serve
    // exits, and `$!` would be that subshell.
    let spawn = serve_command(&agent, &profile, &dir, &nonce);
    let remote_pid = run(&ssh, &spawn, None)?.trim().to_owned();
    check_pid(&remote_pid)?;
    // From here on, giving up also stops what was started.
    if let Ok(mut pid) = guard.remote_pid.lock() { *pid = Some(remote_pid.clone()); }
    // 3. Wait for the port announcement.
    let deadline = Instant::now() + Duration::from_secs(120);
    let remote_port = loop {
        let log = run(&ssh, &format!("cat \"{dir}/{nonce}.log\" 2>/dev/null; kill -0 {remote_pid} 2>/dev/null || echo MERCURY_SERVE_EXITED"), None)?;
        if let Some(port) = startup_port(&log, Instant::now(), deadline)? { break port; }
        std::thread::sleep(Duration::from_millis(700));
    };
    // 4. A free local port and the forward.
    let local = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map_err(|e| e.to_string())?.port();
    let mut forward = base(&ssh)?;
    forward.args(["-N", "-o", "ExitOnForwardFailure=yes", "-L", &format!("127.0.0.1:{local}:127.0.0.1:{remote_port}"), "--", &target(&ssh)])
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let child = forward.spawn().map_err(|_| tr("Could not start the SSH port forward.").to_owned())?;
    if let Ok(mut slot) = guard.forward.lock() { *slot = Some(child); }
    let deadline = Instant::now() + Duration::from_secs(15);
    while std::net::TcpStream::connect(("127.0.0.1", local)).is_err() {
        if Instant::now() > deadline { return Err(tr("The SSH port forward did not come up.").into()); }
        std::thread::sleep(Duration::from_millis(200));
    }
    let host = ssh.host.clone();
    Ok(Tunnel { url: format!("http://127.0.0.1:{local}"), token, host, _guard: Arc::new(guard) })
}

impl std::fmt::Debug for Tunnel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("Tunnel([redacted])") }
}
impl Tunnel {
    pub(super) fn matches(&self, ssh: &Ssh) -> bool {
        &self._guard.ssh == ssh
    }

    /// Close the forward and stop the serve we started (only that pid).
    pub fn close(self) { drop(self) }

    /// A tunnel-shaped stand-in carrying the URL and owning SSH configuration a live tunnel
    /// would, for tests that only ask which row owns it. It owns nothing remote.
    #[cfg(test)]
    pub(super) fn fixture(url: &str, ssh: Ssh) -> Self {
        Self {
            url: url.to_owned(),
            token: String::new(),
            host: ssh.host.clone(),
            _guard: Arc::new(Guard {
                remote_pid: Mutex::new(None),
                files: String::new(),
                ssh,
                forward: Mutex::new(None),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;

    #[cfg(unix)]
    #[test]
    fn a_path_with_an_apostrophe_stays_one_unchanged_shell_word() {
        let path = "/opt/O'Brien tools/mercury";
        let word = quoted(path);
        let echoed = std::process::Command::new("sh").arg("-c").arg(format!("printf %s {word}")).output().unwrap();
        assert_eq!(String::from_utf8(echoed.stdout).unwrap(), path);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_last_tunnel_handle_closes_its_local_forward() {
        use std::{io::Read, os::{fd::OwnedFd, unix::net::UnixStream}};

        let tunnel = Tunnel::fixture("http://127.0.0.1:3012", Ssh::default());
        // A concurrent fork can briefly inherit a pipe reader before exec. Check
        // the forward's echo and EOF instead of racing it with a second write.
        let (mut stream, peer) = UnixStream::pair().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let child = Command::new("cat")
            .stdin(OwnedFd::from(peer.try_clone().unwrap()))
            .stdout(OwnedFd::from(peer))
            .spawn().unwrap();
        *tunnel._guard.forward.lock().unwrap() = Some(child);
        let second = tunnel.clone();
        tunnel.close();
        stream.write_all(b"active").unwrap();
        let mut echo = [0; 6];
        stream.read_exact(&mut echo).unwrap();
        assert_eq!(&echo, b"active");
        second.close();
        assert_eq!(stream.read(&mut echo).unwrap(), 0);
    }

    /// Keeps the test's host key out of the user's own known_hosts.
    pub(super) static KNOWN_HOSTS: OnceLock<std::path::PathBuf> = OnceLock::new();

    /// A real OpenSSH server for this user only, on a loopback port, with its own keys and home.
    #[cfg(unix)]
    #[tokio::test]
    async fn connects_through_a_real_ssh_server_and_cleans_up_after_itself() {
        use std::{fs, net::TcpListener, os::unix::fs::PermissionsExt};
        use tokio::io::AsyncReadExt;
        let sshd = Path::new("/usr/sbin/sshd");
        if !sshd.is_file() { eprintln!("skipped: no sshd"); return; }
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().canonicalize().unwrap().join(name);
        for name in ["host", "user"] {
            assert!(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(at(name)).status().unwrap().success());
        }
        fs::copy(at("user.pub"), at("authorized")).unwrap();
        fs::create_dir(at("home")).unwrap();
        // Stands in for `hermes serve`: announces a port this test listens on, and stays up.
        let remote = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        fs::write(at("custom agent"), format!("#!/bin/sh\necho \"$@\" > \"$HOME/args\"\necho HERMES_BACKEND_READY port={}\nwhile :; do sleep 1; done\n", remote.local_addr().unwrap().port())).unwrap();
        fs::set_permissions(at("custom agent"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(at("command"), format!("#!/bin/sh\nexport HOME='{}'\nexec /bin/sh -c \"$SSH_ORIGINAL_COMMAND\"\n", at("home").display())).unwrap();
        fs::set_permissions(at("command"), fs::Permissions::from_mode(0o755)).unwrap();
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        fs::write(at("config"), format!("ListenAddress 127.0.0.1:{port}\nHostKey {}\nAuthorizedKeysFile {}\nPidFile none\nStrictModes no\nUsePAM no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nForceCommand {}\n",
            at("host").display(), at("authorized").display(), at("command").display())).unwrap();
        struct Server(Child);
        impl Drop for Server { fn drop(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); } }
        let server = Command::new(sshd).args(["-D", "-e", "-f"]).arg(at("config")).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let mut server = Server(server);
        let started = Instant::now();
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            if server.0.try_wait().unwrap().is_some() || started.elapsed() > Duration::from_secs(10) {
                eprintln!("skipped: sshd does not run here without privileges");
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        KNOWN_HOSTS.set(at("known_hosts")).unwrap();
        let user = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout).unwrap().trim().to_owned();
        let ssh: Ssh = serde_json::from_value(serde_json::json!({
            "host": "127.0.0.1", "user": user, "port": port.to_string(), "key": at("user"),
            "hermes_path": at("custom agent")
        })).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let (root, settings) = (dir.path().to_owned(), ssh.clone());
        std::thread::spawn(move || { let _ = send.send(connect(&root, settings)); });
        let tunnel = receive.recv_timeout(Duration::from_secs(30))
            .expect("starting the remote server must not wait for it to exit").unwrap();
        // Bytes sent to the local end arrive at the "remote" server.
        let local = tunnel.url.rsplit(':').next().unwrap().parse::<u16>().unwrap();
        let mut sent = std::net::TcpStream::connect(("127.0.0.1", local)).unwrap();
        sent.write_all(b"hello").unwrap();
        let mut got = [0; 5];
        // Connecting probed the forward first, which arrives as an empty connection.
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (mut stream, _) = remote.accept().await.unwrap();
                if stream.read_exact(&mut got).await.is_ok() { break; }
            }
        }).await.expect("SSH did not forward the test payload within 10 seconds");
        assert_eq!(&got, b"hello");
        let folder = at("home").join(".hermes/desktop-ssh").join(ownership_id(dir.path()).unwrap());
        let files = || fs::read_dir(&folder).unwrap().flatten().collect::<Vec<_>>();
        let token = files().into_iter().find(|f| f.path().extension().is_some_and(|e| e == "token")).unwrap();
        assert_eq!(token.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(token.path()).unwrap(), tunnel.token);
        let args = fs::read_to_string(at("home").join("args")).unwrap();
        assert!(args.contains("serve --isolated") && !args.contains(&tunnel.token), "the secret stays out of argv");
        let pid = tunnel._guard.remote_pid.lock().unwrap().clone().unwrap();
        tunnel.close();
        assert!(files().is_empty(), "the token and log are removed");
        let gone = (0..40).any(|_| { std::thread::sleep(Duration::from_millis(50)); !Command::new("kill").args(["-0", &pid]).stderr(Stdio::null()).status().unwrap().success() });
        assert!(gone, "the remote server is stopped");
        // A wrong key is reported as such.
        assert!(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(at("other")).status().unwrap().success());
        let refused = connect(dir.path(), Ssh { key: at("other").display().to_string(), ..ssh }).unwrap_err();
        assert!(refused.contains("refused this key"), "{refused}");
    }

    #[test]
    fn the_launch_names_a_profile_only_when_one_is_chosen() {
        assert!(serve_command("agent", "", "$D", &hex(16)).contains("agent serve --isolated"));
        assert!(serve_command("agent", "-p 'work' ", "$D", &hex(16)).contains("agent -p 'work' serve --isolated"));
        for name in ["work", "work-2", "a_b", "2team", "default"] {
            assert_eq!(profile_flag(name).unwrap(), format!("-p '{name}' "));
        }
        assert!(profile_flag(&"a".repeat(64)).is_ok());
        assert!(profile_flag(&"a".repeat(65)).is_err());
        assert_eq!(profile_flag("").unwrap(), "");
        assert_eq!(profile_flag("  ").unwrap(), "");
        assert_eq!(profile_flag(" WoRK ").unwrap(), "-p 'work' ");
        for name in ["-rf", "_work", "work/other", "a b", "..", ".", "team.eu", "hermes", "Test", "tmp", "root", "sudo"] {
            assert!(profile_flag(name).is_err(), "{name}");
        }
        let hostile = format!("-p {} ", quoted("work; echo hi"));
        assert!(serve_command("agent", &hostile, "$D", &hex(16)).contains("-p 'work; echo hi' serve"), "a shell metacharacter stays inside the quoted argument");
    }

    #[test]
    fn concurrent_tunnels_share_one_ownership_id_only_in_the_same_store() {
        let store = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let ids = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..4).map(|_| scope.spawn(|| ownership_id(store.path()).unwrap())).collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect::<Vec<_>>()
        });
        assert!(ids.iter().all(|id| id == &ids[0]));
        assert_ne!(ids[0], ownership_id(other.path()).unwrap());
        for bad in ["f".repeat(31), "g".repeat(32), "f".repeat(33)] {
            std::fs::write(store.path().join("ssh-ownership-id"), &bad).unwrap();
            let repaired = ownership_id(store.path()).unwrap();
            assert_eq!(repaired.len(), 32);
            assert_ne!(repaired, bad);
        }
        assert!(ownership_id(&store.path().join("missing")).is_err());
    }

    #[test]
    fn a_lost_launch_reply_only_accepts_canonical_process_ids() {
        for invalid in ["", "-2", "0", "1", "01", "+23", "99999999999999999999", "3 4"] {
            assert!(check_pid(invalid).is_err());
            assert!(!cleanup_command("store/nonce", Some(invalid)).contains("kill "));
        }
        assert!(!cleanup_command("store/nonce", None).contains("kill "));
        assert!(cleanup_command("store/nonce", Some("2")).contains("kill 2 "));
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_checks_both_ownership_arguments_before_stopping_a_process() {
        use std::fs;
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap().join("remote home");
        fs::create_dir_all(home.join("one")).unwrap();
        fs::create_dir_all(home.join("two")).unwrap();
        let files = "$HOME/one/topic";
        struct Fixture(Child);
        impl Drop for Fixture {
            fn drop(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); }
        }
        let service = |store: &str, nonce: &str| {
            Fixture(Command::new("sh")
                .args(["-c", "read -r finish", "fixture", "--ssh-session-token-file"])
                .arg(home.join(store).join("topic.token"))
                .args(["--ssh-owner-nonce", nonce])
                .stdin(Stdio::piped()).spawn().unwrap())
        };
        let cleanup = |child: &Child| {
            let command = cleanup_command(files, Some(&child.id().to_string()));
            assert!(Command::new("sh").arg("-c").arg(command).env("HOME", &home).status().unwrap().success());
        };
        let mut independent = service("two", "topic");
        let mut different = service("one", "newer");
        let mut ours = service("one", "topic");
        for file in ["one/topic.token", "one/topic.pid", "one/topic.log", "two/topic.token"] {
            fs::write(home.join(file), "fixture").unwrap();
        }
        // A stale reply can contain a pid now used by another service.
        cleanup(&independent.0);
        cleanup(&different.0);
        cleanup(&ours.0);
        let deadline = Instant::now() + Duration::from_secs(2);
        while ours.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the owned process should have stopped");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(independent.0.try_wait().unwrap().is_none());
        assert!(different.0.try_wait().unwrap().is_none());
        assert_eq!(fs::read_dir(home.join("one")).unwrap().count(), 0);
        assert!(home.join("two/topic.token").is_file());
    }

    #[test]
    fn reads_the_ready_port_and_rejects_bad_hosts() {
        check_pid("123").unwrap();
        assert!(check_pid("").is_err());
        assert!(check_pid("123x").is_err());
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        assert_eq!(startup_port("starting\nHERMES_BACKEND_READY port=48211\n", later, now).unwrap(), Some(48211));
        assert_eq!(startup_port("starting", now, later).unwrap(), None);
        assert_eq!(startup_port("starting", now, now).unwrap(), None);
        assert!(startup_port("starting", later, now).unwrap_err().contains("Timed out"));
        let failed = startup_port("starting\nport unavailable\n \nMERCURY_SERVE_EXITED", now, later).unwrap_err();
        assert!(failed.ends_with("port unavailable"));
        assert_eq!(ready_port("x HERMES_DASHBOARD_READY port=9119"), Some(9119));
        assert_eq!(ready_port("XHERMES_BACKEND_READY port=1"), None, "the marker must stand alone");
        assert_eq!(ready_port("HERMES_BACKEND_READY port=0"), None);
        assert!(base(&Ssh { host: "-oProxyCommand=x".into(), ..Default::default() }).is_err());
        assert_eq!(hex(16).len(), 32);
    }
}
