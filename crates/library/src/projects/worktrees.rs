//! Read Git's on-disk worktree links without invoking Git or loading repo config.
use super::{Library, Path, PathBuf, Project, Result, folder_path, path_depth, path_within};
use std::fs;
use std::io::{ErrorKind, Read};

impl Library {
    /// Prefer the deepest attached folder. Only a checkout with no direct
    /// owner can inherit the project covering its main repository.
    pub fn project_for_cwd(&self, cwd: &Path) -> Result<Option<Project>> {
        if cwd.as_os_str().is_empty() {
            return Ok(None);
        }
        let cwd = folder_path(cwd)?;
        let projects = self.projects()?;
        let owner = covering_project(&projects, &cwd).or_else(|| {
            let main = main_checkout(&cwd)?;
            covering_project(&projects, &main)
        });
        Ok(owner.cloned())
    }
}

fn covering_project<'a>(projects: &'a [Project], path: &Path) -> Option<&'a Project> {
    projects
        .iter()
        .filter_map(|project| {
            let depth = project
                .folder_list()
                .into_iter()
                .filter_map(|folder| folder_path(&folder.path).ok())
                .filter(|root| path_within(root, path))
                .map(|root| path_depth(&root))
                .max()?;
            Some((depth, project))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, project)| project)
}

fn main_checkout(cwd: &Path) -> Option<PathBuf> {
    if !cwd.is_dir() {
        return None;
    }
    for root in cwd.ancestors() {
        let marker = root.join(".git");
        // Only a missing marker allows searching the parent. The link reader
        // rejects directories and links, including a broken nested repo.
        match fs::symlink_metadata(&marker) {
            Ok(_) => return linked_main(&marker),
            Err(error) => match error.kind() {
                ErrorKind::NotFound => continue,
                _ => return None,
            },
        }
    }
    None
}

fn linked_main(marker: &Path) -> Option<PathBuf> {
    let admin = resolve_link(marker, "gitdir: ")?;
    let worktrees = admin.parent()?;
    let common = worktrees.parent()?;
    if worktrees.file_name()? != "worktrees" || common.file_name()? != ".git" {
        return None;
    }
    if resolve_link(&admin.join("commondir"), "")? != common
        || resolve_link(&admin.join("gitdir"), "")? != marker
    {
        return None;
    }
    if !common.join("HEAD").is_file()
        || !admin.join("HEAD").is_file()
        || !common.join("objects").is_dir()
        || !common.join("refs").is_dir()
    {
        return None;
    }
    common.parent().map(Path::to_owned)
}

