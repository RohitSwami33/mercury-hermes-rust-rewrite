use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};

/// A mono 16-bit PCM WAV of silence at 8 kHz.
fn wav(seconds: u32) -> Vec<u8> {
    let samples = vec![0u8; (seconds * 16000) as usize];
    let mut file = b"RIFF".to_vec();
    file.extend((36 + samples.len() as u32).to_le_bytes());
    file.extend(b"WAVEfmt ");
    for field in [16u32, 0x0001_0001, 8000, 16000, 0x0010_0002] {
        file.extend(field.to_le_bytes());
    }
    file.extend(b"data");
    file.extend((samples.len() as u32).to_le_bytes());
    file.extend(samples);
    file
}

/// MPEG-1 Layer III frames at 128 kbit/s and 44.1 kHz: 417 bytes and 1152 samples each.
fn mp3(frames: usize) -> Vec<u8> {
    let mut frame = vec![0xff, 0xfb, 0x90, 0x00];
    frame.resize(417, 0);
    frame.repeat(frames)
}

async fn started(title: &str) -> (tempfile::TempDir, RunningGateway, String, Peer) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let sid = gateway.shared.dispatch("session.create", &json!({"title":title}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    gateway.shared.dispatch("session.resume", &json!({"session_id":sid}), &local).await.unwrap();
    (dir, gateway, sid, local)
}

fn blobs(live: &LiveSession) -> usize {
    fs::read_dir(live.dir.join("attachments")).map_or(0, |entries| entries.count())
}

#[tokio::test]
async fn a_clip_is_staged_from_a_host_file_or_uploaded_bytes_and_detached_like_an_image() {
    let (dir, gateway, sid, local) = started("Clips").await;
    let shared = &gateway.shared;
    let host = dir.path().join("memo.wav");
    fs::write(&host, wav(3)).unwrap();
    let memo = shared.dispatch("media.attach", &json!({"session_id":sid,"path":host}), &local).await.unwrap();
    assert_eq!(
        (&memo["attached"], &memo["kind"], &memo["mime"], &memo["name"], &memo["seconds"], &memo["count"], &memo["bytes"]),
        (&json!(true), &json!("audio"), &json!("audio/wav"), &json!("memo.wav"), &json!(3), &json!(1), &json!(wav(3).len())),
    );
    assert_ne!(memo["path"], json!(host), "the reply names the staged snapshot, not the host file");

    let upload = format!("data:audio/mp3;base64,{}", STANDARD.encode(mp3(39)));
    let song = shared.dispatch("media.attach_bytes", &json!({"session_id":sid,"content_base64":upload,"filename":"../song.mp3"}), &local).await.unwrap();
    assert_eq!((&song["mime"], &song["name"], &song["seconds"], &song["count"]), (&json!("audio/mpeg"), &json!("song.mp3"), &json!(2), &json!(2)));
    // An unnamed upload is named by its bytes, and the same clip is not staged twice.
    let unnamed = shared.dispatch("media.attach_bytes", &json!({"session_id":sid,"data":STANDARD.encode(wav(1))}), &local).await.unwrap();
    assert_eq!((&unnamed["name"], &unnamed["count"]), (&json!("audio.wav"), &json!(3)));
    let again = shared.dispatch("media.attach_bytes", &json!({"session_id":sid,"data":STANDARD.encode(wav(1)),"ext":"wav"}), &local).await;
    let live = shared.session(&sid).await.unwrap();
    assert!(again.is_ok(), "a repeated upload is accepted");
    assert_eq!(lock(&live.view).authority.staged.len(), 3, "the same clip is not staged twice");
    {
        let view = lock(&live.view);
        let staged = &view.authority.staged[memo["path"].as_str().unwrap()];
        assert!(staged.is_audio() && staged.clip_seconds() == Some(3));
    }

    // A host path is read only for the private local client.
    let remote = shared.dispatch("media.attach", &json!({"session_id":sid,"path":host}), &peer(false)).await.unwrap_err();
    assert_eq!(remote.code, 4403, "{remote:?}");

    // `image.detach` drops a clip, and a detached clip can no longer be submitted.
    let detached = shared.dispatch("image.detach", &json!({"session_id":sid,"path":memo["path"]}), &local).await.unwrap();
    assert_eq!(detached, json!({"detached":true,"count":2}));
    let gone = shared
        .dispatch("prompt.submit", &json!({"session_id":sid,"request_id":"clip-1","text":"listen","attachments":[{"path":memo["path"],"mime":"audio/wav"}]}), &local)
        .await
        .unwrap_err();
    assert_eq!(gone.message, "File was not staged in this session");

    // A clip staged in one conversation cannot be named from another.
    let other = shared.dispatch("session.create", &json!({"title":"Other"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    shared.dispatch("session.resume", &json!({"session_id":other}), &local).await.unwrap();
    let foreign = shared
        .dispatch("prompt.submit", &json!({"session_id":other,"request_id":"clip-2","text":"listen","attachments":[{"path":song["path"],"mime":"audio/mpeg"}]}), &local)
        .await
        .unwrap_err();
    assert_eq!(foreign.message, "File was not staged in this session");
    assert!(lock(&shared.session(&other).await.unwrap().view).authority.staged.is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_damaged_mislabelled_or_oversize_clip_is_refused_and_leaves_no_blob() {
    let (dir, gateway, sid, local) = started("Refusals").await;
    let shared = &gateway.shared;
    let encoded = |data: &[u8]| STANDARD.encode(data);
    let mut compressed = wav(1);
    compressed[20] = 2;
    let oversize = "A".repeat(4 * mercury_engine::MAX_ATTACHMENT_BYTES as usize / 3 + 8);
    let png = b"\x89PNG\r\n\x1a\nfixture";
    let uploads = [
        (json!({"content_base64":encoded(&wav(1)),"filename":"memo.mp3"}), "does not match"),
        (json!({"content_base64":format!("data:audio/mpeg;base64,{}", encoded(&wav(1)))}), "does not match"),
        (json!({"content_base64":format!("data:image/png;base64,{}", encoded(&wav(1)))}), "not valid base64"),
        (json!({"content_base64":encoded(&wav(1)[..40]),"filename":"cut.wav"}), "damaged"),
        (json!({"content_base64":encoded(&compressed),"filename":"adpcm.wav"}), "PCM WAV"),
        (json!({"content_base64":encoded(png),"filename":"clip.wav"}), "unsupported audio"),
        (json!({"content_base64":encoded(b"plain notes"),"ext":"mp3"}), "unsupported audio"),
        (json!({"content_base64":encoded(&wav(1)),"filename":"film.mp4"}), "does not match"),
        (json!({"content_base64":oversize}), "audio too large"),
        (json!({"content_base64":""}), "content_base64 required"),
        (json!({"content_base64":encoded(&wav(1)),"path":"/tmp/x.wav"}), "unexpected keys"),
    ];
    for (mut params, expected) in uploads {
        params["session_id"] = json!(sid);
        let error = shared.dispatch("media.attach_bytes", &params, &local).await.unwrap_err();
        assert!(error.message.contains(expected), "{expected}: {}", error.message);
        assert!(error.message.len() < 200, "a refusal never echoes the payload");
    }
    for (name, data, expected) in [("notes.txt", &b"plain notes"[..], "unsupported audio"), ("film.mp4", &wav(1), "unsupported audio"), ("wrong.mp3", &wav(1), "does not match"), ("cut.wav", &wav(1)[..40], "damaged")] {
        let host = dir.path().join(name);
        fs::write(&host, data).unwrap();
        let error = shared.dispatch("media.attach", &json!({"session_id":sid,"path":host}), &local).await.unwrap_err();
        assert!(error.message.contains(expected), "{name}: {}", error.message);
    }
    let missing = shared.dispatch("media.attach", &json!({"session_id":sid,"path":dir.path().join("none.wav")}), &local).await.unwrap_err();
    assert!(missing.message.contains("audio not found"), "{}", missing.message);

    let live = shared.session(&sid).await.unwrap();
    assert!(lock(&live.view).authority.staged.is_empty());
    assert_eq!(blobs(&live), 0);
    gateway.shutdown().await.unwrap();
}
