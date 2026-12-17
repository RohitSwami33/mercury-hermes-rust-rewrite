use super::*;
use std::fs;

/// A user home, a stock home, a Mercury data root and a chat folder, all in one temporary folder.
struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    homes: Homes,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // Resolved, and plain on Windows, as `check` returns a path.
        let root = unprefixed(dir.path().canonicalize().unwrap());
        for folder in ["home", "stock", "native/sessions/chat/workspace"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        let homes = Homes { users: vec![root.join("home")], stock: vec![root.join("stock")], native: vec![root.join("native")] };
        Self { _dir: dir, root, homes }
    }
    fn workspace(&self) -> PathBuf {
        self.root.join("native/sessions/chat/workspace")
    }
    /// Write `relative` under the fixture root and return its full path.
    fn file(&self, relative: &str) -> PathBuf {
        let path = self.root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"fixture").unwrap();
        path
    }
    fn check(&self, value: &str) -> Result<PathBuf, String> {
        check(value, &self.workspace(), &self.homes)
    }
}

#[test]
fn an_ordinary_file_in_the_chat_folder_or_elsewhere_is_allowed() {
    let fixture = Fixture::new();
    let report = fixture.file("native/sessions/chat/workspace/out/report.md");
    assert_eq!(fixture.check("./out/report.md").unwrap(), report);
    assert_eq!(fixture.check(&report.to_string_lossy()).unwrap(), report);
    let elsewhere = fixture.file("tmp/render.png");
    assert_eq!(fixture.check(&elsewhere.to_string_lossy()).unwrap(), elsewhere);
    let url = Url::from_file_path(&elsewhere).unwrap();
    assert_eq!(fixture.check(url.as_str()).unwrap(), elsewhere);
    assert_eq!(fixture.check("~/notes.txt").unwrap_err(), tr("The file does not exist. It may have been deleted or moved, or it lives on another machine."));
    fixture.file("home/notes.txt");
    assert_eq!(fixture.check("~/notes.txt").unwrap(), fixture.root.join("home/notes.txt"));
}

#[test]
fn profiles_that_cannot_be_listed_block_every_file_and_a_home_without_profiles_does_not() {
    let fixture = Fixture::new();
    let report = fixture.file("native/sessions/chat/workspace/report.md");
    assert_eq!(fixture.check("./report.md").unwrap(), report, "a home without a profiles folder has no profiles");
    for home in ["native", "stock"] {
        // A regular file where the folder belongs cannot be listed on any platform.
        let profiles = fixture.file(&format!("{home}/profiles"));
        assert_eq!(fixture.check("./report.md").unwrap_err(), UNCHECKED, "{home}");
        fs::remove_file(&profiles).unwrap();
        fs::create_dir(&profiles).unwrap();
        assert_eq!(fixture.check("./report.md").unwrap(), report, "{home}: an empty profiles folder");
    }
}

#[test]
fn a_folder_and_a_missing_file_are_refused() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.workspace().join("out")).unwrap();
    assert_eq!(fixture.check("./out").unwrap_err(), "The path points to a folder, not a file.");
    assert_eq!(fixture.check("./out/missing.md").unwrap_err(), "The file does not exist. It may have been deleted or moved, or it lives on another machine.");
}

#[test]
fn ssh_keys_aws_credentials_and_home_configuration_are_refused() {
    let fixture = Fixture::new();
    fixture.file("home/.ssh/id_ed25519");
    fixture.file("home/.aws/credentials");
    fixture.file("home/.aws/config.txt");
    fixture.file("home/.config/tool/settings.txt");
    fixture.file("home/.bashrc");
    assert_eq!(fixture.check("~/.ssh/id_ed25519").unwrap_err(), "SSH key/config files are blocked.");
    assert_eq!(fixture.check("~/.aws/credentials").unwrap_err(), "AWS credential files are blocked.");
    // The home folder list covers the rest of the folder, and the engine's reference list its own entries.
    assert_eq!(fixture.check("~/.aws/config.txt").unwrap_err(), HOME_FOLDER);
    assert_eq!(fixture.check("~/.config/tool/settings.txt").unwrap_err(), HOME_FOLDER);
    assert_eq!(fixture.check("~/.bashrc").unwrap_err(), HOME_FOLDER);
    // A stock profile's own tool home is a home too.
    fixture.file("stock/profiles/work/home/.kube/config");
    assert_eq!(fixture.check(&fixture.root.join("stock/profiles/work/home/.kube/config").to_string_lossy()).unwrap_err(), HOME_FOLDER);
}

#[test]
fn env_files_are_refused_and_their_documented_shapes_are_allowed() {
    let fixture = Fixture::new();
    for name in [".env", ".ENV", ".env.local", ".env.production", ".envrc", ".env.custom"] {
        fixture.file(&format!("native/sessions/chat/workspace/{name}"));
        assert!(fixture.check(&format!("./{name}")).is_err(), "{name}");
    }
    assert_eq!(fixture.check("./.env").unwrap_err(), ".env files are blocked because they commonly contain secrets.");
    for name in [".env.example", ".env.sample", ".env.template", ".env.dist", "env.txt"] {
        fixture.file(&format!("native/sessions/chat/workspace/{name}"));
        assert!(fixture.check(&format!("./{name}")).is_ok(), "{name}");
    }
}

