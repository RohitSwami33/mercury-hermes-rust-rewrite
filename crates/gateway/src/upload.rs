//! Browser file staging for file.attach. The authenticated profile chooses the directory.
use super::{
    Attachment, Peer, RpcError, RpcResult, Shared,
    auth::Access,
    authority::{require_attachment_route, staged_cap_error},
    lock,
    peer_routes::initial_route_generation,
    required_string,
    rest::profile_matches,
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json,
    extract::{Multipart, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use reliquary_governance::MemberId;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};
use tempfile::NamedTempFile;
use uuid::Uuid;

pub(super) const MAX_BYTES: usize = 16 * 1024 * 1024;

impl Shared {
    pub(super) async fn attach_file(&self, params: &Value, peer: &Peer) -> RpcResult {
        let session = self.attached(params, peer).await?;
        let name = required_string(params, "name")?.to_owned();
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        let summary = lock(&session.summary).clone();
        let expected = params
            .get("expected_route_generation")
            .map(|v| {
                v.as_u64().filter(|n| *n > 0).ok_or_else(|| {
                    RpcError::invalid("expected_route_generation must be a positive integer")
                })
            })
            .transpose()?
            .unwrap_or_else(initial_route_generation);
        let mut view = lock(&session.view);
        require_attachment_route(&view, expected)?;
        self.member_session_publication(
            peer.member,
            &summary,
            &["view_session", "attach_files"],
            || {
                // Preview first: identify the attachment without writing its
                // blob, refuse over-cap staging, and only then capture. A
                // refused `file.attach` leaves no new blob behind.
                let source = match params.get("staged_upload").filter(|v| !v.is_null()) {
                    Some(descriptor) => Some(
                        if let Some(member) = peer.member {
                            resolve_scoped(&session.dir, member.member(), descriptor)
                        } else {
                            resolve_staged(self.library.root(), descriptor)
                        }
                        .map_err(|_| RpcError::invalid("Invalid or unavailable staged upload"))?,
                    ),
                    None => None,
                };
                // A staged upload is read exactly once: the preview and the
                // capture both derive from these in-memory bytes, so the
                // checked identity and the stored snapshot cannot diverge
                // if the source file changes between the two steps (the
                // `image.*` path variants do the same).
                let staged_data = match &source {
                    Some(source) => {
                        let opened =
                            fs::File::open(source).map_err(|e| RpcError::invalid(e.to_string()))?;
                        Some(
                            Attachment::read_validated(&name, opened)
                                .map_err(|e| RpcError::invalid(e.to_string()))?,
                        )
                    }
                    None => None,
                };
                let preview = match &staged_data {
                    Some(data) => Attachment::preview_bytes(name.clone(), data)
                        .map_err(|e| RpcError::invalid(e.to_string()))?,
                    None => Attachment::preview_data_url(
                        name.clone(),
                        required_string(params, "data_url")?,
                    )
                    .map_err(|e| RpcError::invalid(e.to_string()))?,
                };
                let preview_key = preview
                    .blob_path(&session.dir)
                    .to_string_lossy()
                    .into_owned();
                if let Some(error) =
                    staged_cap_error(&view.authority.staged, &preview_key, &preview)
                {
                    return Err(error);
                }
                let attachment = match &staged_data {
                    Some(data) => Attachment::capture_bytes(&session.dir, name.clone(), data)
                        .map_err(|e| RpcError::invalid(e.to_string()))?,
                    None => Attachment::capture_data_url(
                        &session.dir,
                        name.clone(),
                        required_string(params, "data_url")?,
                    )
                    .map_err(|e| RpcError::invalid(e.to_string()))?,
                };
                let path = attachment
                    .snapshot_path(&session.dir)
                    .map_err(|e| RpcError::invalid(e.to_string()))?;
                let key = path.to_string_lossy().into_owned();
                if attachment != preview
                    && let Some(error) = staged_cap_error(&view.authority.staged, &key, &attachment)
                {
                    return Err(error);
                }
                if view.authority.staged.get(&key) != Some(&attachment) {
                    let mut next = view.authority.clone();
                    next.staged.insert(key.clone(), attachment.clone());
                    next.persist(&session.writer, None)
                        .map_err(RpcError::internal)?;
                    view.authority = next;
                }
                Ok(
                    json!({"attached":true,"uploaded":true,"path":path,"name":attachment.name,
                "ref_text":format!("@file:{key}"),"attachment":attachment}),
                )
            },
        )
    }
}

#[derive(Deserialize)]
pub(super) struct UploadQuery {
    profile: Option<String>,
    session_id: Option<String>,
}

pub(super) async fn receive(
    access: Access,
    State(shared): State<Arc<Shared>>,
    Query(query): Query<UploadQuery>,
    mut multipart: Multipart,
) -> Response {
    let root = shared.library.root().to_owned();
    if !profile_matches(&shared, query.profile.as_deref(), false) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let scoped = if let Some(member) = access.member() {
        let Some(id) = query.session_id.as_deref() else {
            return StatusCode::FORBIDDEN.into_response();
        };
        let Ok(summary) = shared.library.session(id) else {
            return StatusCode::FORBIDDEN.into_response();
        };
        if shared
            .authorize_member_session(&member, &summary, &["view_session", "attach_files"])
            .is_err()
        {
            return StatusCode::FORBIDDEN.into_response();
        }
        Some((member, summary))
    } else {
        None
    };
    let operation = match shared.admit_operation() {
        Ok(operation) => operation,
        Err(error) => return super::auth::error(StatusCode::SERVICE_UNAVAILABLE, &error.message),
    };
    let mut upload = None;
    loop {
        let field = tokio::select! {
            _ = shared.shutdown.cancelled() => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            field = multipart.next_field() => field,
        };
        let field = match field {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(e) => return e.into_response(),
        };
        if field.name() != Some("file") || upload.is_some() {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let name = safe_filename(field.file_name().unwrap_or("attachment"));
        let bytes = tokio::select! {
            _ = shared.shutdown.cancelled() => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            bytes = field.bytes() => bytes,
        };
        let bytes = match bytes {
            Ok(b) if b.len() <= MAX_BYTES => b,
            Ok(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
            Err(e) => return e.into_response(),
        };
        upload = Some((name, bytes));
    }
    let Some((name, bytes)) = upload else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if let Some((member, summary)) = scoped {
        return match tokio::task::spawn_blocking(move || {
            let _operation = operation;
            shared.member_session_publication(
                Some(member),
                &summary,
                &["view_session", "attach_files"],
                || {
                    publish_scoped(&summary.directory, member.member(), &name, &bytes)
                        .map_err(super::RpcError::internal)
                },
            )
        })
        .await
        {
            Ok(Ok(reply)) => super::auth::protected(reply),
            Ok(Err(error)) if error.code == 4403 => StatusCode::FORBIDDEN.into_response(),
            _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
    }
    let publish = tokio::task::spawn_blocking(move || {
        let _operation = operation;
        publish(&root, &name, &bytes)
    });
    match publish.await {
        Ok(Ok(reply)) => Json(reply).into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not stage this attachment",
        )
            .into_response(),
    }
}

fn safe_filename(value: &str) -> String {
    let filename = value.rsplit(['/', '\\']).next().unwrap_or("");
    let clean = |s: &str| {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '-'
                }
            })
            .collect::<String>()
    };
    let path = Path::new(filename);
    let stem = clean(path.file_stem().and_then(|n| n.to_str()).unwrap_or(""));
    let stem = stem.trim_matches(['.', '-']);
    let stem = if stem.is_empty() { "attachment" } else { stem };
    let ext = clean(path.extension().and_then(|n| n.to_str()).unwrap_or(""));
    let ext = ext.trim_matches(['.', '-']);
    let ext = &ext[..ext.len().min(32)];
    let suffix: String = if ext.is_empty() {
        String::new()
    } else {
        format!(".{ext}")
    };
    format!("{}{suffix}", &stem[..stem.len().min(120 - suffix.len())])
}

