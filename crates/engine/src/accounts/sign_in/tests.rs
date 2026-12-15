use super::*;
use std::sync::OnceLock;
use std::time::Duration;

/// The provider id these fixtures sign in; it is not in the catalog, so `start_spec` takes the
/// login directly and the outcome is judged from the login directory alone.
const PROVIDER: &str = "test-cli";

fn exe() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| std::env::current_exe().unwrap().to_string_lossy().into_owned())
}

fn login() -> Login {
    static LOGIN: OnceLock<Login> = OnceLock::new();
    *LOGIN.get_or_init(|| Login {
        program: exe(),
        args: &["--nocapture", "--exact", "accounts::sign_in::tests::fake_cli"],
        dir_env: Some("MERCURY_TEST_DIR"),
        credential: "creds.json",
    })
}

/// This test binary, re-executed as the provider's CLI: `mode` in the login directory (its working
/// directory) scripts it, so a fixture runs a real child process with no shell and no extra tool.
#[test]
fn fake_cli() {
    let Ok(mode) = std::fs::read_to_string("mode") else { return };
    match mode.trim() {
        "url" => println!("Open https://example.com/device?code=ABCD to sign in"),
        "code" => {
            println!("Enter the code:");
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            println!("received:{}", line.trim());
            save();
        }
        "fail" => {
            eprintln!("the CLI refused");
            std::process::exit(3)
        }
        "confirm" => {
            save();
            println!("saved");
        }
        "nothing" => println!("done, nothing saved"),
        "secret" => {
            println!("token sk-abcdefghijklmnopqrstuvwxyz012345");
            println!("manifest=[{}]", std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
            println!("path={}", std::env::var_os("PATH").is_some());
            println!("home={}", home().display());
            println!("dirvar={}", std::env::var("MERCURY_TEST_DIR").unwrap_or_default());
        }
        "slow" => std::thread::sleep(Duration::from_secs(60)),
        other => panic!("unknown fake CLI mode {other}"),
    }
}
fn home() -> PathBuf { std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap() }

fn save() { std::fs::write(home().join("creds.json"), b"{}").unwrap() }

fn mode(root: &Path, mode: &str) {
    let dir = login_dir(root, PROVIDER);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mode"), mode).unwrap();
}

async fn start(root: &Path) -> SignIn { SignIn::start_spec(root, PROVIDER, login()).await.expect("the fake CLI starts") }

async fn next(sign_in: &mut SignIn) -> Step {
    tokio::time::timeout(Duration::from_secs(60), sign_in.next()).await.expect("the CLI answered")
}

async fn events(sign_in: &mut SignIn) -> Vec<Event> {
    let mut events = vec![];
    while let Step::Event(event) = next(sign_in).await { events.push(event); }
    events
}

async fn url(sign_in: &mut SignIn) -> Option<String> {
    while let Step::Event(event) = next(sign_in).await {
        if event.url.is_some() { return event.url; }
    }
    None
}

/// The end of an attempt, after every line it prints on the way.
async fn outcome(sign_in: &mut SignIn) -> Outcome {
    loop {
        if let Step::Exited(outcome) = next(sign_in).await { return outcome; }
    }
}

#[tokio::test]
async fn a_cli_that_is_not_installed_is_reported_as_missing() {
    let root = tempfile::tempdir().unwrap();
    let missing = Login { program: "mercury-no-such-cli", ..login() };
    assert!(matches!(SignIn::start_spec(root.path(), PROVIDER, missing).await, Err(Start::Missing)));
    // A provider without a declared login keeps its terminal flow instead.
    assert!(matches!(SignIn::start(root.path(), "qwen-oauth").await, Err(Start::Unsupported)));
}

#[tokio::test]
async fn a_printed_sign_in_page_is_surfaced_without_its_punctuation() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "url");
    let mut sign_in = start(root.path()).await;
    assert_eq!(url(&mut sign_in).await.as_deref(), Some("https://example.com/device?code=ABCD"));
    assert_eq!(outcome(&mut sign_in).await, Outcome::Unconfirmed, "a clean exit with no saved login is not a sign-in");
}
#[tokio::test]
async fn a_pasted_code_reaches_the_cli_and_a_saved_login_confirms_the_attempt() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "code");
    let mut sign_in = start(root.path()).await;
    while let Step::Event(event) = next(&mut sign_in).await {
        if event.line.contains("Enter the code") { break; }
    }
    sign_in.submit("ABCD-1234").await.unwrap();
    let seen = events(&mut sign_in).await;
    assert!(seen.iter().any(|event| event.line == "received:ABCD-1234"), "the CLI read the code: {seen:?}");
    assert!(login_dir(root.path(), PROVIDER).join("creds.json").is_file());
    assert!(matches!(outcome(&mut sign_in).await, Outcome::SignedIn(status) if status.logged_in));
}

