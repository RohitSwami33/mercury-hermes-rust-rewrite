use super::*;
use mercury_engine::managed_skills::{FileEdit, Operation, SkillAction, Store};
use tokio::io::AsyncWriteExt;

async fn note_request(home: &Path, request: Value) -> Output {
    let mut child = local(home, None)
        .args(["settings", "memory", "notes", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let bytes = serde_json::to_vec(&request).unwrap();
    child.stdin.take().unwrap().write_all(&bytes).await.unwrap();
    timeout(DEADLINE, child.wait_with_output())
        .await
        .unwrap()
        .unwrap()
}

async fn notes(home: &Path, request: Value) -> Value {
    let result = note_request(home, request).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    parse_json(&result.stdout)
}

async fn timeline(home: &Path) -> Output {
    let mut command = Command::new(BINARY);
    command
        .args(["gateway", "skills", "timeline", "--data-dir"])
        .arg(home)
        .env("NO_PROXY", "127.0.0.1")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    invoke(command, &["--limit", "5"]).await
}

fn seed_skill(home: &Path) {
    let store = Store::new(home);
    let proposal = store
        .propose(vec![Operation {
            name: "guide".into(),
            action: SkillAction::Create,
            expected_revision: None,
            files: vec![FileEdit::Put {
                path: "SKILL.md".into(),
                content: "---\nname: guide\ndescription: Example\n---\nHidden procedure.\n".into(),
            }],
        }])
        .unwrap();
    store
        .resolve(&proposal.id, &proposal.revision, true)
        .unwrap();
    store.set_protected("guide", 1, true).unwrap();
    assert!(store.set_protected("guide", 1, false).is_err());
}

#[tokio::test]
async fn an_optional_timeline_never_owns_the_note_or_skill() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (_owner, _connection) = start_owner(root, None).await;
    seed_skill(root);
    let list = json!({"action":"list","target":"memory"});
    let empty = notes(root, list.clone()).await;
    let added = notes(
        root,
        json!({"action":"add","target":"memory","content":"紫色种子",
        "expected_revision":empty["revision"]}),
    )
    .await;
    assert_eq!(added["entry_count"], 1);
    let page = notes(root, list.clone()).await;
    assert_eq!(page["entries"][0]["text"], "紫色种子");
    let result = timeline(root).await;
    #[cfg(feature = "timeline")]
    {
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let view = parse_json(&result.stdout);
        assert!(!view.to_string().contains("Hidden procedure"));
        let frames = view["frames"].as_array().unwrap();
        assert!(frames.iter().any(|item| item["kind"] == "skill_revision"
            && item["name"] == "guide"
            && item["protected"] == true));
        let entry = frames
            .iter()
            .find(|item| item["kind"] == "note_snapshot")
            .unwrap();
        assert_eq!(entry["text"], "紫色种子");
        assert_eq!(entry["id"], page["entries"][0]["id"]);
        assert_eq!(entry["revision"], page["revision"]);
    }
    #[cfg(not(feature = "timeline"))]
    assert!(!result.status.success());
    let delete = json!({"action":"delete","target":"memory","expected_revision":page["revision"],"id":page["entries"][0]["id"]});
    let deleted = notes(root, delete.clone()).await;
    assert_eq!(deleted["entry_count"], 0);
    assert!(!deleted.to_string().contains("紫色种子"));
    assert!(!note_request(root, delete).await.status.success());
    assert_eq!(notes(root, list).await["entries"], json!([]));
    #[cfg(feature = "timeline")]
    {
        let view = parse_json(&timeline(root).await.stdout);
        assert!(!view.to_string().contains("紫色种子"));
        let frames = view["frames"].as_array().unwrap();
        assert!(
            frames
                .iter()
                .all(|item| item["id"] != page["entries"][0]["id"])
        );
        assert!(
            frames
                .iter()
                .any(|item| item["id"] == "guide" && item["protected"] == true)
        );
    }
    assert!(Store::new(root).read_snapshot("guide").is_ok());
}
