//! Shared local speech recognition for desktop capture and gateway voice notes.
//! Only pinned model files ever go over the network; inference takes PCM in memory.
use anyhow::{Context, Result, ensure};
use mercury_native_speech::Recognizer;
pub use mercury_native_speech::{speech_separator, wake_command};
use ring::digest::{Context as Hasher, SHA256};
use std::{
    fmt,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

struct Asset {
    name: &'static str,
    bytes: u64,
    sha256: &'static str,
    url: &'static str,
}
const ASSETS: &[Asset] = &[
    Asset {
        name: "config.json",
        url: concat!(
            "https://huggingface.co/openai/whisper-base/resolve/e37978b90ca9030d5170a5c07aadb050351a65bb",
            "/config.json"
        ),
        bytes: 1983,
        sha256: "a153c53883a6799b6f056b4a8d1a515c9926d03994682ba88a7616618d7da0c1",
    },
    Asset {
        name: "tokenizer.json",
        url: concat!(
            "https://huggingface.co/openai/whisper-base/resolve/e37978b90ca9030d5170a5c07aadb050351a65bb",
            "/tokenizer.json"
        ),
        bytes: 2480466,
        sha256: "27fc476bfe7f17299480be2273fc0608e4d5a99aba2ab5dec5374b4482d1a566",
    },
    Asset {
        name: "model.gguf",
        url: "https://huggingface.co/oxide-lab/whisper-base-GGUF/resolve/f4721d8552658ff921f4a572eb19f7fa5739e4cc/whisper-base-q8_0.gguf",
        bytes: 78_067_328,
        sha256: "7073e51db7ab02b38cc4fceeac39adc2d7a19beb98badf66aa708f4f0ac71aa9",
    },
];

/// Each desktop or gateway speech service loads the recognizer once, on demand.
#[derive(Clone, Default)]
pub struct Speech(Arc<Mutex<Option<Recognizer>>>);

/// The local model could not be prepared or loaded.
#[derive(Debug)]
pub struct ModelUnavailable;

impl fmt::Display for ModelUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("The local speech model is unavailable")
    }
}

impl Speech {
    /// Recognize speech, fetching the pinned model first when it is missing or damaged.
    pub async fn transcribe(
        &self,
        data: PathBuf,
        samples: Vec<i16>,
        locale: String,
        cancelled: CancellationToken,
    ) -> Result<String> {
        self.recognize(data, samples, locale, cancelled, true).await
    }

    /// Recognize speech with the model already on this computer. A missing or damaged file is
    /// an error: nothing is downloaded, created or repaired.
    pub async fn transcribe_installed(
        &self,
        data: PathBuf,
        samples: Vec<i16>,
        locale: String,
        cancelled: CancellationToken,
    ) -> Result<String> {
        self.recognize(data, samples, locale, cancelled, false).await
    }

    async fn recognize(
        &self,
        data: PathBuf,
        samples: Vec<i16>,
        locale: String,
        cancelled: CancellationToken,
        fetch: bool,
    ) -> Result<String> {
        if samples.is_empty() || cancelled.is_cancelled() {
            return Ok(String::new());
        }
        let cache = self.0.clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let mut recognizer = cache
                .lock()
                .map_err(|_| anyhow::anyhow!("Speech worker stopped"))?;
            if cancelled.is_cancelled() {
                return Ok(String::new());
            }
            if recognizer.is_none() {
                let dir = if fetch {
                    runtime.block_on(prepare_model(&data, &cancelled))
                } else {
                    installed_model(&model_dir(&data), &cancelled)
                }
                .context(ModelUnavailable)?;
                if cancelled.is_cancelled() {
                    return Ok(String::new());
                }
                *recognizer = Some(Recognizer::load(&dir).context(ModelUnavailable)?);
            }
            recognizer
                .as_mut()
                .expect("speech model initialized")
                .transcribe(&samples, &locale, || cancelled.is_cancelled())
        })
        .await?
    }
}

fn model_dir(data: &Path) -> PathBuf {
    std::env::var_os("MERCURY_NATIVE_VOICE_MODEL")
        .map(PathBuf::from)
        .unwrap_or_else(|| data.join("speech-models").join("whisper-base-q8"))
}

/// Cheap check for the first-use banner. Actual loads verify every checksum.
pub fn installed(data: &Path) -> bool {
    assets_installed(&model_dir(data))
}

