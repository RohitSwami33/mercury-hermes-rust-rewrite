use super::*;

#[test]
fn empty_partial_and_excess_frames_are_rejected() {
    for size in [0, FRAME - 1, FRAME * FRAMES + 1] {
        assert!(sheet(vec![0; size]).is_err());
    }
}

#[tokio::test]
async fn invalid_input_missing_decoder_and_pre_cancel_return_no_image() {
    let cancel = CancellationToken::new();
    let missing = OsStr::new("mercury-no-such-decoder");
    let reason = |result: Result<Storyboard>| result.err().unwrap().to_string();
    let sample = b"0000ftypinvalid";
    assert!(reason(storyboard(b"plain text", &cancel).await).contains("MP4"));
    let mut big = vec![0; 4 * 1024 * 1024 + 1];
    big[4..8].copy_from_slice(b"ftyp");
    assert!(reason(storyboard(&big, &cancel).await).contains("4 MiB"));
    assert!(
        reason(decode(sample, &cancel, missing, Duration::from_secs(1)).await).contains("FFmpeg")
    );
    cancel.cancel();
    assert!(
        reason(decode(sample, &cancel, missing, Duration::from_secs(1)).await)
            .contains("cancelled")
    );
}

fn clip(duration: &str) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.mp4");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=128x72:rate=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440",
            "-t",
            duration,
            "-threads",
            "1",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
        ])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::read(path).unwrap()
}

#[tokio::test]
#[ignore = "requires local FFmpeg"]
async fn subsecond_and_long_clips_produce_a_single_bounded_jpeg() {
    for (duration, frames, size) in [
        ("0.2", 1, (512, 288)),
        ("4.4", 3, (1024, 576)),
        ("16", 6, (1024, 864)),
    ] {
        let result = storyboard(&clip(duration), &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.frames, frames);
        assert_eq!(
            image::guess_format(&result.jpeg).unwrap(),
            image::ImageFormat::Jpeg
        );
        let decoded = image::load_from_memory(&result.jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), size);
        assert!(result.jpeg.len() < 4 * 1024 * 1024);
    }
}

#[tokio::test]
#[ignore = "requires local FFmpeg"]
async fn interrupted_decodes_do_not_return_partial_frames() {
    let input = clip("4.4");
    let cancel = CancellationToken::new();
    let deadline = decode(&input, &cancel, OsStr::new("ffmpeg"), Duration::ZERO).await;
    assert!(deadline.err().unwrap().to_string().contains("timed out"));
    let stop = async {
        tokio::task::yield_now().await;
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(storyboard(&input, &cancel), stop);
    assert!(result.err().unwrap().to_string().contains("cancelled"));
    assert!(
        storyboard(b"0000ftypbroken", &CancellationToken::new())
            .await
            .is_err()
    );
}