#[tokio::test]
async fn an_empty_code_is_refused_before_it_reaches_the_cli() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "code");
    let mut sign_in = start(root.path()).await;
    assert!(sign_in.submit("   ").await.is_err());
    sign_in.submit("ABCD").await.unwrap();
}

#[tokio::test]
async fn a_cli_that_stops_reports_its_exit_code() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "fail");
    let mut sign_in = start(root.path()).await;
    assert_eq!(outcome(&mut sign_in).await, Outcome::Failed(Some(3)));
}

#[tokio::test]
async fn cancelling_stops_the_cli_and_ends_the_attempt() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "slow");
    let mut sign_in = start(root.path()).await;
    sign_in.cancel();
    assert_eq!(next(&mut sign_in).await, Step::Exited(Outcome::Cancelled));
}

#[tokio::test]
async fn a_retry_keeps_the_login_directory_and_what_it_holds() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "url");
    let mut first = start(root.path()).await;
    assert!(url(&mut first).await.is_some());
    let dir = first.dir().to_owned();
    std::fs::write(dir.join("half-written"), b"kept").unwrap();
    drop(first);
    mode(root.path(), "confirm");
    let mut second = start(root.path()).await;
    assert_eq!(second.dir(), dir, "a retry signs the same account in the same directory");
    assert_eq!(std::fs::read(dir.join("half-written")).unwrap(), b"kept");
    assert!(matches!(outcome(&mut second).await, Outcome::SignedIn(_)));
}
#[tokio::test]
async fn two_profiles_keep_separate_login_directories() {
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    assert_ne!(login_dir(first.path(), PROVIDER), login_dir(second.path(), PROVIDER));
    mode(first.path(), "confirm");
    let mut sign_in = start(first.path()).await;
    assert!(matches!(outcome(&mut sign_in).await, Outcome::SignedIn(_)));
    assert!(login_dir(first.path(), PROVIDER).join("creds.json").is_file());
    assert!(!login_dir(second.path(), PROVIDER).join("creds.json").exists(), "another profile's attempt wrote nothing");
}

#[tokio::test]
async fn the_cli_gets_no_secret_environment_and_its_output_is_redacted() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "secret");
    let mut sign_in = start(root.path()).await;
    let dir = sign_in.dir().to_owned();
    let seen = events(&mut sign_in).await;
    let text: Vec<&str> = seen.iter().map(|event| event.line.as_str()).collect();
    assert!(text.iter().any(|line| line.contains("[REDACTED]")), "{text:?}");
    assert!(text.iter().all(|line| !line.contains("abcdefghijklmnopqrstuvwxyz012345")), "a credential reached the app: {text:?}");
    assert!(text.contains(&"manifest=[]"), "a parent-only variable reached the CLI: {text:?}");
    assert!(text.contains(&"path=true"), "the CLI keeps the PATH it needs: {text:?}");
    let home = format!("home={}", dir.display());
    let dirvar = format!("dirvar={}", dir.display());
    assert!(text.contains(&home.as_str()), "{text:?}");
    assert!(text.contains(&dirvar.as_str()), "the provider's login directory is set: {text:?}");
}
#[tokio::test]
async fn a_line_is_bounded_and_blank_lines_are_dropped() {
    assert_eq!(event("  \t "), None);
    let long = event(&"x".repeat(LINE_LIMIT + 50)).unwrap();
    assert_eq!(long.line.chars().count(), LINE_LIMIT + 1);
    assert!(long.line.ends_with('…'));
    assert_eq!(event("plain line"), Some(Event { line: "plain line".into(), url: None }));
}

#[test]
fn a_sign_in_page_is_the_first_url_without_trailing_prose() {
    for (line, url) in [
        ("Open https://example.com/device?code=ABCD.", Some("https://example.com/device?code=ABCD")),
        ("visit http://127.0.0.1:1455/callback?code=1)", Some("http://127.0.0.1:1455/callback?code=1")),
        ("see <https://example.com/x>", Some("https://example.com/x")),
        ("no page here", None),
        ("https://", None),
    ] {
        assert_eq!(sign_in_url(line).as_deref(), url, "{line}");
    }
}
