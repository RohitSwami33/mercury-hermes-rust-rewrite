use super::*;

impl Shared {
    pub(super) async fn rpc_machine_facts(&self, params: &Value) -> RpcResult {
        if params.as_object().is_none_or(|object| !object.is_empty()) {
            return Err(RpcError::invalid("machine.facts accepts no params"));
        }
        blocking(|| Ok(machine_facts())).await
    }

    pub(super) async fn rpc_project_facts(&self, params: &Value) -> RpcResult {
        if params.as_object().is_none_or(|object| object.keys().any(|key| !matches!(key.as_str(), "profile" | "cwd"))) {
            return Err(RpcError::invalid("project.facts accepts only profile and cwd"));
        }
        let _profile = optional_string(params, "profile")?;
        let named = optional_string(params, "cwd")?
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
            .map(PathBuf::from);
        let candidate = match named {
            Some(path) => path,
            None => self.library.selected_project().map_err(RpcError::internal)?.map(|project| project.path)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| self.library.root().to_path_buf())),
        };
        let facts = blocking(move || Ok(project_facts_for(&candidate))).await?;
        Ok(json!({"facts": facts}))
    }

}

// Called from the blocking host-facts task. The deadline includes collecting
// stdout, since a helper can inherit the pipe and outlive the original probe.
#[cfg(target_os = "macos")]
fn probe_output(program: &str, args: &[&str]) -> Option<String> {
    tokio::runtime::Handle::current().block_on(run_probe_with_timeout(
        program, args, std::time::Duration::from_secs(2),
    ))
}

#[cfg(any(target_os = "macos", test))]
pub(super) async fn run_probe_with_timeout(
    program: &str, args: &[&str], timeout: std::time::Duration,
) -> Option<String> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    const LIMIT: u64 = 64 * 1024;
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn().ok()?;
    tokio::time::timeout(timeout, async {
        let mut out = Vec::new();
        child.stdout.take()?.take(LIMIT + 1).read_to_end(&mut out).await.ok()?;
        if out.len() as u64 > LIMIT || !child.wait().await.ok()?.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out).trim().to_owned())
    }).await.ok()?
}

/// How long one measured `machine.facts` answer is reused. Host facts
/// change slowly, and caching keeps probe spam (`machine.facts` in a
/// loop) from tying up blocking threads re-running every probe.
pub(super) const MACHINE_FACTS_TTL: std::time::Duration = std::time::Duration::from_secs(60);

static MACHINE_FACTS_CACHE: std::sync::Mutex<Option<(std::time::Instant, Value)>> =
    std::sync::Mutex::new(None);

pub(super) fn machine_facts_cached(
    cache: &mut Option<(std::time::Instant, Value)>,
    now: std::time::Instant,
    compute: impl FnOnce() -> Value,
) -> Value {
    if let Some((at, value)) = cache.as_ref() {
        if now.checked_duration_since(*at).is_some_and(|age| age < MACHINE_FACTS_TTL) {
            return value.clone();
        }
    }
    let value = compute();
    *cache = Some((now, value.clone()));
    value
}

/// First `key: value` (or `key<TAB>value`) field of `/proc/cpuinfo`-shaped text.
#[cfg(any(target_os = "linux", test))]
pub(super) fn proc_field(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name.trim() == key).then(|| value.trim().to_owned())
    }).filter(|value| !value.is_empty())
}

/// `MemTotal` from `/proc/meminfo` text, in GiB rounded like upstream.
#[cfg(any(target_os = "linux", test))]
pub(super) fn meminfo_ram_gb(text: &str) -> Option<u64> {
    let kib = proc_field(text, "MemTotal")?.split_whitespace().next()?.parse::<f64>().ok()?;
    Some((kib * 1024.0 / 1_073_741_824.0).round() as u64)
}

/// `LANG=` from locale-config text, normalized as upstream's Linux locale.
#[cfg(any(target_os = "linux", test))]
pub(super) fn locale_conf_value(text: &str) -> Option<String> {
    let value = text.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == "LANG").then(|| value.trim())
    })?;
    let value = value.trim_matches(|c| c == '"' || c == '\'').split('.').next().unwrap_or(value);
    (!value.is_empty()).then(|| value.replace('_', "-"))
}

/// First quoted entry of `defaults read -g AppleLanguages` output.
#[cfg(any(target_os = "macos", test))]
pub(super) fn apple_languages_first(text: &str) -> Option<String> {
    let start = text.find('"')? + 1;
    let end = text[start..].find('"')? + start;
    (!text[start..end].is_empty()).then(|| text[start..end].to_owned())
}

/// Measured NVIDIA presence. Linux reads the DRM sysfs vendor ids; macOS
/// reads the display profiler. Windows GPU enumeration is not measured
/// (no probe), so `gpu_class` stays absent there instead of guessed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn nvidia_gpu() -> bool {
    #[cfg(target_os = "linux")]
    {
        fs::read_dir("/sys/class/drm").is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                fs::read_to_string(entry.path().join("device/vendor"))
                    .is_ok_and(|vendor| vendor.trim() == "0x10de")
            })
        })
    }
    #[cfg(target_os = "macos")]
    {
        probe_output("/usr/sbin/system_profiler", &["SPDisplaysDataType"])
            .is_some_and(|text| text.contains("NVIDIA"))
    }
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn nvidia_gpu() -> bool { false }

