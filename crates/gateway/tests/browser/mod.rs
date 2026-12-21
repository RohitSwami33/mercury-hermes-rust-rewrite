//! Run the shipped workspace in an isolated headless browser against a loopback fixture.
use axum::{
    Router,
    http::header,
    response::Html,
    routing::{get, post},
};
use std::{process::Stdio, time::Duration};

const DRIVER: &str = r#"
(async () => {
  const pause = () => new Promise(resolve => setTimeout(resolve, 25));
  const wait = async (name, ready) => {
    for (let i = 0; i < 500; ++i) { if (ready()) return; await pause(); }
    throw Error(name);
  };
  __CHECKS__
  return 'ok';
})().catch(String).then(body => fetch(base + 'result', {method:'POST',body}));
"#;

pub async fn run(prefix: &str, routes: Router, checks: &str) {
    let (report, mut results) = tokio::sync::mpsc::channel(1);
    let routes = routes.route(
        "/result",
        post(move |body: String| async move {
            let _ = report.send(body).await;
        }),
    );
    let page = include_str!("../../src/auth/workspace.html")
        .replace("__NONCE__", "dGVzdA==")
        .replace(
            "</script>",
            &format!(
                r#"</script><script nonce="dGVzdA==">{}</script>"#,
                DRIVER.replace("__CHECKS__", checks)
            ),
        );
    let policy = "default-src 'none'; connect-src 'self'; style-src 'nonce-dGVzdA=='; script-src 'nonce-dGVzdA=='; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";
    let app = if prefix.is_empty() {
        routes
    } else {
        Router::new().nest(prefix, routes)
    }
    .route(
        &format!("{prefix}/"),
        get(move || async move { ([(header::CONTENT_SECURITY_POLICY, policy)], Html(page)) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}{prefix}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let profile = tempfile::tempdir().unwrap();
    let mut command =
        tokio::process::Command::new(std::env::var_os("MERCURY_TEST_CHROME").unwrap());
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    let mut browser = command
        .args([
            "--headless",
            "--no-first-run",
            "--disable-extensions",
            "--disable-background-networking",
        ])
        .arg(format!("--user-data-dir={}", profile.path().display()))
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(40), results.recv()).await;
    let _ = browser.kill().await;
    server.abort();
    assert_eq!(result.unwrap().unwrap(), "ok", "mount {prefix}");
}
