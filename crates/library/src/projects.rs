//! Project folders and membership for stored conversations: attaching or
//! detaching workspace folders, choosing the primary one, moving a chat into
//! another project, and the client-recorded repo discovery cache.
//!
//! The chat keeps its directory, transcript, attachments and branch lineage
//! when moved, so moving it never changes which files it owns. The workspace
//! a chat runs in, the project instructions it reads and the project its
//! memory belongs to follow the destination the next time it is opened.
use super::{
    DiscoveredRepo, Library, Project, ProjectFolder, SessionSummary, ensure_project,
    find_session_mut, new_id, now, project_name, select_in,
};
use anyhow::{Context, Result, bail, ensure};
use std::path::{Path, PathBuf};

/// Collapse `.` and `..` components lexically: a `..` pops the previous
/// component (and is dropped at the root), so `/a/x/../b` normalizes to
/// `/a/b` and can never alias a different stored folder.
fn normalize_lexically(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => normalized.push(Path::new("/")),
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    if normalized.as_os_str().is_empty() {
        normalized.push(".");
    }
    normalized
}

/// Resolve a user-supplied folder for storage: canonicalize when it exists so
/// casing and links match the rest of the catalog. Otherwise canonicalize the
/// deepest existing ancestor and append the missing tail (the same pattern as
/// the library open check in `lib.rs`), then normalize `.` and `..` lexically
/// so a nonexistent tail cannot alias another folder. Empty paths are refused.
fn folder_path(path: &Path) -> Result<PathBuf> {
    ensure!(
        !path.as_os_str().is_empty(),
        "folder path must not be empty"
    );
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Ok(canonical);
    }
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        std::path::absolute(path).context("folder path must not be empty")?
    };
    let mut existing = absolute.as_path();
    while !existing.exists() {
        match existing.parent() {
            Some(parent) => existing = parent,
            None => break,
        }
    }
    let resolved = if existing.as_os_str().is_empty() {
        absolute.clone()
    } else {
        match std::fs::canonicalize(existing) {
            Ok(canonical) => {
                let mut resolved = canonical;
                if let Ok(tail) = absolute.strip_prefix(existing) {
                    resolved.push(tail);
                }
                resolved
            }
            Err(_) => absolute.clone(),
        }
    };
    Ok(normalize_lexically(&resolved))
}

/// A folder made primary must be an existing directory on this host. This
/// deliberately does not apply to non-primary attachments or to recorded
/// repos (see `record_discovered_repos`): those may name paths that are only
/// lexical here, for example a client scan run on another machine.
fn ensure_primary_dir(path: &Path) -> Result<()> {
    ensure!(
        path.is_dir(),
        "primary folder must be an existing directory"
    );
    Ok(())
}

fn set_primary_locked(project: &mut Project, path: &Path) {
    for folder in &mut project.folders {
        folder.is_primary = folder.path == path;
    }
    project.path = path.to_owned();
}

impl Library {
    /// Resolve `path` exactly as folder attachment would, without touching
    /// the catalog. Callers creating a project from several folders resolve
    /// every folder up front (`create_project_with_folders`) so a path that
    /// cannot be resolved leaves no partial project behind.
    pub fn resolve_folder_path(&self, path: &Path) -> Result<PathBuf> {
        folder_path(path)
    }

    /// Attach `path` to a project, answering the refreshed project. Re-adding
    /// an attached folder updates its label when one is given. An explicit
    /// primary, or the first primary a project has, becomes the primary path.
    /// A folder made primary (explicitly, or as the first primary) must be an
    /// existing directory; a non-primary attachment may stay lexical, for
    /// example when the folder is only present on a client machine.
    pub fn add_folder(
        &self,
        id: &str,
        path: &Path,
        label: Option<&str>,
        is_primary: bool,
    ) -> Result<Project> {
        let path = folder_path(path)?;
        if is_primary {
            ensure_primary_dir(&path)?;
        }
        self.with_catalog(true, |catalog| {
            let project = catalog
                .projects
                .iter_mut()
                .find(|project| project.id == id)
                .context("Workspace does not exist in this library")?;
            if is_primary || !project.folders.iter().any(|folder| folder.is_primary) {
                ensure_primary_dir(&path)?;
            }
            if let Some(existing) = project
                .folders
                .iter_mut()
                .find(|folder| folder.path == path)
            {
                if label.is_some() {
                    existing.label = label.map(str::to_owned);
                }
            } else {
                project.folders.push(ProjectFolder {
                    path: path.clone(),
                    label: label.map(str::to_owned),
                    is_primary: false,
                    added_at: Some(now()),
                });
            }
            if is_primary || !project.folders.iter().any(|folder| folder.is_primary) {
                set_primary_locked(project, &path);
            }
            Ok(project.clone())
        })
    }