pub(super) fn install_id(home: &Path) -> Result<String> {
    let root = if home
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|n| n == "profiles")
    {
        home.parent()
            .and_then(Path::parent)
            .context("Invalid profile home")?
    } else {
        home
    };
    let path = root.join("install_id");
    fn read(path: &Path) -> Result<String> {
        let raw = fs::read_to_string(path)?;
        let id = raw
            .trim_start_matches('\u{feff}')
            .trim()
            .to_ascii_lowercase();
        ensure!(
            id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid installation identity"
        );
        Ok(id)
    }
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            ensure!(meta.is_file(), "Invalid installation identity");
            return read(&path);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let mut file = NamedTempFile::new_in(root)?;
    writeln!(file, "{}", Uuid::new_v4().simple())?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(&path) {
        Ok(_) => {}
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    read(&path)
}

fn uploads(home: &Path, create: bool) -> Result<PathBuf> {
    let dir = home.join("uploads");
    if create {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.recursive(false).create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    ensure!(
        fs::symlink_metadata(&dir)?.is_dir() && fs::canonicalize(&dir)? == dir,
        "Invalid upload directory"
    );
    Ok(dir)
}

fn publish(root: &Path, name: &str, bytes: &[u8]) -> Result<Value> {
    let home = fs::canonicalize(root)?;
    let identity = install_id(&home)?;
    let dir = uploads(&home, true)?;
    let now = SystemTime::now();
    for item in fs::read_dir(&dir)?.flatten() {
        if item.file_type().is_ok_and(|t| t.is_file())
            && mercury_library::expired_web_upload(&item.file_name(), now, || {
                item.metadata()?.modified()
            })
            .unwrap_or(false)
        {
            let _ = fs::remove_file(item.path());
        }
    }
    let target = dir.join(format!(
        "web-{}-{}",
        &Uuid::new_v4().simple().to_string()[..16],
        name
    ));
    let mut temp = NamedTempFile::new_in(&dir)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(&target)?;
    Ok(
        json!({"ok":true,"size":bytes.len(),"path":target,"staged_upload":{"install_id":identity,"profile_home":home,"path":target}}),
    )
}

fn scoped_upload_path(dir: &Path, actor: MemberId, id: Uuid, name: &str) -> PathBuf {
    dir.join(format!(
        "teams-{actor}-{}-{}",
        id.simple(),
        safe_filename(name)
    ))
}

fn publish_scoped(session: &Path, actor: MemberId, name: &str, bytes: &[u8]) -> Result<Value> {
    let root = fs::canonicalize(session)?;
    let dir = uploads(&root, true)?;
    let id = Uuid::new_v4();
    let target = scoped_upload_path(&dir, actor, id, name);
    let mut staged = NamedTempFile::new_in(&dir)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    staged.persist_noclobber(target)?;
    Ok(
        json!({"ok":true, "size":bytes.len(), "staged_upload":{"request":id.to_string(),"name":name}}),
    )
}

pub(super) fn resolve_scoped(
    session: &Path,
    actor: MemberId,
    descriptor: &Value,
) -> Result<PathBuf> {
    let id = descriptor["request"]
        .as_str()
        .context("Missing upload request ID")?
        .parse::<Uuid>()?;
    let name = descriptor["name"]
        .as_str()
        .context("Missing upload filename")?;
    let root = fs::canonicalize(session)?;
    let dir = uploads(&root, false)?;
    let source = scoped_upload_path(&dir, actor, id, name);
    let meta = fs::symlink_metadata(&source)?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_BYTES as u64,
        "Invalid staged file"
    );
    let source = fs::canonicalize(source)?;
    ensure!(
        source.parent() == Some(dir.as_path()),
        "Outside conversation upload directory"
    );
    Ok(source)
}

