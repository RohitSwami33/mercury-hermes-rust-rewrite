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

#[cfg(windows)]
#[tokio::test]
async fn small_verbs_probe_only_returns_successful_output() {
    let timeout = std::time::Duration::from_secs(3);
    assert_eq!(run_probe_with_timeout("cmd.exe", &["/d", "/c", "echo hello"], timeout).await.as_deref(), Some("hello"));
    assert_eq!(run_probe_with_timeout("cmd.exe", &["/d", "/c", "exit 1"], timeout).await, None);
}

#[cfg(unix)]
#[tokio::test]
async fn small_verbs_probe_timeout_kills_a_sleeping_command() {
    let started = std::time::Instant::now();
    assert_eq!(run_probe_with_timeout("sleep", &["5"], std::time::Duration::from_millis(100)).await, None);
    assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
    assert_eq!(
        run_probe_with_timeout("echo", &["hello"], std::time::Duration::from_secs(2)).await.as_deref(),
        Some("hello")
    );
    assert_eq!(
        run_probe_with_timeout("/definitely/not/a/probe", &[], std::time::Duration::from_secs(1)).await,
        None
    );
}

#[cfg(unix)]
#[tokio::test]
async fn small_verbs_probe_deadline_covers_a_helper_holding_stdout() {
    let start = std::time::Instant::now();
    let result = run_probe_with_timeout(
        "/bin/sh", &["-c", "printf partial; sleep 5 & exit 0"], std::time::Duration::from_millis(200),
    ).await;
    assert_eq!(result, None);
    assert!(start.elapsed() < std::time::Duration::from_secs(2));
}

#[test]
fn small_verbs_machine_facts_cache_reuses_within_ttl() {
    let mut cache = None;
    let mut calls = 0usize;
    let start = std::time::Instant::now();
    let first = machine_facts_cached(&mut cache, start, || {
        calls += 1;
        json!({"calls": calls})
    });
    let second = machine_facts_cached(&mut cache, start + std::time::Duration::from_secs(30), || {
        calls += 1;
        json!({"calls": calls})
    });
    assert_eq!(first, second);
    assert_eq!(calls, 1, "a call inside the TTL reuses the measured answer");
    let third = machine_facts_cached(
        &mut cache,
        start + MACHINE_FACTS_TTL + std::time::Duration::from_secs(1),
        || {
            calls += 1;
            json!({"calls": calls})
        },
    );
    assert_eq!(calls, 2, "a call past the TTL measures again");
    assert_ne!(second, third);
}

#[test]
fn small_verbs_project_root_caps_the_git_walk() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    fs::create_dir_all(root.join(".git")).unwrap();
    let shallow = root.join("src");
    fs::create_dir_all(&shallow).unwrap();
    assert_eq!(project_root_for(&shallow), Some(fs::canonicalize(&root).unwrap()));
    // Eight levels below the repo root: the `.git` ancestor sits above
    // the seven-level cap, so the walk answers facts-less instead of
    // climbing unbounded.
    let mut deep = root.clone();
    for name in ["a", "b", "c", "d", "e", "f", "g", "h"] {
        deep = deep.join(name);
    }
    fs::create_dir_all(&deep).unwrap();
    assert_eq!(project_root_for(&deep), None);
    assert_eq!(project_facts_for(&deep), None);
}
