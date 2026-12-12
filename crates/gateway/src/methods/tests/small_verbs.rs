use super::*;

#[test]
fn small_verbs_machine_fact_parsers_read_proc_and_locale_text() {
    let cpuinfo = "model name\t: Example CPU 9000\nvendor_id\t: GenuineExample\n";
    assert_eq!(proc_field(cpuinfo, "model name").as_deref(), Some("Example CPU 9000"));
    assert_eq!(proc_field(cpuinfo, "vendor_id").as_deref(), Some("GenuineExample"));
    assert_eq!(proc_field(cpuinfo, "missing"), None);
    // 16 GiB of MemTotal rounds to 16.
    assert_eq!(meminfo_ram_gb("MemTotal:       16777216 kB\nMemFree: 1 kB\n"), Some(16));
    assert_eq!(meminfo_ram_gb("MemFree: 1 kB\n"), None);
    assert_eq!(locale_conf_value("LANG=\"en_US.UTF-8\"\n").as_deref(), Some("en-US"));
    assert_eq!(locale_conf_value("OTHER=x\n"), None);
    assert_eq!(apple_languages_first("(\n    \"de-DE\",\n    \"en-US\"\n)\n").as_deref(), Some("de-DE"));
    assert_eq!(apple_languages_first("()\n"), None);
}