    /// Detach a folder, answering the refreshed project. Removing the primary
    /// repoints it at the earliest remaining folder. A project must keep at
    /// least one folder, because its stored workspace path is required.
    pub fn remove_folder(&self, id: &str, path: &Path) -> Result<Project> {
        let path = folder_path(path)?;
        self.with_catalog(true, |catalog| {
            let project = catalog
                .projects
                .iter_mut()
                .find(|project| project.id == id)
                .context("Workspace does not exist in this library")?;
            let Some(index) = project
                .folders
                .iter()
                .position(|folder| folder.path == path)
            else {
                bail!("folder is not attached to this project");
            };
            ensure!(
                project.folders.len() > 1,
                "A project needs at least one folder"
            );
            let was_primary = project.folders[index].is_primary;
            project.folders.remove(index);
            if was_primary {
                let next = project.folders[0].path.clone();
                set_primary_locked(project, &next);
            }
            Ok(project.clone())
        })
    }

    /// Make an attached folder the project's primary path. The folder must
    /// already be attached and be an existing directory on this host; a
    /// lexical (nonexistent or file) attachment cannot become primary.
    pub fn set_primary(&self, id: &str, path: &Path) -> Result<Project> {
        let path = folder_path(path)?;
        ensure_primary_dir(&path)?;
        self.with_catalog(true, |catalog| {
            let project = catalog
                .projects
                .iter_mut()
                .find(|project| project.id == id)
                .context("Workspace does not exist in this library")?;
            ensure!(
                project.folders.iter().any(|folder| folder.path == path),
                "folder is not attached to this project"
            );
            set_primary_locked(project, &path);
            Ok(project.clone())
        })
    }

    /// Add a workspace with extra folders as one change. Every folder is
    /// resolved before the catalog is touched, so a folder that cannot be
    /// resolved leaves no partial (or selected) project behind. Extra
    /// folders attach as non-primary, so they may be lexical paths that do
    /// not exist on this host; the primary must be an existing folder.
    ///
    /// Deduplication is by any attached folder, not only the primary path:
    /// when a project already has the primary or any extra folder attached,
    /// that project is returned (renamed and selected as asked) instead of
    /// creating a second project sharing the folder. Sharing stays possible
    /// deliberately through `add_folder`, which clients may use to attach
    /// one folder to several projects; only creation deduplicates.
    pub fn create_project_with_folders(
        &self,
        path: &Path,
        name: Option<&str>,
        select: bool,
        folders: &[PathBuf],
    ) -> Result<Project> {
        let name = name.map(project_name).transpose()?;
        let primary =
            std::fs::canonicalize(path).context("Choose an existing workspace folder")?;
        ensure!(primary.is_dir(), "The workspace must be an existing folder");
        let mut resolved: Vec<PathBuf> = Vec::new();
        for folder in folders {
            let folder = folder_path(folder)?;
            if folder != primary && !resolved.contains(&folder) {
                resolved.push(folder);
            }
        }
        self.with_catalog(true, |catalog| {
            let index = match catalog.projects.iter().position(|project| {
                project
                    .folder_list()
                    .iter()
                    .any(|folder| folder.path == primary || resolved.contains(&folder.path))
            }) {
                Some(index) => index,
                None => {
                    let name = primary
                        .file_name()
                        .unwrap_or(primary.as_os_str())
                        .to_string_lossy()
                        .into_owned();
                    let mut folders = vec![ProjectFolder {
                        path: primary.clone(),
                        label: None,
                        is_primary: true,
                        added_at: Some(now()),
                    }];
                    folders.extend(resolved.iter().cloned().map(|path| ProjectFolder {
                        path,
                        label: None,
                        is_primary: false,
                        added_at: Some(now()),
                    }));
                    catalog.projects.push(Project {
                        id: new_id("project"),
                        name,
                        path: primary.clone(),
                        archived: false,
                        folders,
                    });
                    catalog.projects.len() - 1
                }
            };
            for folder in &resolved {
                if !catalog.projects[index]
                    .folders
                    .iter()
                    .any(|attached| &attached.path == folder)
                {
                    catalog.projects[index].folders.push(ProjectFolder {
                        path: folder.clone(),
                        label: None,
                        is_primary: false,
                        added_at: Some(now()),
                    });
                }
            }
            if let Some(name) = name {
                catalog.projects[index].name = name.to_owned();
            }
            let project = catalog.projects[index].clone();
            if select {
                select_in(catalog, Some(&project.id));
            }
            Ok(project)
        })
    }

