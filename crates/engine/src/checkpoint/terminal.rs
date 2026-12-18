use super::*;

const MAX_PATHS: usize = 32;
const MAX_TOTAL: usize = 8 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
struct Item {
    path: PathBuf,
    before: Option<String>,
    after: Option<String>,
    mode: Option<u32>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Group {
    id: String,
    created_at: String,
    workspace: PathBuf,
    identity: String,
    session_id: String,
    turn_index: usize,
    tool_call_id: String,
    state: String,
    items: Vec<Item>,
    restored_files: Vec<PathBuf>,
}
#[derive(Default, Serialize, Deserialize)]
struct Index {
    groups: Vec<Group>,
}
#[derive(Clone, Debug, Serialize)]
pub struct TerminalSummary {
    pub id: String,
    pub created_at: String,
    pub paths: Vec<PathBuf>,
    pub session_id: String,
    pub turn_index: usize,
    pub tool_call_id: String,
    pub state: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct TerminalPlan {
    pub summary: TerminalSummary,
    pub preview: String,
    pub confirmation: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct TerminalRestore {
    pub restored_files: Vec<PathBuf>,
    pub undo_checkpoint_id: Option<String>,
    pub error: Option<String>,
}
#[derive(Debug)]
pub struct TerminalToken {
    pub id: String,
    lease: Option<File>,
    store: Store,
}
impl Drop for TerminalToken {
    fn drop(&mut self) {
        drop(self.lease.take());
        if let Ok(_lock) = self.store.terminal_lock() {
            if let Ok(index) = self.store.terminal_index() {
                if !index
                    .groups
                    .iter()
                    .any(|g| g.id == self.id && g.state == "pending")
                {
                    let _ = fs::remove_file(self.store.root.join(format!("{}.lock", self.id)));
                }
            }
        }
    }
}
impl Group {
    fn summary(&self) -> TerminalSummary {
        TerminalSummary {
            id: self.id.clone(),
            created_at: self.created_at.clone(),
            paths: self.items.iter().map(|i| i.path.clone()).collect(),
            session_id: self.session_id.clone(),
            turn_index: self.turn_index,
            tool_call_id: self.tool_call_id.clone(),
            state: self.state.clone(),
        }
    }
}
fn workspace_identity(dir: &Dir) -> Result<String> {
    let (volume, file) = identity(dir)?.context("Workspace identity unavailable")?;
    Ok(format!("{volume}:{file}"))
}
fn open_identified(path: &Path, expected: &str) -> Result<Dir> {
    let dir = Dir::open_ambient_dir(path, ambient_authority())?;
    ensure!(
        workspace_identity(&dir)? == expected,
        "Workspace was replaced"
    );
    Ok(dir)
}
fn check_target(dir: &Dir, path: &Path) -> Result<()> {
    check_links(dir, path)?;
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        let mut prefix = PathBuf::new();
        for component in path.components() {
            prefix.push(component.as_os_str());
            match dir.symlink_metadata(&prefix) {
                Ok(meta) => ensure!(
                    meta.file_attributes() & 0x400 == 0,
                    "Reparse points are not supported"
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            }
        }
    }
    #[cfg(unix)]
    if let Ok(meta) = dir.symlink_metadata(path) {
        use cap_std::fs::MetadataExt;
        ensure!(meta.nlink() == 1, "Hard-linked files are not supported");
    }
    #[cfg(windows)]
    if let Ok(file) = dir.open(path) {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe {
            GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)?;
        }
        ensure!(
            info.nNumberOfLinks == 1,
            "Hard-linked files are not supported"
        );
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    ensure!(
        dir.metadata(parent)?.is_dir(),
        "Checkpoint parent must already exist"
    );
    Ok(())
}

struct TerminalPathKey {
    parent: String,
    name: String,
    file: Option<(u64, u64)>,
}

impl TerminalPathKey {
    fn conflicts_with(&self, other: &Self, case_sensitive: impl FnOnce() -> Option<bool>) -> bool {
        if self.parent == other.parent && self.name == other.name {
            return true;
        }
        if let (Some(left), Some(right)) = (self.file, other.file) {
            return left == right;
        }
        self.parent == other.parent
            && self.name.to_lowercase() == other.name.to_lowercase()
            && case_sensitive() != Some(true)
    }
}

pub(crate) fn path_identity(dir: &Dir, path: &Path) -> Result<Option<(u64, u64)>> {
    let metadata = match dir.symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt;
        Ok(Some((metadata.dev(), metadata.ino())))
    }
    #[cfg(windows)]
    {
        if metadata.is_dir() {
            return identity(&dir.open_dir(path)?);
        }
        let info = winapi_util::file::information(dir.open(path)?.into_std())?;
        Ok(Some((info.volume_serial_number(), info.file_index())))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = metadata;
        bail!("File identity unavailable")
    }
}

#[cfg(any(target_os = "macos", test))]
fn posix_case_capability(value: i64) -> Option<bool> {
    match value {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

#[cfg(any(windows, test))]
fn windows_case_capability(flags: u32) -> bool {
    // FILE_CS_FLAG_CASE_SENSITIVE_DIR is the low bit of FILE_CASE_SENSITIVE_INFO.
    flags & 1 != 0
}

// Superblock magics from linux/magic.h; libc does not export RAMFS_MAGIC on every Linux target.
#[cfg(any(target_os = "linux", test))]
mod linux_fs {
    pub const TMPFS: u64 = 0x0102_1994;
    pub const RAMFS: u64 = 0x8584_58f6;
    pub const EXT4: u64 = 0xef53;
    pub const F2FS: u64 = 0xf2f5_2010;
    /// FS_CASEFOLD_FL: the directory looks names up case-insensitively.
    pub const CASEFOLD: i32 = 0x4000_0000;
}

/// Case behaviour from the filesystem type. tmpfs and ramfs are always case-sensitive; ext4 and
/// F2FS decide per directory through the casefold inode flag; anything else is unknown.
#[cfg(any(target_os = "linux", test))]
fn linux_case_capability(kind: u64, inode_flags: impl FnOnce() -> Option<i32>) -> Option<bool> {
    match kind {
        linux_fs::TMPFS | linux_fs::RAMFS => Some(true),
        linux_fs::EXT4 | linux_fs::F2FS => inode_flags().map(|flags| flags & linux_fs::CASEFOLD == 0),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn filesystem_kind(dir: &Dir) -> Option<u64> {
    Some(rustix::fs::fstatfs(dir).ok()?.f_type as u64)
}

fn directory_case_capability(dir: &Dir) -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // The descriptor remains open and this query does not modify the directory.
        posix_case_capability(unsafe { libc::fpathconf(dir.as_raw_fd(), libc::_PC_CASE_SENSITIVE) })
    }
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{Mode, OFlags, ioctl_getflags, openat};
        linux_case_capability(filesystem_kind(dir)?, || {
            // An O_PATH descriptor cannot serve ioctl. Reopen the same directory for reading.
            let flags = OFlags::RDONLY
                .union(OFlags::DIRECTORY)
                .union(OFlags::CLOEXEC);
            let readable = openat(dir, ".", flags, Mode::empty()).ok()?;
            Some(ioctl_getflags(readable).ok()?.bits() as i32)
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                FILE_CASE_SENSITIVE_INFO, FileCaseSensitiveInfo, GetFileInformationByHandleEx,
            },
        };
        let mut info = FILE_CASE_SENSITIVE_INFO::default();
        // The borrowed directory handle and typed output buffer outlive this call.
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(dir.as_raw_handle()),
                FileCaseSensitiveInfo,
                (&mut info as *mut FILE_CASE_SENSITIVE_INFO).cast(),
                std::mem::size_of::<FILE_CASE_SENSITIVE_INFO>() as u32,
            )
            .ok()?;
        }
        Some(windows_case_capability(info.Flags))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = dir;
        None
    }
}

fn observed_case_sensitivity(dir: &Dir) -> Option<bool> {
    // Unknown filesystems can still prove their behavior through an existing
    // entry, without creating a probe before command approval.
    for entry in dir.entries().ok()? {
        let entry = entry.ok()?;
        if entry.file_type().ok()?.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let mut alternate = name.as_bytes().to_vec();
        let Some(letter) = alternate.iter_mut().find(|byte| byte.is_ascii_alphabetic()) else {
            continue;
        };
        *letter ^= 0x20;
        let alternate = String::from_utf8(alternate).ok()?;
        let original = path_identity(dir, Path::new(name)).ok()??;
        let other = path_identity(dir, Path::new(&alternate)).ok()?;
        if path_identity(dir, Path::new(name)).ok()? == Some(original) {
            return Some(other != Some(original));
        }
    }
    None
}

impl Store {
    fn terminal_lock(&self) -> Result<File> {
        let path = self.root.join("terminal.lock");
        if let Ok(m) = fs::symlink_metadata(&path) {
            ensure!(m.file_type().is_file(), "Invalid terminal checkpoint lock");
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.lock_exclusive()?;
        Ok(file)
    }
    fn terminal_index(&self) -> Result<Index> {
        let path = self.root.join("terminal.json");
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Index::default()),
            Err(e) => return Err(e.into()),
            Ok(m) => ensure!(
                m.file_type().is_file() && m.len() <= MAX_STORE as u64,
                "Invalid terminal checkpoint index"
            ),
        }
        let bytes = fs::read(path)?;
        ensure!(
            bytes.len() <= MAX_STORE,
            "Terminal checkpoint index is too large"
        );
        Ok(serde_json::from_slice(&bytes)?)
    }
    fn save_terminal(&self, index: &Index) -> Result<()> {
        let bytes = serde_json::to_vec(index)?;
        ensure!(
            bytes.len() <= MAX_STORE,
            "Terminal checkpoint storage is full"
        );
        let mut tmp = NamedTempFile::new_in(&self.root)?;
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.root.join("terminal.json"))?;
        #[cfg(unix)]
        File::open(&self.root)?.sync_all()?;
        Ok(())
    }
    fn terminal_lease(&self, id: &str, create: bool) -> Result<File> {
        ensure!(
            id.starts_with("terminal-")
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "Invalid checkpoint ID"
        );
        let path = self.root.join(format!("{id}.lock"));
        if let Ok(m) = fs::symlink_metadata(&path) {
            ensure!(m.file_type().is_file(), "Invalid checkpoint lease");
        }
        let mut opts = fs::OpenOptions::new();
        opts.read(true).write(true);
        if create {
            opts.create_new(true);
        } else {
            opts.create(true).truncate(false);
        }
        Ok(opts.open(path)?)
    }
    fn reconcile_terminal(&self, index: &mut Index) -> Result<()> {
        for g in &mut index.groups {
            if g.state == "pending" {
                let lease = self.terminal_lease(&g.id, false)?;
                match lease.try_lock_exclusive() {
                    Ok(()) => {
                        g.state = "uncertain".into();
                        drop(lease);
                        let _ = fs::remove_file(self.root.join(format!("{}.lock", g.id)));
                    }
                    Err(e) if e.kind() == fs2::lock_contended_error().kind() => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(())
    }
    pub fn validate_terminal_paths(
        &self,
        workspace: &Path,
        paths: &[PathBuf],
    ) -> Result<Vec<PathBuf>> {
        ensure!(
            !paths.is_empty() && paths.len() <= MAX_PATHS,
            "Select between 1 and 32 files"
        );
        let root = workspace.canonicalize()?;
        ensure!(root.is_dir(), "Workspace unavailable");
        let dir = Dir::open_ambient_dir(&root, ambient_authority())?;
        let _ = workspace_identity(&dir)?;
        let mut seen = Vec::<TerminalPathKey>::new();
        let mut out = Vec::new();
        let mut total = 0usize;
        for p in paths {
            let p = relative(p).context(
                "Select individual workspace files in checkpoint_paths. Omit the field or pass [] when no files need rollback",
            )?;
            ensure!(p.to_str().is_some(), "Checkpoint paths must be UTF-8");
            ensure!(
                !p.components()
                    .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case(".git")),
                "Git metadata is protected"
            );
            let full = root.join(&p);
            let profile = self.root.parent().context("Invalid checkpoint store")?;
            ensure!(
                !full.starts_with(&self.root),
                "Checkpoint storage is protected"
            );
            if full.starts_with(profile) {
                ensure!(
                    root.strip_prefix(profile).ok().is_some_and(|suffix| suffix
                        .components()
                        .any(|c| c.as_os_str() == "workspace")),
                    "Profile state is protected"
                );
            }
            #[cfg(windows)]
            for component in p.components() {
                let name = component.as_os_str().to_string_lossy();
                ensure!(
                    !name.contains(':') && !name.ends_with('.') && !name.ends_with(' '),
                    "Unsupported Windows path"
                );
            }
            check_links(&dir, &p)?;
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                let mut prefix = root.clone();
                for component in p.components() {
                    prefix.push(component.as_os_str());
                    match fs::symlink_metadata(&prefix) {
                        Ok(m) => ensure!(
                            m.file_attributes() & 0x400 == 0,
                            "Reparse points are not supported"
                        ),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            let parent = p.parent().unwrap_or(Path::new("."));
            let parent = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            ensure!(
                dir.metadata(parent)?.is_dir(),
                "Checkpoint parent must already exist"
            );
            #[cfg(unix)]
            if let Ok(meta) = dir.symlink_metadata(&p) {
                use cap_std::fs::MetadataExt;
                ensure!(meta.nlink() == 1, "Hard-linked files are not supported");
            }
            #[cfg(windows)]
            if let Ok(file) = dir.open(&p) {
                use std::os::windows::io::AsRawHandle;
                use windows::Win32::{
                    Foundation::HANDLE,
                    Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
                };
                let mut info = BY_HANDLE_FILE_INFORMATION::default();
                unsafe {
                    GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)?;
                }
                ensure!(
                    info.nNumberOfLinks == 1,
                    "Hard-linked files are not supported"
                );
            }
            let current = read_current(&dir, &p)?;
            total += current.as_ref().map_or(0, String::len);
            ensure!(total <= MAX_TOTAL, "Checkpoint selection is too large");
            let parent = dir.open_dir(parent)?;
            let key = TerminalPathKey {
                parent: workspace_identity(&parent)?,
                name: p.file_name().context("Invalid checkpoint path")?.to_str()
                    .context("Checkpoint paths must be UTF-8")?.to_owned(),
                file: path_identity(&dir, &p)?,
            };
            for previous in &seen {
                let conflict = key.conflicts_with(previous, || {
                    directory_case_capability(&parent).or_else(|| observed_case_sensitivity(&parent))
                });
                ensure!(!conflict, "Duplicate checkpoint path");
            }
            seen.push(key);
            out.push(p);
        }
        Ok(out)
    }
    pub fn begin_terminal(
        &self,
        workspace: &Path,
        session_id: &str,
        turn_index: usize,
        tool_call_id: &str,
        paths: &[PathBuf],
    ) -> Result<TerminalToken> {
        ensure!(
            !session_id.is_empty() && !tool_call_id.is_empty(),
            "Missing checkpoint scope"
        );
        let workspace = workspace.canonicalize()?;
        let paths = self.validate_terminal_paths(&workspace, paths)?;

        let _lock = self.terminal_lock()?;
        let mut index = self.terminal_index()?;
        self.reconcile_terminal(&mut index)?;
        ensure!(
            !index.groups.iter().any(|g| g.workspace == workspace
                && g.state == "pending"
                && g.items.iter().any(|i| paths.contains(&i.path))),
            "A checkpoint for this file is already in progress"
        );
        let dir = Dir::open_ambient_dir(&workspace, ambient_authority())?;
        let identity = workspace_identity(&dir)?;
        let mut items = Vec::new();
        for path in paths {
            check_target(&dir, &path)?;
            let before = read_current(&dir, &path)?;
            #[cfg(unix)]
            let mode = {
                use cap_std::fs::MetadataExt;
                dir.symlink_metadata(&path).ok().map(|m| m.mode())
            };
            #[cfg(not(unix))]
            let mode = None;
            items.push(Item {
                path,
                before,
                after: None,
                mode,
            });
        }
        ensure!(
            index
                .groups
                .iter()
                .filter(|g| matches!(g.state.as_str(), "uncertain" | "partial"))
                .count()
                < self.max,
            "Checkpoint retention is full of uncertain recovery records"
        );
        ensure!(
            index.groups.iter().filter(|g| g.state == "pending").count() < self.max,
            "Checkpoint retention is full of pending writes"
        );
        let id = format!("terminal-{}", identifier());
        let lease = self.terminal_lease(&id, true)?;
        lease.lock_exclusive()?;
        index.groups.push(Group {
            id: id.clone(),
            created_at: stamp(),
            workspace,
            identity,
            session_id: session_id.into(),
            turn_index,
            tool_call_id: tool_call_id.into(),
            state: "pending".into(),
            items,
            restored_files: Vec::new(),
        });
        if let Err(error) = self.save_terminal(&index) {
            drop(lease);
            let _ = fs::remove_file(self.root.join(format!("{id}.lock")));
            return Err(error);
        }
        Ok(TerminalToken {
            id,
            lease: Some(lease),
            store: self.clone(),
        })
    }
    pub fn finish_terminal(&self, token: &TerminalToken) -> Result<Option<TerminalSummary>> {
        let _lock = self.terminal_lock()?;
        let mut index = self.terminal_index()?;
        let pos = index
            .groups
            .iter()
            .position(|g| g.id == token.id)
            .context("Checkpoint not found")?;
        let g = &mut index.groups[pos];
        ensure!(g.state == "pending", "Checkpoint is not pending");
        self.validate_terminal_paths(
            &g.workspace,
            &g.items.iter().map(|item| item.path.clone()).collect::<Vec<_>>(),
        )?;
        let dir = open_identified(&g.workspace, &g.identity)?;
        let mut total = 0;
        for item in &mut g.items {
            check_target(&dir, &item.path)?;
            let after = read_current(&dir, &item.path)?;
            total += after.as_ref().map_or(0, String::len);
            ensure!(total <= MAX_TOTAL, "Checkpoint result is too large");
            item.after = after;
        }
        g.items.retain(|i| i.before != i.after);
        if g.items.is_empty() {
            index.groups.remove(pos);
            self.save_terminal(&index)?;
            return Ok(None);
        }
        g.state = "ready".into();
        let result = g.summary();
        while index
            .groups
            .iter()
            .filter(|g| g.state == "ready" || g.state == "restored")
            .count()
            > self.max
        {
            if let Some(i) = index
                .groups
                .iter()
                .position(|g| (g.state == "ready" || g.state == "restored") && g.id != token.id)
            {
                index.groups.remove(i);
            } else {
                break;
            }
        }
        self.save_terminal(&index)?;
        Ok(Some(result))
    }
    pub fn terminal_list(
        &self,
        workspace: &Path,
        session_id: &str,
    ) -> Result<Vec<TerminalSummary>> {
        let workspace = workspace.canonicalize()?;
        let _lock = self.terminal_lock()?;
        let mut index = self.terminal_index()?;
        self.reconcile_terminal(&mut index)?;
        self.save_terminal(&index)?;
        Ok(index
            .groups
            .iter()
            .rev()
            .filter(|g| g.workspace == workspace && g.session_id == session_id)
            .map(Group::summary)
            .collect())
    }
    pub fn prepare_terminal_restore(
        &self,
        workspace: &Path,
        session_id: &str,
        id: &str,
    ) -> Result<TerminalPlan> {
        let workspace = workspace.canonicalize()?;
        let _lock = self.terminal_lock()?;
        let mut index = self.terminal_index()?;
        self.reconcile_terminal(&mut index)?;
        self.save_terminal(&index)?;
        let g = index
            .groups
            .iter()
            .find(|g| g.id == id && g.workspace == workspace && g.session_id == session_id)
            .context("Checkpoint not found")?;
        let confirmation = if g.state == "ready" {
            self.validate_terminal_paths(
                &workspace,
                &g.items.iter().map(|i| i.path.clone()).collect::<Vec<_>>(),
            )?;
            let dir = open_identified(&workspace, &g.identity)?;
            for item in &g.items {
                check_target(&dir, &item.path)?;
                ensure!(
                    read_current(&dir, &item.path)? == item.after,
                    "File changed after checkpoint"
                );
            }
            Some(hash(&serde_json::to_vec(g)?))
        } else {
            None
        };
        // Bound the complete preview while giving every selected file a share.
        let per_content = 16_000 / (g.items.len().max(1) * 2);
        let show = |content: &Option<String>| -> String {
            match content {
                None => "[missing file]".into(),
                Some(text) if text.is_empty() => "[empty file]".into(),
                Some(text) => {
                    let mut chars = text.chars();
                    let mut shown: String = chars.by_ref().take(per_content).collect();
                    if chars.next().is_some() {
                        shown.push_str("\n[truncated]");
                    }
                    shown
                }
            }
        };
        let mut preview = format!("Checkpoint state: {}\n", g.state);
        if g.state == "partial" {
            preview.push_str(
                "Recorded restored files may be incomplete if recovery was interrupted.\n",
            );
        }
        for item in &g.items {
            preview.push_str(&format!(
                "\n--- {} ---\nCaptured before:\n{}\n",
                item.path.display(),
                show(&item.before)
            ));
            if matches!(g.state.as_str(), "ready" | "restored") {
                preview.push_str(&format!("Captured after:\n{}\n", show(&item.after)));
            } else {
                preview
                    .push_str("After: outcome uncertain; no restore confirmation is available.\n");
            }
        }
        Ok(TerminalPlan {
            summary: g.summary(),
            preview,
            confirmation,
        })
    }
    pub fn restore_terminal(
        &self,
        workspace: &Path,
        session_id: &str,
        id: &str,
        confirmation: &str,
    ) -> Result<TerminalRestore> {
        let workspace = workspace.canonicalize()?;
        let _lock = self.terminal_lock()?;
        let mut index = self.terminal_index()?;
        self.reconcile_terminal(&mut index)?;
        let pos = index
            .groups
            .iter()
            .position(|g| g.id == id && g.workspace == workspace && g.session_id == session_id)
            .context("Checkpoint not found")?;
        let g = index.groups[pos].clone();
        ensure!(
            !index.groups.iter().any(|other| other.workspace == workspace
                && other.state == "pending"
                && other
                    .items
                    .iter()
                    .any(|i| g.items.iter().any(|j| j.path == i.path))),
            "A checkpoint for this file is already in progress"
        );
        ensure!(
            g.state == "ready" && hash(&serde_json::to_vec(&g)?) == confirmation,
            "Checkpoint changed; review again"
        );

        self.validate_terminal_paths(
            &workspace,
            &g.items.iter().map(|i| i.path.clone()).collect::<Vec<_>>(),
        )?;
        let dir = open_identified(&workspace, &g.identity)?;
        for item in &g.items {
            check_target(&dir, &item.path)?;
            ensure!(
                read_current(&dir, &item.path)? == item.after,
                "File changed after checkpoint"
            );
        }
        ensure!(
            index
                .groups
                .iter()
                .filter(|g| matches!(g.state.as_str(), "uncertain" | "partial"))
                .count()
                < self.max,
            "Checkpoint retention is full of uncertain recovery records"
        );
        while index
            .groups
            .iter()
            .filter(|g| matches!(g.state.as_str(), "ready" | "restored"))
            .count()
            > self.max
        {
            if let Some(i) = index.groups.iter().position(|item| {
                item.id != id && matches!(item.state.as_str(), "ready" | "restored")
            }) {
                index.groups.remove(i);
            } else {
                break;
            }
        }
        // Re-find after pruning, as earlier entries may have shifted.
        let pos = index
            .groups
            .iter()
            .position(|item| item.id == id)
            .context("Checkpoint not found")?;
        let undo_id = format!("terminal-{}", identifier());
        let mut undo = g.clone();
        undo.id = undo_id.clone();
        undo.created_at = stamp();
        undo.state = "uncertain".into();
        undo.restored_files.clear();
        for item in &mut undo.items {
            std::mem::swap(&mut item.before, &mut item.after);
        }
        index.groups[pos].state = "partial".into();
        index.groups.push(undo);
        self.save_terminal(&index)?;
        let mut restored = Vec::new();
        let mut error = None;
        for item in &g.items {
            let expected = item.after.as_ref().map(|s| hash(s.as_bytes()));
            let result = (|| -> Result<()> {
                match &item.before {
                    Some(before) => {
                        atomic_write(&dir, &item.path, before, item.mode, expected.as_deref())?
                    }
                    None => {
                        let parent = open_parent(&dir, &item.path)?;
                        let name = item.path.file_name().context("Invalid path")?;
                        verify_current(&parent, Path::new(name), expected.as_deref())?;
                        parent.remove_file(name)?;
                    }
                }
                Ok(())
            })();
            match result {
                Ok(()) => {
                    restored.push(item.path.clone());
                    index.groups[pos].restored_files = restored.clone();
                    if let Err(e) = self.save_terminal(&index) {
                        error = Some(format!("Could not record restore progress: {e:#}"));
                        break;
                    }
                }
                Err(e) => {
                    error = Some(format!("{e:#}"));
                    break;
                }
            }
        }
        if error.is_some() && !restored.is_empty() {
            let verified = g
                .items
                .iter()
                .filter(|item| restored.contains(&item.path))
                .all(|item| {
                    read_current(&dir, &item.path).is_ok_and(|current| current == item.before)
                });
            if verified {
                if let Some(undo) = index.groups.iter_mut().find(|u| u.id == undo_id) {
                    undo.items.retain(|item| restored.contains(&item.path));
                    undo.state = "ready".into();
                }
                if let Err(e) = self.save_terminal(&index) {
                    error = Some(format!(
                        "{}; could not record partial undo: {e:#}",
                        error.unwrap_or_default()
                    ));
                }
            }
        }
        if error.is_none() {
            index.groups[pos].state = "restored".into();
            if let Some(undo) = index.groups.iter_mut().find(|u| u.id == undo_id) {
                undo.state = "ready".into();
            }
            while index
                .groups
                .iter()
                .filter(|g| matches!(g.state.as_str(), "ready" | "restored"))
                .count()
                > self.max
            {
                if let Some(i) = index.groups.iter().position(|g| {
                    g.id != undo_id && matches!(g.state.as_str(), "ready" | "restored")
                }) {
                    index.groups.remove(i);
                } else {
                    break;
                }
            }
            if let Err(e) = self.save_terminal(&index) {
                error = Some(format!("Could not finalize restore: {e:#}"));
            }
        }
        Ok(TerminalRestore {
            restored_files: restored,
            undo_checkpoint_id: Some(undo_id),
            error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case_fixture() -> Result<(tempfile::TempDir, PathBuf, Store)> {
        let base = tempfile::tempdir()?;
        let profile = base.path().join("profile");
        let workspace = base.path().join("workspace");
        fs::create_dir(&profile)?;
        fs::create_dir(&workspace)?;
        let store = Store::open(&profile, 10)?;
        Ok((base, workspace, store))
    }

    #[test]
    fn path_identity_distinguishes_files_absence_and_lookup_errors() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = Dir::open_ambient_dir(temp.path(), ambient_authority())?;
        dir.write("first", b"")?;
        dir.write("second", b"")?;
        let first = path_identity(&dir, Path::new("first"))?.context("missing file identity")?;
        assert_eq!(path_identity(&dir, Path::new("first"))?, Some(first));
        assert_ne!(path_identity(&dir, Path::new("second"))?, Some(first));
        assert_eq!(path_identity(&dir, Path::new("absent"))?, None);
        assert!(path_identity(&dir, Path::new("invalid\0name")).is_err());
        Ok(())
    }

    #[test]
    fn decodes_native_directory_case_reports() {
        for (value, expected) in [(-1, None), (0, Some(false)), (1, Some(true)), (2, None)] {
            assert_eq!(posix_case_capability(value), expected);
        }
        for (flags, sensitive) in [(0, false), (1, true), (2, false), (3, true)] {
            assert_eq!(windows_case_capability(flags), sensitive);
        }
    }

    #[test]
    fn unknown_directory_uses_an_existing_entry_as_a_case_witness() -> Result<()> {
        for (name, alternate) in [("Upper", "upper"), ("lower", "Lower")] {
            let temp = tempfile::tempdir()?;
            let dir = Dir::open_ambient_dir(temp.path(), ambient_authority())?;
            assert_eq!(observed_case_sensitivity(&dir), None);
            dir.write(name, b"witness")?;
            assert_eq!(
                observed_case_sensitivity(&dir),
                Some(!temp.path().join(alternate).exists())
            );
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unclassified_filesystem_has_no_declared_case_capability() -> Result<()> {
        if Path::new("/proc/self").is_dir() {
            let proc = Dir::open_ambient_dir("/proc/self", ambient_authority())?;
            assert_eq!(directory_case_capability(&proc), None);
        }
        Ok(())
    }

    #[test]
    fn terminal_aliases_use_file_identity_before_ambiguous_case_spelling() {
        let key = |parent: &str, name: &str, file: Option<(u64, u64)>| TerminalPathKey {
            parent: parent.into(),
            name: name.into(),
            file,
        };
        let one = Some((1, 2));
        let two = Some((1, 3));
        let original = key("root", "Note", one);
        for (other, capability, conflict) in [
            (key("elsewhere", "alias", one), Some(true), true),
            (key("root", "Note", two), Some(true), true),
            (key("root", "note", two), None, false),
            (key("root", "other", None), None, false),
            (key("elsewhere", "Note", None), None, false),
            (key("root", "note", None), None, true),
            (key("root", "note", None), Some(false), true),
            (key("root", "note", None), Some(true), false),
        ] {
            assert_eq!(original.conflicts_with(&other, || capability), conflict);
            assert_eq!(other.conflicts_with(&original, || capability), conflict);
        }
    }

    #[test]
    fn linux_filesystems_map_to_case_behaviour() {
        use linux_fs::*;
        let unreachable = || -> Option<i32> { panic!("tmpfs and ramfs need no inode flags") };
        assert_eq!(linux_case_capability(TMPFS, unreachable), Some(true));
        assert_eq!(linux_case_capability(RAMFS, unreachable), Some(true));
        for kind in [EXT4, F2FS] {
            assert_eq!(linux_case_capability(kind, || Some(0)), Some(true));
            assert_eq!(linux_case_capability(kind, || Some(CASEFOLD | 1)), Some(false));
            assert_eq!(linux_case_capability(kind, || Some(!CASEFOLD)), Some(true));
            assert_eq!(linux_case_capability(kind, || None), None, "unreadable flags stay unknown");
        }
        assert_eq!(linux_case_capability(0x9123_683e, || Some(0)), None, "btrfs is not assumed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_directories_report_what_lookup_actually_does() -> Result<()> {
        for base in [PathBuf::from("/dev/shm"), std::env::temp_dir()] {
            if !base.is_dir() {
                continue;
            }
            let temp = tempfile::tempdir_in(&base)?;
            let dir = Dir::open_ambient_dir(temp.path(), ambient_authority())?;
            let kind = filesystem_kind(&dir);
            let reported = directory_case_capability(&dir);
            fs::write(temp.path().join("probe"), "")?;
            let distinct = !temp.path().join("PROBE").exists();
            if base == Path::new("/dev/shm") {
                assert_eq!(kind, Some(linux_fs::TMPFS), "/dev/shm is tmpfs");
            }
            if matches!(kind, Some(linux_fs::TMPFS | linux_fs::RAMFS | linux_fs::EXT4 | linux_fs::F2FS)) {
                assert_eq!(reported, Some(distinct), "{base:?} kind {kind:x?}");
            }
        }
        Ok(())
    }

    #[test]
    fn existing_case_distinct_files_follow_the_filesystem_and_restore_separately() -> Result<()> {
        let (_base, workspace, store) = case_fixture()?;
        let upper = workspace.join("Case.txt");
        let lower = workspace.join("case.txt");
        fs::write(&upper, "upper before")?;
        let distinct = match fs::OpenOptions::new().write(true).create_new(true).open(&lower) {
            Ok(mut file) => {
                file.write_all(b"lower before")?;
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error.into()),
        };
        let paths = vec![PathBuf::from("Case.txt"), PathBuf::from("case.txt")];
        if !distinct {
            assert!(store.begin_terminal(&workspace, "session", 0, "call", &paths).is_err());
            assert_eq!(fs::read_to_string(&upper)?, "upper before");
            return Ok(());
        }

        let token = store.begin_terminal(&workspace, "session", 0, "call", &paths)?;
        fs::write(&upper, "upper after")?;
        fs::write(&lower, "lower after")?;
        let saved = store.finish_terminal(&token)?.context("Missing changed files")?;
        let plan = store.prepare_terminal_restore(&workspace, "session", &saved.id)?;
        let restored = store.restore_terminal(
            &workspace,
            "session",
            &saved.id,
            plan.confirmation.as_deref().context("Missing confirmation")?,
        )?;
        assert!(restored.error.is_none());
        assert_eq!(restored.restored_files.len(), 2);
        assert_eq!(fs::read_to_string(&upper)?, "upper before");
        assert_eq!(fs::read_to_string(&lower)?, "lower before");
        Ok(())
    }

    #[test]
    fn new_case_distinct_files_use_read_only_directory_evidence() -> Result<()> {
        let (_base, workspace, store) = case_fixture()?;
        fs::write(workspace.join("CaseWitness"), "unchanged")?;
        let distinct = !workspace.join("caseWitness").exists();
        let paths = vec![PathBuf::from("New.txt"), PathBuf::from("new.txt")];
        let before = fs::read_dir(&workspace)?.count();
        let validation = store.validate_terminal_paths(&workspace, &paths);
        assert_eq!(fs::read_dir(&workspace)?.count(), before);
        if !distinct {
            assert!(validation.is_err());
            assert!(!workspace.join("New.txt").exists());
            return Ok(());
        }
        assert_eq!(validation?, paths);
        let token = store.begin_terminal(&workspace, "session", 0, "call", &paths)?;
        fs::write(workspace.join("New.txt"), "upper")?;
        fs::write(workspace.join("new.txt"), "lower")?;
        let saved = store.finish_terminal(&token)?.context("Missing new files")?;
        let plan = store.prepare_terminal_restore(&workspace, "session", &saved.id)?;
        let restored = store.restore_terminal(
            &workspace,
            "session",
            &saved.id,
            plan.confirmation.as_deref().context("Missing confirmation")?,
        )?;
        assert!(restored.error.is_none());
        assert_eq!(restored.restored_files.len(), 2);
        assert!(!workspace.join("New.txt").exists());
        assert!(!workspace.join("new.txt").exists());
        assert_eq!(fs::read_to_string(workspace.join("CaseWitness"))?, "unchanged");
        Ok(())
    }

    #[test]
    fn existing_and_new_case_variants_follow_actual_lookup() -> Result<()> {
        let (_base, workspace, store) = case_fixture()?;
        fs::write(workspace.join("Existing.txt"), "before")?;
        let distinct = !workspace.join("existing.txt").exists();
        let paths = vec![PathBuf::from("Existing.txt"), PathBuf::from("existing.txt")];
        assert_eq!(store.validate_terminal_paths(&workspace, &paths).is_ok(), distinct);
        assert_eq!(fs::read_dir(&workspace)?.count(), 1);
        assert_eq!(fs::read_to_string(workspace.join("Existing.txt"))?, "before");
        Ok(())
    }

    #[test]
    fn case_variant_parent_directories_use_directory_identity() -> Result<()> {
        let (_base, workspace, store) = case_fixture()?;
        fs::create_dir(workspace.join("Parts"))?;
        let distinct = match fs::create_dir(workspace.join("parts")) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error.into()),
        };
        let paths = vec![PathBuf::from("Parts/new.txt"), PathBuf::from("parts/new.txt")];
        assert_eq!(store.validate_terminal_paths(&workspace, &paths).is_ok(), distinct);
        assert_eq!(fs::read_dir(workspace.join("Parts"))?.count(), 0);
        Ok(())
    }

    #[test]
    fn empty_directory_validation_keeps_aliases_protected_without_probe_files() -> Result<()> {
        let (_base, workspace, store) = case_fixture()?;
        let aliases = vec![PathBuf::from("New.txt"), PathBuf::from("new.txt")];
        let accepted = store.validate_terminal_paths(&workspace, &aliases).is_ok();
        let duplicates = vec![PathBuf::from("new.txt"), PathBuf::from("./new.txt")];
        assert!(store.validate_terminal_paths(&workspace, &duplicates).is_err());
        assert_eq!(fs::read_dir(&workspace)?.count(), 0);
        fs::write(workspace.join("New.txt"), "upper")?;
        let distinct = match fs::OpenOptions::new().write(true).create_new(true)
            .open(workspace.join("new.txt"))
        {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error.into()),
        };
        assert!(!accepted || distinct, "Validation must not admit two names for one new file");
        Ok(())
    }

    #[test]
    fn deleting_case_distinct_files_can_restore_them_into_an_empty_directory() -> Result<()> {
        let (_base, workspace, store) = case_fixture()?;
        let upper = workspace.join("Case.txt");
        let lower = workspace.join("case.txt");
        fs::write(&upper, "upper before")?;
        match fs::OpenOptions::new().write(true).create_new(true).open(&lower) {
            Ok(mut file) => file.write_all(b"lower before")?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                assert!(store.validate_terminal_paths(
                    &workspace,
                    &[PathBuf::from("Case.txt"), PathBuf::from("case.txt")],
                ).is_err());
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        }
        let directory = Dir::open_ambient_dir(&workspace, ambient_authority())?;
        // Empty directories on unrecognized filesystems remain conservative.
        if directory_case_capability(&directory) != Some(true) {
            return Ok(());
        }
        let token = store.begin_terminal(
            &workspace,
            "session",
            0,
            "call",
            &[PathBuf::from("Case.txt"), PathBuf::from("case.txt")],
        )?;
        fs::remove_file(&upper)?;
        fs::remove_file(&lower)?;
        assert_eq!(fs::read_dir(&workspace)?.count(), 0);
        let saved = store.finish_terminal(&token)?.context("Missing deleted files")?;
        let plan = store.prepare_terminal_restore(&workspace, "session", &saved.id)?;
        let result = store.restore_terminal(
            &workspace,
            "session",
            &saved.id,
            plan.confirmation.as_deref().context("Missing confirmation")?,
        )?;
        assert!(result.error.is_none());
        assert_eq!(result.restored_files.len(), 2);
        assert_eq!(fs::read_to_string(&upper)?, "upper before");
        assert_eq!(fs::read_to_string(&lower)?, "lower before");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn terminal_restore_and_undo_preserve_permissions_changed_after_review() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let (_base, workspace, store) = case_fixture()?;
        let path = workspace.join("script.sh");
        fs::write(&path, "before")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        let token = store.begin_terminal(
            &workspace,
            "session",
            0,
            "call",
            &[PathBuf::from("script.sh")],
        )?;
        fs::write(&path, "after")?;
        let saved = store.finish_terminal(&token)?.context("Missing changed file")?;
        let plan = store.prepare_terminal_restore(&workspace, "session", &saved.id)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        let result = store.restore_terminal(
            &workspace,
            "session",
            &saved.id,
            plan.confirmation.as_deref().context("Missing confirmation")?,
        )?;
        assert!(result.error.is_none());
        assert_eq!(fs::read_to_string(&path)?, "before");
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o755);
        let undo = result.undo_checkpoint_id.context("Missing undo checkpoint")?;
        let plan = store.prepare_terminal_restore(&workspace, "session", &undo)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        let result = store.restore_terminal(
            &workspace,
            "session",
            &undo,
            plan.confirmation.as_deref().context("Missing confirmation")?,
        )?;
        assert!(result.error.is_none());
        assert_eq!(fs::read_to_string(&path)?, "after");
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o700);
        Ok(())
    }

    #[test]
    fn grouped_restore_conflict_and_interruption() -> Result<()> {
        let base = tempfile::tempdir()?;
        let profile = base.path().join("profile");
        let workspace = base.path().join("workspace");
        fs::create_dir(&profile)?;
        fs::create_dir(&workspace)?;
        fs::write(workspace.join("one"), "old")?;
        fs::write(workspace.join("two"), "delete")?;
        let store = Store::open(&profile, 10)?;
        let paths = vec![PathBuf::from("one"), PathBuf::from("two")];
        let token = store.begin_terminal(&workspace, "session", 2, "call", &paths)?;
        fs::write(workspace.join("one"), "new")?;
        fs::remove_file(workspace.join("two"))?;
        let summary = store.finish_terminal(&token)?.unwrap();
        assert_eq!(summary.paths.len(), 2);
        let plan = store.prepare_terminal_restore(&workspace, "session", &summary.id)?;
        assert!(plan.preview.contains("old") && plan.preview.contains("new"));
        assert!(plan.preview.contains("[missing file]"));
        fs::write(workspace.join("one"), "later")?;
        assert!(
            store
                .restore_terminal(
                    &workspace,
                    "session",
                    &summary.id,
                    plan.confirmation.as_deref().unwrap()
                )
                .is_err()
        );
        fs::write(workspace.join("one"), "new")?;
        let result = store.restore_terminal(
            &workspace,
            "session",
            &summary.id,
            plan.confirmation.as_deref().unwrap(),
        )?;
        assert_eq!(result.restored_files.len(), 2);
        assert!(result.error.is_none());
        assert_eq!(fs::read_to_string(workspace.join("one"))?, "old");
        assert_eq!(fs::read_to_string(workspace.join("two"))?, "delete");
        let token = store.begin_terminal(&workspace, "session", 3, "call2", &paths)?;
        let interrupted_id = token.id.clone();
        drop(token);
        let uncertain = store.prepare_terminal_restore(&workspace, "session", &interrupted_id)?;
        assert!(uncertain.confirmation.is_none());
        assert!(uncertain.preview.contains("old"));
        assert_eq!(
            store.terminal_list(&workspace, "session")?[0].state,
            "uncertain"
        );
        Ok(())
    }
}
