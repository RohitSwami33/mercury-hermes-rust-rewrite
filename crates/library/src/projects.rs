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
    find_session_mut, now,
};
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};

/// Resolve a user-supplied folder for storage: canonicalize when it exists so
/// casing and links match the rest of the catalog, otherwise absolutize
/// lexically. Empty paths are refused, mirroring upstream `add_folder`.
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
    Ok(absolute)
}

fn set_primary_locked(project: &mut Project, path: &Path) {
    for folder in &mut project.folders {
        folder.is_primary = folder.path == path;
    }
    project.path = path.to_owned();
}

impl Library {
    /// Attach `path` to a project, answering the refreshed project. Re-adding
    /// an attached folder updates its label when one is given. An explicit
    /// primary, or the first primary a project has, becomes the primary path.
    pub fn add_folder(
        &self,
        id: &str,
        path: &Path,
        label: Option<&str>,
        is_primary: bool,
    ) -> Result<Project> {
        let path = folder_path(path)?;
        self.with_catalog(true, |catalog| {
            let project = catalog
                .projects
                .iter_mut()
                .find(|project| project.id == id)
                .context("Workspace does not exist in this library")?;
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
                return Ok(project.clone());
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

    /// Make an attached folder the project's primary path.
    pub fn set_primary(&self, id: &str, path: &Path) -> Result<Project> {
        let path = folder_path(path)?;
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

    /// Persist repo roots found by a client's own scan, upserting by root.
    /// Roots are resolved like folder paths (canonical when they exist,
    /// otherwise absolutized) because the catalog requires absolute paths;
    /// entries without a root are skipped.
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