    /// Persist repo roots found by a client's own scan, upserting by root.
    /// Roots are resolved like folder paths (canonical when they exist,
    /// otherwise absolutized and normalized) because the catalog requires
    /// absolute paths; entries without a root are skipped. Unlike a primary
    /// folder, a recorded repo needs no existence check: client scans may
    /// run off-host or against a workspace that is absent here, so refusing
    /// nonexistent roots would drop exactly the repos discovery exists to
    /// surface. That asymmetry with `add_folder`/`set_primary` is intended.
    pub fn record_discovered_repos(
        &self,
        repos: Vec<DiscoveredRepo>,
    ) -> Result<Vec<DiscoveredRepo>> {
        let mut repos: Vec<DiscoveredRepo> = repos
            .into_iter()
            .filter(|repo| !repo.root.as_os_str().is_empty())
            .map(|repo| Ok(DiscoveredRepo {
                root: folder_path(&repo.root)?,
                label: repo.label,
            }))
            .collect::<Result<Vec<DiscoveredRepo>>>()?;
        self.with_catalog(true, |catalog| {
            for repo in repos.drain(..) {
                let label = if repo.label.is_empty() {
                    repo.root
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| repo.root.to_string_lossy().into_owned())
                } else {
                    repo.label
                };
                if let Some(existing) = catalog
                    .discovered_repos
                    .iter_mut()
                    .find(|row| row.root == repo.root)
                {
                    existing.label = label;
                } else {
                    catalog.discovered_repos.push(DiscoveredRepo {
                        root: repo.root,
                        label,
                    });
                }
            }
            Ok(catalog.discovered_repos.clone())
        })
    }

    /// Repo roots recorded from client scans, in the order first recorded.
    pub fn discovered_repos(&self) -> Result<Vec<DiscoveredRepo>> {
        self.with_catalog(false, |catalog| Ok(catalog.discovered_repos.clone()))
    }

    /// Move `id` to `project`, or out of every project with `None`.
    ///
    /// Only the catalog's project reference changes: the conversation directory, its transcript,
    /// attachments, title, creation time, activity time and branch lineage stay as they were, so a
    /// moved chat keeps its place in the sidebar and its branches still resolve their parent.
    /// [`Library::workspace_for_session`] answers the destination project's folder afterwards, so a
    /// closed chat runs in the new workspace and reads its project instructions when it is opened
    /// again.
    pub fn move_session(&self, id: &str, project: Option<&str>) -> Result<SessionSummary> {
        self.with_catalog(true, |catalog| {
            if let Some(destination) = project {
                ensure_project(catalog, destination)?;
            }
            let session = find_session_mut(catalog, id)?;
            ensure!(
                session.bot.is_none(),
                "A bot chat belongs to its roster, not to a project"
            );
            if session.project_id.as_deref() == project {
                return Ok(self.summary(session));
            }
            session.project_id = project.map(str::to_owned);
            session.updated_at = now();
            Ok(self.summary(session))
        })
    }
}

#[cfg(test)]
mod tests;