/// `machine.facts` answer, cached in-process for `MACHINE_FACTS_TTL` so
/// repeated calls reuse one measurement instead of re-running probes.
pub(super) fn machine_facts() -> Value {
    let mut cache = lock(&MACHINE_FACTS_CACHE);
    machine_facts_cached(&mut cache, std::time::Instant::now(), machine_facts_measured)
}

/// Facts about the host running this gateway for `machine.facts` (contract
/// `MachineFactsResult`): measured keys only in `machine`, unmeasured ones
/// absent, exactly as upstream's summary omits what it did not measure.
/// The account full name upstream measures is still stripped by its
/// handler before replying, so it is never measured here either. Locale
/// comes from the OS UI-language setting, never from `LANG` environment
/// variables; on platforms with no such probe it is null. Spark-class
/// NVIDIA platforms are not classified (no catalog probe), so a measured
/// NVIDIA GPU reports `discrete`.
pub(super) fn machine_facts_measured() -> Value {
    let os_family = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let mut machine = json!({"os_family": os_family, "native_arch": std::env::consts::ARCH});
    #[cfg(target_os = "macos")]
    {
        if let Some(release) = probe_output("/usr/bin/sw_vers", &["-productVersion"]).filter(|v| !v.is_empty()) {
            machine["os_release"] = json!(release);
        }
        if let Some(cpu) = probe_output("/usr/sbin/sysctl", &["-n", "machdep.cpu.brand_string"]).filter(|v| !v.is_empty()) {
            machine["cpu_model"] = json!(cpu);
        }
        if let Some(vendor) = probe_output("/usr/sbin/sysctl", &["-n", "machdep.cpu.vendor"]).filter(|v| !v.is_empty()) {
            machine["vendor"] = json!(vendor);
        }
        if let Some(bytes) = probe_output("/usr/sbin/sysctl", &["-n", "hw.memsize"])
            .and_then(|v| v.parse::<f64>().ok())
        {
            machine["ram_gb"] = json!((bytes / 1_073_741_824.0).round() as u64);
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(release) = fs::read_to_string("/proc/sys/kernel/osrelease") {
            let release = release.trim();
            if !release.is_empty() {
                machine["os_release"] = json!(release);
            }
            let lowered = release.to_lowercase();
            machine["wsl"] = json!(lowered.contains("microsoft") || lowered.contains("wsl"));
        }
        machine["container"] = json!(Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists());
        if let Ok(cpuinfo) = fs::read_to_string("/proc/cpuinfo") {
            if let Some(cpu) = proc_field(&cpuinfo, "model name") {
                machine["cpu_model"] = json!(cpu);
            }
            if let Some(vendor) = proc_field(&cpuinfo, "vendor_id") {
                machine["vendor"] = json!(vendor);
            }
        }
        if let Some(ram) = fs::read_to_string("/proc/meminfo").ok().and_then(|text| meminfo_ram_gb(&text)) {
            machine["ram_gb"] = json!(ram);
        }
    }
    let has_nvidia = nvidia_gpu();
    if has_nvidia {
        machine["gpu_class"] = json!("nvidia");
    }
    let locale: Option<String> = {
        #[cfg(target_os = "macos")]
        {
            probe_output("/usr/bin/defaults", &["read", "-g", "AppleLanguages"])
                .and_then(|text| apple_languages_first(&text))
        }
        #[cfg(target_os = "linux")]
        {
            ["/etc/locale.conf", "/etc/default/locale"].iter()
                .find_map(|path| fs::read_to_string(path).ok())
                .and_then(|text| locale_conf_value(&text))
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            None
        }
    };
    json!({
        "machine": machine,
        "machine_kind": match os_family { "darwin" => "Mac", "win32" => "PC", _ => "computer" },
        "has_nvidia_gpu": has_nvidia,
        "nvidia_platform": has_nvidia.then_some("discrete"),
        "locale": locale,
    })
}

/// Project-root markers and context files for `project.facts`, mirroring
/// the coding-context detection the contract's `ProjectFacts` describes.
const PROJECT_MARKERS: &[&str] = &[
    "pyproject.toml", "setup.py", "setup.cfg", "requirements.txt", "package.json", "tsconfig.json", "deno.json",
    "Cargo.toml", "go.mod", "pom.xml", "build.gradle", "build.gradle.kts", "Gemfile", "composer.json", "mix.exs",
    "pubspec.yaml", "CMakeLists.txt", "Makefile", "Dockerfile", "AGENTS.md", "CLAUDE.md", ".cursorrules",
];
const PROJECT_CONTEXT_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md", ".cursorrules"];
const PROJECT_PY_LOCKFILES: &[(&str, &str)] = &[("uv.lock", "uv"), ("poetry.lock", "poetry"), ("Pipfile.lock", "pipenv")];
const PROJECT_JS_LOCKFILES: &[(&str, &str)] = &[
    ("pnpm-lock.yaml", "pnpm"), ("bun.lockb", "bun"), ("yarn.lock", "yarn"), ("package-lock.json", "npm"),
];
const PROJECT_VERIFY_TARGETS: &[&str] = &["test", "tests", "lint", "typecheck", "check", "build", "fmt", "format"];
const MAX_FACT_FILE_BYTES: u64 = 256 * 1024;

pub(super) fn read_small(path: &Path) -> String {
    use std::io::Read;
    if !path.is_file() {
        return String::new();
    }
    let mut bytes = Vec::new();
    match fs::File::open(path).and_then(|f| f.take(MAX_FACT_FILE_BYTES + 1).read_to_end(&mut bytes)) {
        Ok(n) if n as u64 <= MAX_FACT_FILE_BYTES => String::from_utf8_lossy(&bytes).into_owned(),
        _ => String::new(),
    }
}

pub(super) fn resolve_dir(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(path)
        }
    })
}

