//! Scoped Archive search over settled copies of Mercury chats.
use super::*;
use mercury_library::memory_plugin::{MemorySources, UserArchiveHit};
use mercury_reliquary_plugin::{GovernedRelOperation, ProductErrorKind};
use reliquary_governance::{AccessRequest, Permission};

#[derive(Deserialize)]
struct ArchiveHit {
    score: f64,
    copied: Option<CopiedExcerpt>,
}

#[derive(Deserialize)]
struct CopiedExcerpt {
    session_id: String,
    text: String,
}

impl Shared {
    pub(crate) async fn search_governed_archive(
        self: &Arc<Self>,
        id: &str,
        peer: &Peer,
        query: String,
        include_related: bool,
    ) -> RpcResult {
        let gateway = self.clone();
        let login = peer.verified_identity.clone().ok_or_else(teams::denied)?;
        let member = peer.member;
        let id = id.to_owned();
        let (route, catalog, actor, revision, requests, found, login, id) =
            tokio::task::spawn_blocking(move || {
                let (summary, route) = gateway.archive_session(&id, false)?;
                if let Some(member) = member {
                    gateway.authorize_member_session(&member, &summary, &["view_session"])?;
                }
                let (catalog, actor) = gateway
                    .governed_actor(&route, &login)
                    .map_err(|_| teams::denied())?;
                let mut requests = archive_access(&route).to_vec();
                let revision = catalog
                    .authorize(&actor, &requests)
                    .map_err(|_| teams::denied())?;
                let snapshot = catalog
                    .snapshot(
                        &catalog
                            .trusted_recovery_actor()
                            .map_err(|_| teams::denied())?,
                    )
                    .map_err(|_| teams::denied())?;
                let primary = snapshot
                    .scopes
                    .get(&route.scope)
                    .ok_or_else(teams::denied)?;
                let mut routes = vec![(route.clone(), primary.name.clone())];
                if include_related
                    && matches!(primary.kind, ScopeKind::General | ScopeKind::Project)
                {
                    let opposite = if primary.kind == ScopeKind::General {
                        ScopeKind::Project
                    } else {
                        ScopeKind::General
                    };
                    for (&scope, definition) in &snapshot.scopes {
                        if definition.kind != opposite {
                            continue;
                        }
                        let Ok(owner) = select_owner(definition, None) else {
                            continue;
                        };
                        let candidate = ProtectedRoute {
                            profile: route.profile,
                            scope,
                            owner,
                            source_identity: None,
                        };
                        let access = archive_access(&candidate);
                        if catalog.authorize(&actor, &access).ok() == Some(revision) {
                            requests.extend(access);
                            routes.push((candidate, definition.name.clone()));
                        }
                    }
                }
                let (client, session) = gateway
                    .open_protected(&route, &login)
                    .map_err(|_| teams::denied())?;
                let query = mercury_engine::native_memory::redact_text(&query);
                let mut found = Vec::new();
                for (route, label) in routes {
                    let mut value = match client.operate_rel(
                        &session,
                        route.target(),
                        GovernedRelOperation::SearchArchive {
                            query: query.clone(),
                            limit: 3,
                            source_identity: route.source_identity(),
                        },
                    ) {
                        Ok(value) => value,
                        Err(error) if error.kind() == ProductErrorKind::Unavailable => continue,
                        Err(error) if error.kind() == ProductErrorKind::Unauthorized => {
                            return Err(teams::denied());
                        }
                        Err(error) => return Err(RpcError::internal(error)),
                    };
                    let hits: Vec<ArchiveHit> =
                        serde_json::from_value(value["hits"].take()).map_err(RpcError::internal)?;
                    found.extend(hits.into_iter().filter_map(|hit| {
                        Some((hit.score, route.clone(), label.clone(), hit.copied?))
                    }));
                }
                found.sort_by(|left, right| right.0.total_cmp(&left.0));
                Ok::<_, RpcError>((route, catalog, actor, revision, requests, found, login, id))
            })
            .await
            .map_err(RpcError::internal)??;

        // The host source journal can change while the embedding request runs.
        // Check it and the current session bindings before applying the policy fence.
        let _order = self.catalog_edits.lock().await;
        let (summary, current) = self.archive_session(&id, false)?;
        if current != route || !self.auth.verified_login_is_live(&login) {
            return Err(teams::denied());
        }
        if let Some(member) = member {
            self.authorize_member_session(&member, &summary, &["view_session"])?;
        }
        let sources = memory_capture::CaptureSources(self.library.clone());
        let mut hits = Vec::new();
        for (_, route, label, hit) in found {
            let Ok((summary, current)) = self.archive_session(&hit.session_id, true) else {
                continue;
            };
            if current != route
                || member.is_some_and(|actor| !self.member_views_session(&actor, &summary))
                || sources
                    .copied_source_change_pending(&hit.session_id)
                    .map_err(RpcError::internal)?
                || mercury_engine::memory_capture::contains_inline_data(&hit.text)
            {
                continue;
            }
            hits.push(UserArchiveHit {
                rel: label,
                text: mercury_engine::native_memory::redact_text(&hit.text),
            });
            if hits.len() == 10 {
                break;
            }
        }
        catalog
            .with_authorized_publication(&actor, &requests, |current| {
                if current != revision {
                    return Err(teams::denied());
                }
                Ok(json!({"hits": hits}))
            })
            .map_err(|_| teams::denied())?
    }

    fn archive_session(
        &self,
        id: &str,
        require_capture: bool,
    ) -> Result<(SessionSummary, ProtectedRoute), RpcError> {
        let summary = self.library.session(id).map_err(|_| teams::denied())?;
        if !matches!(summary.source, mercury_library::SessionSource::Native) {
            return Err(teams::denied());
        }
        let settings = Settings::read(&summary.directory).map_err(RpcError::internal)?;
        let route = self
            .protected_route(&summary, settings.memory_binding.as_ref())
            .map_err(|_| teams::denied())?
            .ok_or_else(teams::denied)?;
        match settings.governed_memory.as_ref() {
            Some(saved) if saved == &route => {}
            None if !require_capture => {}
            _ => return Err(teams::denied()),
        }
        Ok((summary, route))
    }
}

fn archive_access(route: &ProtectedRoute) -> [AccessRequest; 2] {
    [
        AccessRequest::Scope {
            scope: route.scope,
            permission: Permission::ViewSession,
        },
        route.request(Permission::SearchArchive),
    ]
}