pub(super) fn resolve_staged(root: &Path, descriptor: &Value) -> Result<PathBuf> {
    let home = fs::canonicalize(root)?;
    let bound_home = descriptor["profile_home"]
        .as_str()
        .context("Missing upload profile")?;
    ensure!(
        Path::new(bound_home).is_absolute() && fs::canonicalize(bound_home)? == home,
        "Foreign upload profile"
    );
    ensure!(
        descriptor["install_id"].as_str() == Some(&install_id(&home)?),
        "Foreign upload installation"
    );
    let source = Path::new(descriptor["path"].as_str().context("Missing upload path")?);
    let dir = uploads(&home, false)?;
    ensure!(
        source.is_absolute()
            && source
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("web-")),
        "Invalid upload path"
    );
    let meta = fs::symlink_metadata(source)?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_BYTES as u64,
        "Invalid staged file"
    );
    let resolved = fs::canonicalize(source)?;
    ensure!(
        resolved.parent() == Some(dir.as_path()),
        "Outside upload directory"
    );
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn measured_expired_uploads_match_the_next_publish() {
        let root = tempfile::tempdir().unwrap();
        let library = mercury_library::Library::open(root.path()).unwrap();
        let dir = uploads(library.root(), true).unwrap();
        for name in ["web-stale", "teams-stale", "other"] {
            let file = fs::File::create(dir.join(name)).unwrap();
            file.set_len(101).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        }
        fs::write(dir.join("web-fresh"), b"fresh").unwrap();
        let before = library.storage_usage().unwrap();
        assert_eq!(before.uploads.files, 4);
        assert_eq!(before.expired_uploads.files, 1);
        assert_eq!(before.expired_uploads.bytes, 101);
        assert!(dir.join("web-stale").exists());
        publish(library.root(), "next.txt", b"next").unwrap();
        let after = library.storage_usage().unwrap();
        assert!(!dir.join("web-stale").exists());
        assert_eq!(after.expired_uploads.files, 0);
        assert_eq!(after.uploads.files, 4);
        assert_eq!(after.uploads.bytes, before.uploads.bytes - 101 + 4);
    }

    #[test]
    fn staged_receipt_survives_reopen_and_rejects_foreign_sources() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let upload = publish(home, "notes.txt", b"sample").unwrap();
        let receipt = &upload["staged_upload"];
        assert_eq!(
            fs::read(resolve_staged(home, receipt).unwrap()).unwrap(),
            b"sample"
        );
        let other = tempfile::tempdir().unwrap();
        assert!(resolve_staged(other.path(), receipt).is_err());
        let mut changed = receipt.clone();
        changed["install_id"] = json!("other");
        assert!(resolve_staged(home, &changed).is_err());
        changed = receipt.clone();
        changed["path"] = json!(home.join("install_id"));
        assert!(resolve_staged(home, &changed).is_err());
        assert_eq!(safe_filename(r"..\..\ю.txt"), "attachment.txt");
    }

    #[tokio::test]
    async fn http_upload_requires_the_profile_token_and_returns_a_redeemable_receipt() {
        let root = tempfile::tempdir().unwrap();
        let config = mercury_engine::Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
        };
        let service =
            super::super::Gateway::start(super::super::GatewayConfig::new(root.path(), config))
                .await
                .unwrap();
        let http = reqwest::Client::new();
        let url = format!("{}/api/chat/file-upload", service.http_url());
        let send = |url: &str| {
            http.post(url).header("content-type","multipart/form-data; boundary=test-boundary")
            .body("--test-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"note.txt\"\r\n\r\nverified\r\n--test-boundary--\r\n")
        };
        assert_eq!(
            send(&url).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send(&format!("{url}?profile=other"))
                .bearer_auth(service.token())
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let response: Value = send(&url)
            .bearer_auth(service.token())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(response["size"], 8);
        assert_eq!(
            fs::read(resolve_staged(root.path(), &response["staged_upload"]).unwrap()).unwrap(),
            b"verified"
        );
        service.shutdown().await.unwrap();
    }
}
