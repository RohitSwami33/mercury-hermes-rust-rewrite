use super::*;

#[tokio::test]
async fn private_notes_check_profile_revision_and_provider_without_a_timeline() {
    let dir = tempfile::tempdir().unwrap();
    let start = async |path: &std::path::Path| {
        let config = Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            ..Default::default()
        };
        // The stock capture worker also opens the selected provider on its own
        // timer. Only the RPC and the explicit positive control may open it here.
        let mut gateway = GatewayConfig::new(path, config);
        gateway.manual_memory_capture = true;
        Gateway::start(gateway).await.unwrap()
    };
    let root = dir.path().join("first");
    let gateway = start(&root).await;
    let second = start(&dir.path().join("second")).await;
    let local = peer(true);
    let remote = peer(false);
    let list = json!({"action":"list","target":"memory"});
    let method = "memory.notes";
    assert_eq!(
        gateway
            .shared
            .dispatch(method, &list, &remote)
            .await
            .unwrap_err()
            .code,
        4403
    );
    let mut pages = Vec::new();
    for shared in [&gateway.shared, &second.shared] {
        let empty = shared.dispatch(method, &list, &local).await.unwrap();
        assert_eq!(empty["active"], true);
        let request = json!({"action":"add","target":"memory","content":"Violet seed","expected_revision":empty["revision"]});
        assert!(shared.dispatch(method, &request, &remote).await.is_err());
        assert_eq!(
            shared.dispatch(method, &request, &local).await.unwrap()["success"],
            true
        );
        pages.push(shared.dispatch(method, &list, &local).await.unwrap());
    }
    let delete = json!({"action":"delete","target":"memory","expected_revision":pages[0]["revision"],"id":pages[0]["entries"][0]["id"]});
    assert!(
        second
            .shared
            .dispatch(method, &delete, &local)
            .await
            .is_err()
    );
    let mut forged = delete.clone();
    forged["id"] = pages[1]["entries"][0]["id"].clone();
    assert!(
        gateway
            .shared
            .dispatch(method, &forged, &local)
            .await
            .is_err()
    );
    let edit = json!({"action":"edit","target":"memory","expected_revision":pages[0]["revision"],"id":pages[0]["entries"][0]["id"],"content":"Green seed"});
    let result = gateway
        .shared
        .dispatch(method, &edit, &local)
        .await
        .unwrap();
    assert_eq!(result["entry_count"], 1);
    assert!(
        gateway
            .shared
            .dispatch(method, &delete, &local)
            .await
            .is_err()
    );
    assert_eq!(
        second.shared.dispatch(method, &list, &local).await.unwrap()["entries"][0]["text"],
        "Violet seed"
    );
    gateway.shutdown().await.unwrap();
    second.shutdown().await.unwrap();

    let restarted = start(&root).await;
    let page = restarted
        .shared
        .dispatch(method, &list, &local)
        .await
        .unwrap();
    assert_eq!(page["entries"][0]["text"], "Green seed");
    let current = json!({"action":"delete","target":"memory","expected_revision":page["revision"],"id":page["entries"][0]["id"]});
    assert_eq!(
        restarted
            .shared
            .dispatch(method, &current, &local)
            .await
            .unwrap()["entry_count"],
        0
    );
    assert!(
        restarted
            .shared
            .dispatch(method, &current, &local)
            .await
            .is_err()
    );
    let off = json!({"memory_provider":"off"});
    ProfileSettings::update(&root, off.as_object().unwrap()).unwrap();
    let disabled = restarted
        .shared
        .dispatch(method, &list, &local)
        .await
        .unwrap();
    assert_eq!(disabled["active"], false);
    assert!(disabled.get("revision").is_none());
    assert!(
        restarted
            .shared
            .dispatch(method, &current, &local)
            .await
            .is_err()
    );
    // Explicit selection permits enrollment during an agent turn, never during review.
    assert!(crate::lock(&restarted.shared.memory_task).is_none());
    let plugin = std::sync::Arc::new(RecordingPlugin::default());
    assert!(
        restarted
            .shared
            .memory
            .test_plugin
            .set(plugin.clone())
            .is_ok()
    );
    let config = json!({"memory_provider":"reliquary"});
    ProfileSettings::update(&root, config.as_object().unwrap()).unwrap();
    assert!(!restarted.shared.memory.active());
    let passive = restarted
        .shared
        .dispatch(method, &list, &local)
        .await
        .unwrap();
    assert_eq!(passive["active"], false);
    assert!(plugin.0.lock().unwrap().is_empty());
    assert!(!restarted.shared.memory.active());
    // A positive control ensures this slot would actually record an enrollment attempt.
    let _ = restarted.shared.selected_memory().await;
    assert_eq!(*plugin.0.lock().unwrap(), vec![true]);
    restarted.shutdown().await.unwrap();
}

#[derive(Default)]
struct RecordingPlugin(std::sync::Mutex<Vec<bool>>);

impl mercury_library::memory_plugin::MemoryPlugin for RecordingPlugin {
    fn open(
        &self,
        _: &mercury_library::Library,
        _: &str,
        enroll: bool,
    ) -> anyhow::Result<Option<std::sync::Arc<dyn mercury_library::memory_plugin::MemoryStore>>>
    {
        self.0.lock().unwrap().push(enroll);
        Ok(None)
    }

    fn sync_inactive_projects(&self, _: &mercury_library::Library, _: &str) -> anyhow::Result<()> {
        panic!("unexpected project sync")
    }

    fn rename_profile(
        &self,
        _: &mercury_library::Library,
        _: &str,
        _: &str,
    ) -> anyhow::Result<Option<String>> {
        panic!("unexpected profile rename")
    }

    fn purge_profile_data(&self, _: &std::path::Path, _: &str) -> anyhow::Result<()> {
        panic!("unexpected purge")
    }
}
