//! Admission and publication checks against the installed profile policy.
use crate::stock_plugins::TeamsPlugin;
use anyhow::{Context, Result, bail};
use reliquary_governance::{
    AccessRequest, PolicyActor, PolicyCatalog, PolicyError, PolicyRevision, ProfileId, ScopeId,
    ScopeKind, VerifiedIdentity,
};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};

pub(crate) struct TeamsPolicy {
    path: PathBuf,
    plugin: Option<TeamsPlugin>,
    catalog: Mutex<Option<PolicyCatalog>>,
}

impl TeamsPolicy {
    pub(crate) fn load(directory: &Path, plugin: Option<TeamsPlugin>) -> Result<Self> {
        let path = directory.join("governance.sqlite3");
        let catalog = match plugin {
            Some(plugin) => (plugin.load)(&path)?,
            None => {
                // A core-only build cannot safely serve a profile with existing Teams policy.
                match fs::symlink_metadata(&path) {
                    Ok(_) => bail!("Open this profile using a build that includes Teams"),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error).context("Could not check for Teams policy"),
                }
                None
            }
        };
        Ok(Self {
            path,
            plugin,
            catalog: Mutex::new(catalog),
        })
    }

    pub(crate) fn installed(&self) -> bool {
        self.plugin.is_some()
    }

    pub(crate) fn initialize(
        &self,
        issuer: &str,
        owner: VerifiedIdentity,
    ) -> Result<PolicyCatalog> {
        let plugin = self.plugin.context("Teams is unavailable")?;
        let mut catalog = self.lock_catalog();
        if let Some(catalog) = catalog.as_ref() {
            return Ok(catalog.clone());
        }
        let profile = ProfileId::new();
        let policy =
            (plugin.initialize)(&self.path, issuer, owner, profile, general_scope(profile))?;
        *catalog = Some(policy.clone());
        Ok(policy)
    }

    pub(crate) fn catalog(&self) -> Option<PolicyCatalog> {
        self.lock_catalog().clone()
    }

    pub(crate) fn admit(&self, identity: &VerifiedIdentity) -> Option<PolicyActor> {
        self.catalog()?.resolve_teams_identity(identity, None).ok()
    }

    pub(crate) fn current(&self, actor: &PolicyActor) -> Result<PolicyRevision, PolicyError> {
        self.catalog()
            .ok_or(PolicyError::Denied)?
            .session_revision(actor)
    }

    pub(crate) fn check(
        &self,
        actor: &PolicyActor,
        requests: &[AccessRequest],
    ) -> Result<PolicyRevision, PolicyError> {
        let catalog = self.catalog().ok_or(PolicyError::Denied)?;
        if requests.is_empty() {
            catalog.session_revision(actor)
        } else {
            catalog.authorize(actor, requests)
        }
    }

    pub(crate) fn publish<T>(
        &self,
        actor: &PolicyActor,
        requests: &[AccessRequest],
        publish: impl FnOnce(PolicyRevision) -> T,
    ) -> Result<T, PolicyError> {
        let catalog = self.catalog().ok_or(PolicyError::Denied)?;
        if requests.is_empty() {
            catalog.with_admitted_publication(actor, publish)
        } else {
            catalog.with_authorized_publication(actor, requests, publish)
        }
    }

    fn lock_catalog(&self) -> MutexGuard<'_, Option<PolicyCatalog>> {
        self.catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

pub(crate) fn general_scope(profile: ProfileId) -> ScopeId {
    resource_scope(profile, ScopeKind::General, "")
}

/// Resolve a read-only project lookup. A move still needs an exact registered
/// destination and cannot inherit write access through a linked checkout.
pub(super) fn project_path_scope(
    library: &mercury_library::Library,
    profile: ProfileId,
    cwd: &Path,
) -> Result<Option<ScopeId>> {
    Ok(library
        .project_for_cwd(cwd)?
        .map(|project| resource_scope(profile, ScopeKind::Project, &project.id)))
}

/// Derive the policy scope from an ID supplied by a trusted host catalog.
pub(crate) fn resource_scope(profile: ProfileId, kind: ScopeKind, registration: &str) -> ScopeId {
    let domain = match kind {
        ScopeKind::General => "general",
        ScopeKind::Project => "project",
        ScopeKind::Bot => "bot",
        ScopeKind::Group => "group",
    };
    let mut hash = blake3::Hasher::new_derive_key("Mercury governance scope ID 2026-12-02");
    hash.update(&profile.as_bytes());
    hash.update(domain.as_bytes());
    hash.update(&[0]);
    hash.update(registration.as_bytes());
    let mut bytes = [0; 16];
    hash.finalize_xof().fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    ScopeId::from_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stock_plugins::TEST_TEAMS;

    #[test]
    fn teams_policy_reopens_and_requires_an_installed_plugin() {
        let home = tempfile::tempdir().unwrap();
        let issuer = "https://accounts.google.com";
        let owner = VerifiedIdentity::from_verified_claims(issuer, "owner");

        let bare = TeamsPolicy::load(home.path(), None).unwrap();
        assert!(!bare.installed());
        assert!(bare.admit(&owner).is_none());
        assert!(bare.initialize(issuer, owner.clone()).is_err());

        let teams = TeamsPolicy::load(home.path(), Some(TEST_TEAMS)).unwrap();
        let catalog = teams.initialize(issuer, owner).unwrap();
        let profile = catalog.profile();
        let revision = catalog.revision().unwrap();
        drop(teams);

        assert!(TeamsPolicy::load(home.path(), None).is_err());
        let teams = TeamsPolicy::load(home.path(), Some(TEST_TEAMS)).unwrap();
        let catalog = teams.catalog().unwrap();
        assert_eq!(catalog.profile(), profile);
        assert_eq!(catalog.revision().unwrap(), revision);
        let snapshot = catalog
            .snapshot(&catalog.trusted_recovery_actor().unwrap())
            .unwrap();
        assert!(!snapshot.teams_enabled);
        assert_eq!(
            snapshot.scopes[&general_scope(profile)].kind,
            ScopeKind::General
        );
    }
}