#[tokio::test]
async fn small_verbs_machine_facts_reports_measured_host_and_refuses_params() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let facts = call("machine.facts", json!({})).await.unwrap();
    let os_family = facts["machine"]["os_family"].as_str().unwrap_or_default();
    assert!(!os_family.is_empty(), "{facts}");
    assert!(!facts["machine"]["native_arch"].as_str().unwrap_or_default().is_empty(), "{facts}");
    assert!(matches!(facts["machine_kind"].as_str(), Some("Mac" | "PC" | "computer" | "Spark")), "{facts}");
    assert!(facts["has_nvidia_gpu"].is_boolean(), "{facts}");
    assert!(facts["locale"].is_string() || facts["locale"].is_null(), "{facts}");
    // Unmeasured keys stay absent rather than guessed nulls inside `machine`.
    assert!(facts["machine"].get("full_name").is_none(), "{facts}");

    for params in [json!({"bogus": 1})] {
        let refused = call("machine.facts", params).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{refused:?}");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn small_verbs_project_facts_detects_workspace_and_refuses_malformed() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let root = dir.path().join("proj");
    let sub = root.join("src/nested");
    fs::create_dir_all(&sub).unwrap();
    fs::write(root.join("package.json"), r#"{"scripts":{"test":"x","lint":"y","other":"z"}}"#).unwrap();
    fs::write(root.join("package-lock.json"), "{}").unwrap();
    fs::write(root.join("AGENTS.md"), "rules").unwrap();
    fs::write(root.join("Makefile"), "test:\n\techo t\nbuild:\n\techo b\n").unwrap();
    let facts = call("project.facts", json!({"cwd": sub})).await.unwrap()["facts"].clone();
    assert_eq!(facts["root"], fs::canonicalize(&root).unwrap().display().to_string());
    let manifests: Vec<&str> = facts["manifests"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(manifests.contains(&"package.json") && manifests.contains(&"Makefile"), "{manifests:?}");
    assert!(!manifests.contains(&"AGENTS.md"), "{manifests:?}");
    assert_eq!(facts["packageManagers"], json!(["npm"]));
    assert_eq!(facts["contextFiles"], json!(["AGENTS.md"]));
    let verify: Vec<&str> = facts["verifyCommands"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(verify.contains(&"npm run test") && verify.contains(&"npm run lint"), "{verify:?}");
    assert!(verify.contains(&"make test") && verify.contains(&"make build"), "{verify:?}");

    let outside = tempfile::tempdir().unwrap();
    let empty = outside.path().join("plain/sub");
    fs::create_dir_all(&empty).unwrap();
    let none = call("project.facts", json!({"cwd": empty})).await.unwrap();
    assert_eq!(none["facts"], Value::Null);

    for params in [json!({"cwd": 42}), json!({"bogus": "x"}), json!({"profile": 7})] {
        let refused = call("project.facts", params).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{refused:?}");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn small_verbs_paste_collapse_spills_file_and_refuses_empty() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let spilled = call("paste.collapse", json!({"text": "a\nb\nc"})).await.unwrap();
    assert_eq!(spilled["lines"], 3);
    let path = spilled["path"].as_str().unwrap();
    assert!(path.contains("/pastes/paste_"), "{path}");
    assert_eq!(fs::read_to_string(path).unwrap(), "a\nb\nc");
    assert!(spilled["placeholder"].as_str().unwrap().contains("[Pasted text #"), "{}", spilled["placeholder"]);
    assert!(spilled["placeholder"].as_str().unwrap().contains("3 lines"), "{}", spilled["placeholder"]);
    let again = call("paste.collapse", json!({"text": "x"})).await.unwrap();
    assert_eq!(again["lines"], 1);
    assert_ne!(again["path"], spilled["path"]);

    for params in [json!({}), json!({"text": ""}), json!({"text": null}), json!({"text": 42}), json!({"text": "x", "bogus": 1})] {
        let refused = call("paste.collapse", params).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{refused:?}");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn small_verbs_input_detect_drop_stages_image_and_file_text() {
    let png = |width: u32, height: u32| {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend_from_slice(&13u32.to_be_bytes());
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&height.to_be_bytes());
        data
    };
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let folder = tempfile::tempdir().unwrap();
    let sid = call("session.create", json!({"title": "Drops", "cwd": folder.path()})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id": sid})).await.unwrap();

    let shot = folder.path().join("shot.png");
    fs::write(&shot, png(3, 2)).unwrap();
    let dropped = call("input.detect_drop", json!({"session_id": sid, "text": shot})).await.unwrap();
    assert_eq!(dropped["matched"], true);
    assert_eq!(dropped["is_image"], true);
    assert_eq!(dropped["name"], "shot.png");
    assert_eq!(dropped["width"], 3);
    assert_eq!(dropped["height"], 2);
    assert_eq!(dropped["count"], 1);
    assert_eq!(dropped["text"], "[User attached image: shot.png]");
    assert_ne!(dropped["path"], shot.display().to_string(), "image drops stage a snapshot like image.attach");
    let again = call("input.detect_drop", json!({"session_id": sid, "text": shot})).await.unwrap();
    assert_eq!(again["count"], 1, "the same dropped image stages once");

    let note = folder.path().join("note.txt");
    fs::write(&note, "hello").unwrap();
    let canonical = fs::canonicalize(&note).unwrap();
    let file = call("input.detect_drop", json!({"session_id": sid, "text": format!("{} please read", note.display())})).await.unwrap();
    assert_eq!(file["matched"], true);
    assert_eq!(file["is_image"], false);
    assert_eq!(file["path"], canonical.display().to_string());
    assert_eq!(file["name"], "note.txt");
    assert_eq!(file["text"], format!("[User attached file: {}]\nplease read", canonical.display()));
    // Relative drops resolve against the session cwd.
    let relative = call("input.detect_drop", json!({"session_id": sid, "text": "./note.txt"})).await.unwrap();
    assert_eq!(relative["path"], canonical.display().to_string());

    for text in ["hello there", "/definitely/not/here.png", "", "   "] {
        let plain = call("input.detect_drop", json!({"session_id": sid, "text": text})).await.unwrap();
        assert_eq!(plain, json!({"matched": false}), "{text:?}");
    }
    for params in [
        json!({"session_id": sid, "text": 42}),
        json!({"text": "x"}),
        json!({"session_id": sid, "bogus": 1}),
    ] {
        let refused = call("input.detect_drop", params).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{refused:?}");
    }
    gateway.shutdown().await.unwrap();
}