#[test]
fn key_material_is_refused_by_name_anywhere() {
    for (path, refused) in [
        ("/work/id_rsa", true),
        ("/work/id_ed25519.old", true),
        ("/work/id_rsa.pub", false),
        ("/work/id_rsa.", false),
        ("/work/id_rsa_notes.txt", false),
        ("/work/cert.pem", true),
        ("/work/vault.kdbx", true),
        ("/work/.pem", false),
        ("/work/cert.txt", false),
        ("/work/.npmrc", true),
        ("/work/npmrc.txt", false),
        ("/work/.gnupg/pubring.kbx", true),
        ("/work/gnupg/pubring.kbx", false),
        ("/work/aws/credentials", false),
    ] {
        assert_eq!(named(path).is_some(), refused, "{path}");
    }
}

#[test]
fn mercury_and_stock_credential_stores_are_refused_but_chats_are_not() {
    let fixture = Fixture::new();
    let stores = [
        "native/gateway.token",
        "native/profiles/work/gateway.token",
        "native/messaging-secrets/discord.secret",
        "native/providers/endpoints.json",
        "stock/auth.json",
        "stock/profiles/work/auth.json",
        "stock/sessions/chat/transcript.json",
        "stock/vault/key.bin",
    ];
    for store in stores {
        let path = fixture.file(store);
        assert_eq!(fixture.check(&path.to_string_lossy()).unwrap_err(), STORE, "{store}");
    }
    // Mercury keeps chats in `sessions/`, which only the stock layout treats as a store.
    let chat = fixture.file("native/sessions/chat/workspace/notes.md");
    assert_eq!(fixture.check(&chat.to_string_lossy()).unwrap(), chat);
    let token = fixture.file("work/gateway.token");
    assert_eq!(fixture.check(&token.to_string_lossy()).unwrap(), token);
}

#[cfg(unix)]
#[test]
fn a_link_to_an_ssh_key_or_a_linked_store_is_refused() {
    let fixture = Fixture::new();
    let key = fixture.file("home/.ssh/id_ed25519");
    std::os::unix::fs::symlink(&key, fixture.workspace().join("notes.txt")).unwrap();
    assert_eq!(fixture.check("./notes.txt").unwrap_err(), "SSH key/config files are blocked.");
    // A store linked out of its home is refused where it really lives.
    let moved = fixture.file("elsewhere/auth-store.json");
    std::os::unix::fs::symlink(&moved, fixture.root.join("stock/auth.json")).unwrap();
    assert_eq!(fixture.check(&moved.to_string_lossy()).unwrap_err(), STORE);
    let ordinary = fixture.file("elsewhere/picture.png");
    std::os::unix::fs::symlink(&ordinary, fixture.workspace().join("picture.png")).unwrap();
    assert_eq!(fixture.check("./picture.png").unwrap(), ordinary);
    // A link is refused by its own name too, whatever it points at.
    std::os::unix::fs::symlink(&ordinary, fixture.workspace().join(".env")).unwrap();
    assert_eq!(fixture.check("./.env").unwrap_err(), ".env files are blocked because they commonly contain secrets.");
}

#[test]
fn a_relative_path_that_climbs_into_a_sensitive_folder_is_refused() {
    let fixture = Fixture::new();
    fixture.file("home/.ssh/config");
    fixture.file("home/shared/report.md");
    assert_eq!(fixture.check("../../../../home/.ssh/config").unwrap_err(), "SSH key/config files are blocked.");
    assert_eq!(fixture.check("../../../../home/shared/report.md").unwrap(), fixture.root.join("home/shared/report.md"));
}

#[test]
fn a_refused_path_is_refused_as_written_whether_or_not_the_file_exists() {
    let fixture = Fixture::new();
    // None of these exist. The answer is the rule, so it does not say whether a secret is there.
    assert_eq!(fixture.check("./.env").unwrap_err(), ".env files are blocked because they commonly contain secrets.");
    assert_eq!(fixture.check("~/.ssh/id_ed25519").unwrap_err(), "SSH key/config files are blocked.");
    assert_eq!(fixture.check("./out/../../../../../stock/auth.json").unwrap_err(), STORE);
    fixture.file("stock/vault/key.bin");
    assert_eq!(fixture.check(&fixture.root.join("stock/vault/missing.bin").to_string_lossy()).unwrap_err(), STORE);
    assert_eq!(fixture.check("./out/../notes.md").unwrap_err(), "The file does not exist. It may have been deleted or moved, or it lives on another machine.");
}