fn resolve_link(file: &Path, prefix: &str) -> Option<PathBuf> {
    const MAX: u64 = 8192;
    if !fs::symlink_metadata(file).ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    let size = fs::File::open(file)
        .ok()?
        .take(MAX + 1)
        .read_to_string(&mut text)
        .ok()?;
    if size as u64 > MAX {
        return None;
    }
    let mut lines = text.lines();
    let target = lines.next()?.strip_prefix(prefix)?;
    if target.is_empty() || lines.next().is_some() {
        return None;
    }
    file.parent()?.join(target).canonicalize().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_links(root: &Path, common: &str, worktrees: &str) -> PathBuf {
        let checkout = root.join("other");
        let admin = root.join("main").join(common).join(worktrees).join("topic");
        fs::create_dir_all(&admin).unwrap();
        fs::create_dir_all(admin.join("../../objects")).unwrap();
        fs::create_dir_all(admin.join("../../refs")).unwrap();
        fs::write(admin.join("../../HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(admin.join("HEAD"), "ref: refs/heads/topic\n").unwrap();
        fs::write(admin.join("commondir"), "../..\r\n").unwrap();
        fs::write(admin.join("gitdir"), "../../../../other/.git\n").unwrap();
        fs::create_dir_all(&checkout).unwrap();
        let marker = format!("gitdir: ../main/{common}/{worktrees}/topic\n");
        fs::write(checkout.join(".git"), marker).unwrap();
        admin
    }

    #[test]
    fn an_nfd_spelling_of_a_declared_folder_resolves_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let folder = root.join("Caf\u{e9}");
        fs::create_dir(&folder).unwrap();
        let library = Library::open(&root.join("profile")).unwrap();
        let project = library.add_project(&folder).unwrap();
        let decomposed = root.join("Cafe\u{301}");
        assert_eq!(
            library.project_for_cwd(&decomposed).unwrap(),
            Some(project),
            "an NFD spelling of an NFC-declared folder belongs to the same project"
        );
    }

    #[test]
    fn a_main_repository_needs_both_links_and_its_repository_layout() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let checkout = root.join("other");
        let main = root.join("main");
        let admin = write_links(&root, ".git", "worktrees");
        assert_eq!(main_checkout(&checkout).unwrap(), main);
        let nested = checkout.join("sub");
        fs::create_dir(&nested).unwrap();
        assert_eq!(main_checkout(&nested).unwrap(), main);
        fs::create_dir(nested.join(".git")).unwrap();
        assert!(main_checkout(&nested).is_none());
        assert!(main_checkout(&checkout.join("missing")).is_none());
        assert!(main_checkout(&checkout.join(".git")).is_none());
        for entry in ["HEAD", "../../HEAD", "../../objects", "../../refs"] {
            let source = admin.join(entry);
            let hidden = admin.join("hidden");
            fs::rename(&source, &hidden).unwrap();
            assert!(main_checkout(&checkout).is_none(), "{entry}");
            fs::rename(hidden, source).unwrap();
        }
        for name in ["commondir", "gitdir"] {
            let path = admin.join(name);
            let before = fs::read(&path).unwrap();
            fs::write(&path, ".\n").unwrap();
            assert!(main_checkout(&checkout).is_none(), "{name}");
            fs::write(path, before).unwrap();
        }
        write_links(&root, ".git", "modules");
        assert!(main_checkout(&checkout).is_none());
        write_links(&root, "elsewhere", "worktrees");
        assert!(main_checkout(&checkout).is_none());
    }

    #[test]
    fn lookup_ranks_only_matching_roots_and_does_not_register_a_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write_links(&root, ".git", "worktrees");
        let library = Library::open(&root.join("profile")).unwrap();
        let cwd = root.join("other");
        let main = root.join("main");
        let other = root.join("an-unrelated-longer/path/with/many/components");
        let nested = main.join("folder");
        fs::create_dir_all(&nested).unwrap();
        let deep = library.add_project(&nested).unwrap();
        let project = library
            .create_project_with_folders(&main, None, false, &[other])
            .unwrap();
        assert_eq!(library.project_for_cwd(&nested).unwrap(), Some(deep));
        assert_eq!(
            library.project_for_cwd(&cwd).unwrap(),
            Some(project.clone())
        );
        assert_eq!(library.projects().unwrap().len(), 2);
        assert!(library.project_for_cwd(Path::new("")).unwrap().is_none());
        let own = library.add_project(&cwd).unwrap();
        assert_eq!(library.project_for_cwd(&cwd).unwrap(), Some(own));
        assert_eq!(library.project_for_cwd(&main).unwrap(), Some(project));
    }

    #[test]
    fn metadata_is_one_bounded_line_in_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("entry");
        for text in ["", "gitdir: ", "gitdir: .\n.\n", ".\n", "gitdir: .\n\n"] {
            fs::write(&file, text).unwrap();
            assert!(resolve_link(&file, "gitdir: ").is_none());
        }
        let prefix = " ".repeat(8191);
        fs::write(&file, format!("{prefix}.")).unwrap();
        assert_eq!(resolve_link(&file, &prefix).unwrap(), root);
        fs::write(&file, format!("{prefix}.\n")).unwrap();
        assert!(resolve_link(&file, &prefix).is_none());
        #[cfg(unix)]
        {
            fs::write(&file, ".").unwrap();
            let alias = root.join("alias");
            std::os::unix::fs::symlink(&file, &alias).unwrap();
            assert!(resolve_link(&alias, "").is_none());
        }
    }
}