fn assets_installed(dir: &Path) -> bool {
    ASSETS.iter().all(|asset| {
        fs::metadata(dir.join(asset.name))
            .is_ok_and(|meta| meta.is_file() && meta.len() == asset.bytes)
    })
}

/// The model directory, when every pinned file in it is present and intact.
fn installed_model(dir: &Path, cancelled: &CancellationToken) -> Result<PathBuf> {
    for asset in ASSETS {
        ensure!(
            valid(&dir.join(asset.name), asset, cancelled)?,
            "Invalid or missing {} in {}",
            asset.name,
            dir.display()
        );
    }
    Ok(dir.to_owned())
}

async fn prepare_model(data: &Path, cancelled: &CancellationToken) -> Result<PathBuf> {
    let dir = model_dir(data);
    let overridden = std::env::var_os("MERCURY_NATIVE_VOICE_MODEL").is_some();
    if overridden {
        return installed_model(&dir, cancelled);
    }
    fs::create_dir_all(&dir)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(".model.lock"))?;
    while !model_lock_acquired(fs2::FileExt::try_lock_exclusive(&lock))? {
        tokio::select! {
            _ = cancelled.cancelled() => anyhow::bail!("Speech setup cancelled"),
            _ = tokio::time::sleep(Duration::from_millis(150)) => {}
        }
    }
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(600))
        .https_only(true)
        .build()?;
    prepare_model_assets(&dir, ASSETS, cancelled, async |asset, path| {
        download(&client, asset.url, asset, path, cancelled).await
    })
    .await?;
    Ok(dir)
}

async fn prepare_model_assets(
    dir: &Path,
    assets: &[Asset],
    cancelled: &CancellationToken,
    mut fetch: impl AsyncFnMut(&Asset, &Path) -> Result<()>,
) -> Result<()> {
    for asset in assets {
        let path = dir.join(asset.name);
        if !valid(&path, asset, cancelled)? {
            fetch(asset, &path).await.with_context(|| {
                format!(
                    "Could not download {} for local speech recognition",
                    asset.name
                )
            })?;
        }
    }
    Ok(())
}

fn model_lock_acquired(result: std::io::Result<()>) -> Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Ok(false)
        }
        Err(error) => Err(error).context("Could not lock the local speech model"),
    }
}

fn matches_hash(hash: Hasher, wanted: &str) -> bool {
    let actual: String = hash
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    actual == wanted
}

fn valid(path: &Path, asset: &Asset, cancelled: &CancellationToken) -> Result<bool> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if file.metadata()?.len() != asset.bytes {
        return Ok(false);
    }
    let mut digest = Hasher::new(&SHA256);
    let mut buf = [0; 65_536];
    loop {
        ensure!(!cancelled.is_cancelled(), "Speech setup cancelled");
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        digest.update(&buf[..read]);
    }
    Ok(matches_hash(digest, asset.sha256))
}

async fn download(
    client: &reqwest::Client,
    url: &str,
    asset: &Asset,
    path: &Path,
    cancelled: &CancellationToken,
) -> Result<()> {
    let request = client.get(url).send();
    let response = tokio::select! {
        _ = cancelled.cancelled() => anyhow::bail!("Speech setup cancelled"),
        response = request => response?.error_for_status()?,
    };
    store_download(response, asset, path, cancelled).await
}