/// The workspace root for `cwd`: the nearest `.git` ancestor, else the
/// nearest marker ancestor, each within seven levels (the cwd itself
/// plus six parents) so a deep path never walks unbounded. The home
/// directory and the shared temp root never count as roots on either
/// branch (global config or a stray manifest there must not flip every
/// session under it), mirroring upstream.
pub(super) fn project_root_for(cwd: &Path) -> Option<PathBuf> {
    let current = resolve_dir(cwd);
    let home = std::env::home_dir().and_then(|path| fs::canonicalize(&path).ok());
    let temp = fs::canonicalize(std::env::temp_dir()).ok();
    let excluded = |dir: &Path| {
        let dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        Some(&dir) == home.as_ref() || Some(&dir) == temp.as_ref()
    };
    if let Some(git) = current.ancestors().take(7).find(|dir| !excluded(dir) && dir.join(".git").exists()) {
        return Some(git.to_path_buf());
    }
    current.ancestors().take(7).find(|dir| {
        !excluded(dir) && PROJECT_MARKERS.iter().any(|marker| dir.join(marker).exists())
    }).map(|dir| resolve_dir(dir))
}

/// Structured facts for one root: manifests, package managers, verify
/// commands, and context files present there. Read-only and bounded:
/// fact files over 256 KiB read as empty, and at most eight verify
/// commands are reported, as upstream caps them.
pub(super) fn project_facts_document(root: &Path) -> Value {
    let mut verify: Vec<String> = Vec::new();
    let mut push = |command: String| {
        if !verify.contains(&command) {
            verify.push(command);
        }
    };
    if root.join("scripts/run_tests.sh").is_file() {
        push("scripts/run_tests.sh".to_owned());
    }
    if root.join("package.json").is_file() {
        let scripts = serde_json::from_str::<Value>(&read_small(&root.join("package.json")))
            .ok()
            .and_then(|value| value["scripts"].as_object().cloned())
            .unwrap_or_default();
        let manager = PROJECT_JS_LOCKFILES.iter()
            .find(|(lock, _)| root.join(lock).is_file())
            .map_or("npm", |(_, manager)| manager);
        for target in PROJECT_VERIFY_TARGETS {
            if scripts.contains_key(*target) {
                push(format!("{manager} run {target}"));
            }
        }
    }
    if root.join("pytest.ini").is_file() || read_small(&root.join("pyproject.toml")).contains("[tool.pytest") {
        push("pytest".to_owned());
    }
    let makefile = read_small(&root.join("Makefile"));
    for target in PROJECT_VERIFY_TARGETS {
        let matched = makefile.lines().any(|line| {
            line.strip_prefix(target).is_some_and(|rest| rest.trim_start().starts_with(':'))
        });
        if matched {
            push(format!("make {target}"));
        }
    }
    verify.truncate(8);
    let mut managers: Vec<&str> = Vec::new();
    for (lock, manager) in PROJECT_PY_LOCKFILES.iter().chain(PROJECT_JS_LOCKFILES) {
        if root.join(lock).is_file() && !managers.contains(manager) {
            managers.push(manager);
        }
    }
    json!({
        "root": root.display().to_string(),
        "manifests": PROJECT_MARKERS.iter()
            .filter(|marker| !PROJECT_CONTEXT_FILES.contains(marker) && root.join(marker).is_file())
            .collect::<Vec<_>>(),
        "packageManagers": managers,
        "verifyCommands": verify,
        "contextFiles": PROJECT_CONTEXT_FILES.iter()
            .filter(|file| root.join(file).is_file())
            .collect::<Vec<_>>(),
    })
}

/// `project.facts` for a cwd: `None` outside a workspace.
pub(super) fn project_facts_for(cwd: &Path) -> Option<Value> {
    project_root_for(cwd).map(|root| project_facts_document(&root))
}
