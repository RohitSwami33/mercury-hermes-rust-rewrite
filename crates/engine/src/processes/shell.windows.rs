use anyhow::{Result, bail};
use std::{
    ffi::OsStr,
    path::{Component, Path, PathBuf, Prefix},
};

pub(crate) fn shell() -> Result<PathBuf> {
    let env_roots: Vec<PathBuf> = [
        "ProgramW6432",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "LOCALAPPDATA",
    ]
    .into_iter()
    .filter_map(std::env::var_os)
    .map(PathBuf::from)
    .collect();
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default();
    let drive = system_drive(
        std::env::var_os("SystemDrive").as_deref(),
        std::env::var_os("SystemRoot")
            .or_else(|| std::env::var_os("windir"))
            .as_deref(),
    );
    resolve_git_bash(&env_roots, &path_dirs, &drive)
}

fn system_drive(system_drive: Option<&OsStr>, system_root: Option<&OsStr>) -> PathBuf {
    for value in [system_drive, system_root].into_iter().flatten() {
        if let Some(Component::Prefix(prefix)) = Path::new(value).components().next()
            && let Prefix::Disk(letter) = prefix.kind()
        {
            return PathBuf::from(format!("{}:\\", char::from(letter)));
        }
    }
    PathBuf::from(r"C:\")
}

fn git_bash_from_path_dir(dir: &Path) -> Option<PathBuf> {
    if !dir.is_absolute() {
        return None;
    }
    let name = dir.file_name()?;
    if !name.eq_ignore_ascii_case("cmd") && !name.eq_ignore_ascii_case("bin") {
        return None;
    }
    let root = dir.parent()?;
    let bash = root.join("bin/bash.exe");
    (root.join("cmd/git.exe").is_file() && bash.is_file()).then_some(bash)
}

fn resolve_git_bash(
    env_roots: &[PathBuf],
    path_dirs: &[PathBuf],
    system_drive: &Path,
) -> Result<PathBuf> {
    for root in env_roots.iter().filter(|root| root.is_absolute()) {
        for name in ["Git/bin/bash.exe", "Programs/Git/bin/bash.exe"] {
            let candidate = root.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    for dir in path_dirs {
        if let Some(candidate) = git_bash_from_path_dir(dir) {
            return Ok(candidate);
        }
    }
    for name in [
        "Program Files/Git/bin/bash.exe",
        "Program Files (x86)/Git/bin/bash.exe",
    ] {
        let candidate = system_drive.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!("Local agent commands require Git for Windows Bash")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn system_drive_falls_back_from_env_to_system_root_and_default() {
        assert_eq!(
            system_drive(Some(OsStr::new("D:")), Some(OsStr::new(r"E:\Windows"))),
            PathBuf::from(r"D:\"),
        );
        assert_eq!(
            system_drive(Some(OsStr::new("")), Some(OsStr::new(r"E:\Windows"))),
            PathBuf::from(r"E:\"),
        );
        assert_eq!(
            system_drive(None, Some(OsStr::new(r"D:\Windows"))),
            PathBuf::from(r"D:\"),
        );
        assert_eq!(
            system_drive(
                Some(OsStr::new("relative")),
                Some(OsStr::new(r"F:\Windows"))
            ),
            PathBuf::from(r"F:\"),
        );
        assert_eq!(system_drive(None, None), PathBuf::from(r"C:\"));
    }

    #[test]
    fn relative_roots_and_unrelated_shims_never_shadow_the_drive_install() {
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let root = dir.path();
        let relative = PathBuf::from(root.file_name().unwrap());
        for name in [
            "Git/cmd/git.exe",
            "Git/bin/bash.exe",
            "tools/shims/git.exe",
            "tools/cmd/git.exe",
            "tools/bin/bash.exe",
            "other/bin/bash.exe",
            "drive/Program Files (x86)/Git/bin/bash.exe",
        ] {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"").unwrap();
        }
        let drive = root.join("drive");
        let path = [
            relative.join("Git/cmd"),
            root.join("tools/shims"),
            root.join("other/bin"),
        ];
        assert_eq!(
            resolve_git_bash(&[relative], &path, &drive).unwrap(),
            drive.join("Program Files (x86)/Git/bin/bash.exe")
        );
        let path = [root.join("Git/CmD")];
        assert_eq!(
            resolve_git_bash(&[], &path, &drive).unwrap(),
            root.join("Git/bin/bash.exe")
        );
    }

    #[test]
    fn resolve_git_bash_handles_missing_program_files_env_via_path_and_drive_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let empty_drive = dir.path().join("empty-drive");
        fs::create_dir_all(&empty_drive).unwrap();

        // 1. Env root resolution still works first.
        let env_root = dir.path().join("env-root");
        let env_bash = env_root.join("Git/bin/bash.exe");
        fs::create_dir_all(env_bash.parent().unwrap()).unwrap();
        fs::write(&env_bash, b"").unwrap();
        assert_eq!(
            resolve_git_bash(&[env_root], &[], &empty_drive).unwrap(),
            env_bash
        );

        // 2. PATH entry pointing at Git\cmd resolves sibling bin\bash.exe even when ProgramFiles* are unset.
        let git_root = dir.path().join("custom-git");
        let git_cmd = git_root.join("cmd");
        let git_bin = git_root.join("bin");
        fs::create_dir_all(&git_cmd).unwrap();
        fs::create_dir_all(&git_bin).unwrap();
        fs::write(git_cmd.join("git.exe"), b"").unwrap();
        let path_bash = git_bin.join("bash.exe");
        fs::write(&path_bash, b"").unwrap();
        assert_eq!(
            resolve_git_bash(&[], &[git_cmd.clone()], &empty_drive).unwrap(),
            path_bash,
        );

        // 3. PATH entry pointing at Git\bin resolves bash.exe directly when sibling cmd\git.exe exists.
        assert_eq!(
            resolve_git_bash(&[], &[git_bin.clone()], &empty_drive).unwrap(),
            path_bash,
        );

        // 4. Non-Git bash.exe on PATH (such as WSL System32\bash.exe) or git.exe without bash.exe is ignored.
        let fake_sys32 = dir.path().join("Windows/System32");
        fs::create_dir_all(&fake_sys32).unwrap();
        fs::write(fake_sys32.join("bash.exe"), b"").unwrap();
        let fake_git_only = dir.path().join("git-only/cmd");
        fs::create_dir_all(&fake_git_only).unwrap();
        fs::write(fake_git_only.join("git.exe"), b"").unwrap();
        assert!(resolve_git_bash(&[], &[fake_sys32.clone(), fake_git_only], &empty_drive).is_err());

        // 5. System drive fallback finds Program Files\Git\bin\bash.exe when env_roots and PATH are empty.
        let drive = dir.path().join("drive");
        let drive_bash = drive.join("Program Files/Git/bin/bash.exe");
        fs::create_dir_all(drive_bash.parent().unwrap()).unwrap();
        fs::write(&drive_bash, b"").unwrap();
        assert_eq!(
            resolve_git_bash(&[], &[fake_sys32], &drive).unwrap(),
            drive_bash
        );
    }
}