async fn store_download(
    mut response: reqwest::Response,
    asset: &Asset,
    path: &Path,
    cancelled: &CancellationToken,
) -> Result<()> {
    let mut staged =
        tempfile::NamedTempFile::new_in(path.parent().context("Missing model directory")?)?;
    let mut digest = Hasher::new(&SHA256);
    let mut bytes = 0u64;
    loop {
        let next = tokio::select! {
            _ = cancelled.cancelled() => anyhow::bail!("Speech setup cancelled"),
            chunk = response.chunk() => chunk?,
        };
        let Some(chunk) = next else { break };
        bytes += u64::try_from(chunk.len())?;
        ensure!(
            bytes <= asset.bytes,
            "Speech model file exceeds its expected size"
        );
        digest.update(&chunk);
        staged.write_all(&chunk)?;
    }
    ensure!(
        bytes == asset.bytes && matches_hash(digest, asset.sha256),
        "Speech model checksum mismatch"
    );
    ensure!(!cancelled.is_cancelled(), "Speech setup cancelled");
    staged.as_file().sync_all()?;
    staged.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const FIXTURE: Asset = Asset {
        name: "model",
        url: "",
        bytes: 3,
        sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
    };

    /// A same-size model that fails its checksum passes the cheap `installed` check. The
    /// installed-only path refuses it and a missing model alike, and leaves both as it found
    /// them: nothing is created, replaced or fetched.
    #[tokio::test]
    async fn installed_only_recognition_refuses_a_damaged_or_missing_model_without_touching_it() {
        if std::env::var_os("MERCURY_NATIVE_VOICE_MODEL").is_some() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let dir = model_dir(home.path());
        fs::create_dir_all(&dir).unwrap();
        for asset in ASSETS {
            File::create(dir.join(asset.name)).unwrap().set_len(asset.bytes).unwrap();
        }
        assert!(installed(home.path()));
        let listing = |dir: &Path| {
            let mut names: Vec<_> = fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name()).collect();
            names.sort();
            names
        };
        let before = listing(&dir);
        let speech = Speech::default();
        let live = CancellationToken::new();
        let error = speech
            .transcribe_installed(home.path().to_owned(), vec![1, 2], String::new(), live.clone())
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<ModelUnavailable>().is_some(), "{error:#}");
        assert!(format!("{error:#}").contains("Invalid or missing config.json"), "{error:#}");
        assert_eq!(listing(&dir), before, "no lock, download or replacement appeared");
        assert!(speech.0.lock().unwrap().is_none());

        // The model is removed during a take: still no preview and no download.
        fs::remove_dir_all(&dir).unwrap();
        assert!(!installed(home.path()));
        let error = speech
            .transcribe_installed(home.path().to_owned(), vec![1, 2], String::new(), live)
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<ModelUnavailable>().is_some(), "{error:#}");
        assert!(!dir.exists(), "the model folder is not recreated");
    }

    #[test]
    fn installed_requires_every_asset_to_be_a_regular_file_of_the_pinned_size() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("assets");
        fs::create_dir_all(&dir).unwrap();
        assert!(!assets_installed(&dir));
        for asset in ASSETS {
            File::create(dir.join(asset.name))
                .unwrap()
                .set_len(asset.bytes)
                .unwrap();
        }
        assert!(assets_installed(&dir));
        let path = dir.join(ASSETS[0].name);
        fs::write(&path, b"partial").unwrap();
        assert!(!assets_installed(&dir));
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(!assets_installed(&dir));
    }

    #[tokio::test]
    async fn empty_and_cancelled_speech_never_need_a_model() {
        let home = tempfile::tempdir().unwrap();
        let speech = Speech::default();
        for samples in [vec![], vec![512; 500]] {
            let cancel = CancellationToken::new();
            if !samples.is_empty() {
                cancel.cancel();
            }
            let transcript = speech
                .transcribe(home.path().to_path_buf(), samples, "en".into(), cancel)
                .await
                .unwrap();
            assert_eq!(transcript, "");
        }
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn model_setup_errors_keep_their_kind_and_diagnostic() -> Result<()> {
        if std::env::var_os("MERCURY_NATIVE_VOICE_MODEL").is_some() {
            return Ok(());
        }
        let home = tempfile::tempdir()?;
        fs::write(home.path().join("speech-models"), b"blocked model directory")?;
        // Setup itself fails: no model directory is reported for one that cannot exist.
        assert!(prepare_model(home.path(), &CancellationToken::new()).await.is_err());
        let error = Speech::default()
            .transcribe(
                home.path().to_path_buf(),
                vec![512; 500],
                "en".into(),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(error.is::<ModelUnavailable>());
        assert_eq!(error.to_string(), "The local speech model is unavailable");
        assert!(error.chain().any(|cause| cause.is::<std::io::Error>()));
        Ok(())
    }

    #[tokio::test]
    async fn pinned_speech_model_transcribes_pcm_without_writing_a_recording() -> Result<()> {
        let Some(dir) = std::env::var_os("MERCURY_TEST_WHISPER_MODEL") else {
            return Ok(());
        };
        let home = tempfile::tempdir()?;
        let profile_model = home.path().join("speech-models").join("whisper-base-q8");
        let use_profile = std::env::var_os("MERCURY_NATIVE_VOICE_MODEL").is_none();
        let speech = if use_profile {
            assert_eq!(model_dir(home.path()), profile_model);
            assert!(!installed(home.path()));
            fs::create_dir_all(&profile_model)?;
            for asset in ASSETS {
                fs::copy(
                    Path::new(&dir).join(asset.name),
                    profile_model.join(asset.name),
                )?;
            }
            assert!(installed(home.path()));
            Speech::default()
        } else {
            let model = Recognizer::load(Path::new(&dir))?;
            Speech(Arc::new(Mutex::new(Some(model))))
        };
        let samples = include_bytes!("../../native-speech/tests/fixtures/1.pcm")
            .chunks_exact(2)
            .map(|sample| i16::from_le_bytes([sample[0], sample[1]]))
            .collect();
        let cancelled = CancellationToken::new();
        let _cancel_on_drop = cancelled.clone().drop_guard();
        let transcript = tokio::time::timeout(
            Duration::from_secs(60),
            speech.transcribe(home.path().to_path_buf(), samples, "en".into(), cancelled),
        )
        .await??;
        let command = wake_command("hey jerry", &transcript)
            .with_context(|| format!("expected the fixture wake phrase in {transcript:?}"))?;
        assert_eq!(
            command
                .trim_end_matches(|ch: char| !ch.is_alphanumeric())
                .to_ascii_lowercase(),
            "turn down the volume"
        );
        assert_eq!(fs::read_dir(home.path())?.count(), usize::from(use_profile));
        if use_profile {
            assert_eq!(fs::read_dir(profile_model)?.count(), ASSETS.len() + 1);
        }
        Ok(())
    }

    #[test]
    fn model_lock_retries_only_contention() {
        assert!(model_lock_acquired(Ok(())).unwrap());
        assert!(!model_lock_acquired(Err(fs2::lock_contended_error())).unwrap());
        assert!(model_lock_acquired(Err(std::io::Error::other("lock unavailable"))).is_err());
    }

    #[tokio::test]
    async fn model_preparation_fetches_only_unverified_assets() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(FIXTURE.name);
        let cancel = CancellationToken::new();
        for (bytes, expected_fetches) in [(b"abc", 0), (b"xyz", 1)] {
            fs::write(&path, bytes)?;
            let fetches = std::cell::Cell::new(0);
            prepare_model_assets(
                dir.path(),
                std::slice::from_ref(&FIXTURE),
                &cancel,
                async |_, target| {
                    fetches.set(fetches.get() + 1);
                    fs::write(target, b"abc")?;
                    Ok(())
                },
            )
            .await?;
            assert_eq!(fetches.get(), expected_fetches);
            assert_eq!(fs::read(&path)?, b"abc");
        }
        Ok(())
    }

    #[test]
    fn validation_distinguishes_missing_bad_cancelled_and_unreadable_assets() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join(FIXTURE.name);
        let cancel = CancellationToken::new();
        assert!(!valid(&dest, &FIXTURE, &cancel).unwrap());
        std::fs::write(&dest, b"ab").unwrap();
        assert!(!valid(&dest, &FIXTURE, &cancel).unwrap());
        std::fs::write(&dest, b"abc").unwrap();
        assert!(valid(&dest, &FIXTURE, &cancel).unwrap());
        cancel.cancel();
        assert!(valid(&dest, &FIXTURE, &cancel).is_err());

        let not_a_directory = dest.join("nested");
        #[cfg(unix)]
        assert!(valid(&not_a_directory, &FIXTURE, &CancellationToken::new()).is_err());
        #[cfg(not(unix))]
        let _ = not_a_directory;
    }

    #[tokio::test]
    async fn only_verified_complete_model_assets_are_published() {
        use axum::{Router, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/good", get(|| async { "abc" }))
                    .route("/wrong", get(|| async { "xyz" }))
                    .route("/oversize", get(|| async { "abcd" })),
            )
            .await
            .unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join(FIXTURE.name);
        let client = reqwest::Client::new();
        let cancel = CancellationToken::new();
        for endpoint in ["wrong", "oversize"] {
            assert!(
                download(
                    &client,
                    &format!("{base}/{endpoint}"),
                    &FIXTURE,
                    &target,
                    &cancel
                )
                .await
                .is_err()
            );
            assert!(!target.exists());
        }
        assert!(
            download(
                &client,
                &format!("{base}/missing"),
                &FIXTURE,
                &target,
                &cancel
            )
            .await
            .is_err()
        );
        assert!(!target.exists());
        assert!(
            download(&client, &format!("{base}/good"), &FIXTURE, &target, &cancel)
                .await
                .is_ok()
        );
        assert!(valid(&target, &FIXTURE, &cancel).unwrap());
        fs::write(&target, "xyz").unwrap();
        assert!(!valid(&target, &FIXTURE, &cancel).unwrap());
    }
}
