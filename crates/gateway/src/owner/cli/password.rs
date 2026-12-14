//! Configure the standalone published listener's password before its next start.
use super::super::discover;
use anyhow::{Context, Result, bail, ensure};
use super::existing_dir;
use serde_yaml::{Mapping, Value};
use std::{
    fs,
    io::{self, BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
};

const HELP: &str = "gateway password [--data-dir PATH] [--username NAME] --password-stdin";

pub(super) async fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let (mut root, mut username, mut stdin) = (None, None, false);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                root = Some(PathBuf::from(
                    args.next().context("--data-dir requires a path")?,
                ))
            }
            "--username" => username = Some(args.next().context("--username requires a name")?),
            "--password-stdin" => stdin = true,
            "--help" | "-h" => {
                let title = super::Language::detect().select(
                    "",
                    "通过重定向的标准输入设置登录密码。\n",
                    "透過重新導向的標準輸入設定登入密碼。\n",
                );
                println!("{title}{HELP}");
                return Ok(());
            }
            _ => bail!("Unknown password option. Usage: {HELP}"),
        }
    }
    ensure!(
        stdin && !io::stdin().is_terminal(),
        "Supply the password through redirected standard input using --password-stdin"
    );
    ensure!(
        !crate::auth::password_overridden(),
        "Deployment environment overrides the dashboard sign-in"
    );
    let password = read_password(io::stdin().lock())?;
    let root = match root {
        Some(root) => root,
        None => existing_dir()?,
    };
    // A mounted profile only accepts local tickets. It cannot publish a password.
    let home = root
        .canonicalize()
        .context("Select an existing gateway profile directory")?;
    if let Some(owner) = discover(&home).await? {
        ensure!(
            owner.is_native() && owner.mount.is_empty(),
            "Profile {} is served at {}. Select the standalone published listener's profile directory",
            home.display(),
            owner.api_base_url()
        );
        ensure!(
            owner.readiness().await?["password_environment_override"] == false,
            "The running owner has a dashboard sign-in override or could not verify its credential source"
        );
    }
    let hash = crate::auth::encode_password(&password)?;
    save(&home, username.as_deref(), &hash)?;
    println!(
        "Saved published sign-in for {}. Restart the standalone listener for that profile.",
        home.display()
    );
    Ok(())
}

fn read_password(input: impl BufRead) -> Result<String> {
    let mut line = Vec::new();
    input.take(1027).read_until(b'\n', &mut line)?;
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    ensure!(
        (1..=1024).contains(&line.len()),
        "Supply a password of 1 to 1024 UTF-8 bytes"
    );
    String::from_utf8(line).map_err(|_| anyhow::anyhow!("The password must be UTF-8"))
}

fn section<'a>(parent: &'a mut Value, key: &str) -> Result<&'a mut Value> {
    if parent.is_null() {
        *parent = Value::Mapping(Mapping::new());
    }
    let map = parent
        .as_mapping_mut()
        .context("Dashboard configuration must contain mappings")?;
    Ok(map.entry(Value::from(key)).or_insert(Value::Null))
}

fn config_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.file_type().is_file(),
                "Dashboard config must be a regular file"
            );
            Ok(Some(
                fs::read(path).context("Could not read dashboard config")?,
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("Could not inspect dashboard config"),
    }
}

fn save(home: &Path, username: Option<&str>, hash: &str) -> Result<()> {
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join("dashboard-password.lock"))?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let path = home.join("config.yaml");
    let before = config_bytes(&path)?;
    let mut config: Value = serde_yaml::from_slice(before.as_deref().unwrap_or_default())
        .map_err(|_| anyhow::anyhow!("Could not parse dashboard config"))?;
    let auth = section(section(&mut config, "dashboard")?, "basic_auth")?;
    let user = username
        .or_else(|| auth.get("username").and_then(Value::as_str))
        .map(str::trim)
        .filter(|name| !name.is_empty() && name.len() <= 512 && !name.chars().any(char::is_control))
        .context("Supply --username for the published sign-in")?
        .to_owned();
    *section(auth, "username")? = Value::String(user);
    *section(auth, "password_hash")? = Value::from(hash);
    auth.as_mapping_mut().unwrap().remove("password");
    let mut file = tempfile::NamedTempFile::new_in(home)?;
    serde_yaml::to_writer(&mut file, &config).context("Could not encode dashboard config")?;
    file.flush()?;
    file.as_file().sync_all()?;
    ensure!(
        config_bytes(&path)? == before,
        "Dashboard config changed while the password was being saved"
    );
    file.persist(path)
        .context("Could not publish dashboard config")?;
    Ok(())
}