#[test]
fn dots_are_taken_out_of_a_written_path_without_the_disk() {
    assert_eq!(lexical(Path::new("/work/./chat/out/../../notes/./report.md")), Path::new("/work/notes/report.md"));
    assert_eq!(lexical(Path::new("./out/../report.md")), Path::new("report.md"));
}

#[test]
fn windows_device_and_network_paths_are_refused_as_text() {
    for (text, reason) in [
        (r"\\server\share\x", Some("Network paths are not allowed.")),
        ("//server/share/x", Some("Network paths are not allowed.")),
        (r"\\?\C:\x", Some("Windows device paths are not allowed.")),
        (r"\\.\PhysicalDrive0", Some("Windows device paths are not allowed.")),
        (r"\\.\pipe\name", Some("Windows device paths are not allowed.")),
        (r"C:\GLOBALROOT\Device\HarddiskVolume1\x", Some("Windows device paths are not allowed.")),
        ("bad\0path", Some("The file path is invalid.")),
        (r"C:\Users\me\report.md", None),
        ("/tmp/report.md", None),
        ("./report.md", None),
    ] {
        assert_eq!(syntax(text).err(), reason, "{text}");
    }
    let fixture = Fixture::new();
    assert_eq!(fixture.check(r"\\server\share\x").unwrap_err(), "Network paths are not allowed.");
    assert_eq!(fixture.check(r"\\?\C:\x").unwrap_err(), "Windows device paths are not allowed.");
    assert_eq!(fixture.check(r"\\.\PhysicalDrive0").unwrap_err(), "Windows device paths are not allowed.");
}

#[test]
fn a_resolved_windows_path_loses_its_prefix_but_a_share_stays_a_share() {
    assert_eq!(plain(r"\\?\C:\Users\me\x.png"), r"C:\Users\me\x.png");
    assert_eq!(plain(r"\\?\UNC\server\share\x"), r"\\server\share\x");
    assert_eq!(plain(r"\\?\Volume{1234}\x"), r"\\?\Volume{1234}\x");
    assert_eq!(plain("/tmp/x.png"), "/tmp/x.png");
    assert!(syntax(&plain(r"\\?\UNC\server\share\x")).is_err());
    assert!(syntax(&plain(r"\\?\C:\Users\me\x.png")).is_ok());
    assert_eq!(key(Path::new(r"\\?\C:\Users\Me\.SSH\")), "c:/users/me/.ssh");
}

#[test]
fn a_relative_file_under_a_resolved_windows_chat_folder_is_not_a_device_path() {
    let resolved = Path::new(r"\\?\C:\Users\me\work");
    assert_eq!(requested("./out/report.md", resolved, None).unwrap(), Path::new(r"C:\Users\me\work").join("./out/report.md"));
    // The model's own text still cannot name a device or a share, and a chat folder on a share stays one.
    assert_eq!(requested(r"\\?\C:\Users\me\secret.txt", resolved, None).unwrap_err(), "Windows device paths are not allowed.");
    assert_eq!(requested(r"\\server\share\x", resolved, None).unwrap_err(), "Network paths are not allowed.");
    assert_eq!(requested("./x", Path::new(r"\\?\UNC\server\share\work"), None).unwrap_err(), "Network paths are not allowed.");
}

#[cfg(not(windows))]
#[test]
fn a_drive_path_off_windows_names_another_machine() {
    assert_eq!(requested(r"C:\Users\me\x.png", Path::new("/work"), None).unwrap_err(), "This artifact belongs to a Windows filesystem");
    assert_eq!(requested("C:", Path::new("/work"), None).unwrap(), Path::new("/work/C:"));
}

#[test]
fn system_folders_are_refused_unless_they_are_the_home() {
    let homes = |home: &str| Homes { users: vec![PathBuf::from(home)], stock: vec![], native: vec![] };
    let elsewhere = homes("/nonexistent/fixture-home").refused().unwrap();
    for path in ["/etc/passwd", "/proc/self/environ", "/var/log/syslog", "/root/notes.txt"] {
        assert_eq!(refuse(Path::new(path), &elsewhere).unwrap_err(), SYSTEM_FILE, "{path}");
    }
    assert!(refuse(Path::new("/var/tmp/notes.txt"), &elsewhere).is_ok());
    assert!(refuse(Path::new("/etcetera/notes.txt"), &elsewhere).is_ok());
    // A desktop run as root still opens its own files, but not its credentials.
    let root = homes("/root").refused().unwrap();
    assert!(refuse(Path::new("/root/notes.txt"), &root).is_ok());
    assert_eq!(refuse(Path::new("/root/.docker/config.json"), &root).unwrap_err(), HOME_FOLDER);
}

#[test]
fn a_web_address_or_inline_image_is_not_a_local_file() {
    for value in ["https://example.com/a.png", "http://example.com/a.png", "data:image/png;base64,AAAA"] {
        assert_eq!(requested(value, Path::new("/work"), None).unwrap_err(), "This artifact is not a local file");
    }
    assert_eq!(requested("~/x.png", Path::new("/work"), None).unwrap_err(), "Could not find your home directory");
}
