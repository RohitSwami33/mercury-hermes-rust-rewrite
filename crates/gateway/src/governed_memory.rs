//! Resolve protected REL destinations from local configuration and the saved gateway catalog.
use super::*;
#[cfg(feature = "reliquary")]
#[path = "governed_archive.rs"]
mod archive;
#[cfg(feature = "reliquary")]
#[path = "governed_memory_context.rs"]
mod context;

use crate::teams::{general_scope, resource_scope};
use reliquary_governance::{ProfileId, RelOwnerId, ScopeDefinition, ScopeId, ScopeKind};

#[cfg(feature = "reliquary")]
pub(super) const METHODS: &[&str] = &["plugins.memory.source_read"];

#[cfg(not(feature = "reliquary"))]
pub(super) const METHODS: &[&str] = &[];

const SERVICE_CONFIG: &str = "plugin-data/reliquary-governed.json";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct ProtectedRoute {
    pub profile: ProfileId,
    pub scope: ScopeId,
    pub owner: RelOwnerId,
    pub source_identity: Option<SourceIdentity>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct SourceIdentity {
    pub profile: String,
    pub principal: String,
}

#[cfg(feature = "reliquary")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ServiceConfig {
    pub directory: PathBuf,
    pub handoff_key_file: PathBuf,
}

impl Shared {
    /// Once a profile points at governed storage, stock plain clients must
    /// stop reading any previous mounts of the same owners or their parents.
    pub(super) fn requires_governed_memory(&self) -> Result<bool> {
        if !stock_plugins::has_memory_plugin() {
            return Ok(false);
        }
        match fs::symlink_metadata(self.library.root().join(SERVICE_CONFIG)) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let Some(catalog) = self.auth.teams.catalog() else {
            return Ok(false);
        };
        let snapshot = catalog.snapshot(&catalog.trusted_recovery_actor()?)?;
        Ok(!snapshot.rels.is_empty())
    }

    pub(super) fn governed_memory_selected(&self) -> Result<bool> {
        use mercury_engine::settings::{MemoryProvider, ProfileSettings};
        if !self.requires_governed_memory()? {
            return Ok(false);
        }
        let provider = ProfileSettings::load(self.library.root())?.memory_provider;
        Ok(matches!(
            provider,
            MemoryProvider::Auto | MemoryProvider::Reliquary
        ))
    }

    pub(super) fn prepare_governed_memory(
        &self,
        session: &LiveSession,
        summary: &SessionSummary,
        login: Option<&auth::mercury::VerifiedLogin>,
    ) -> Option<ProtectedRoute> {
        let login = login?;
        if !self.auth.verified_login_is_live(login)
            || summary.archived
            || !matches!(summary.source, mercury_library::SessionSource::Native)
        {
            return None;
        }
        let mut settings = lock(&session.settings);
        let route = self
            .protected_route(summary, settings.memory_binding.as_ref())
            .ok()??;
        if let Some(saved) = &settings.governed_memory {
            if saved != &route {
                return None;
            }
        } else {
            let mut prepared = settings.clone();
            prepared.governed_memory = Some(route.clone());
            prepared.save(&summary.directory).ok()?;
            *settings = prepared;
        }
        Some(route)
    }

    #[cfg(feature = "reliquary")]
    pub(super) fn protected_service_config(&self) -> Result<ServiceConfig> {
        let path = self.library.root().join(SERVICE_CONFIG);
        let info =
            fs::symlink_metadata(&path).context("Governed memory service is not configured")?;
        ensure!(
            info.is_file() && info.len() <= 4096,
            "Invalid governed memory service configuration"
        );
        let config: ServiceConfig = serde_json::from_reader(File::open(&path)?)?;
        ensure!(
            config.directory.is_absolute() && config.handoff_key_file.is_absolute(),
            "Governed memory requires local absolute service and key paths"
        );
        Ok(config)
    }

    /// An existing transcript may only use the owner selected by its saved
    /// audience and the same current policy. A configured profile never
    /// substitutes a different owner when that registration is unavailable.
    pub(super) fn protected_route(
        &self,
        summary: &SessionSummary,
        saved: Option<&CaptureBinding>,
    ) -> Result<Option<ProtectedRoute>> {
        use mercury_engine::settings::{MemoryProvider, ProfileSettings};
        let Some(plugin) = stock_plugins::memory_plugin() else {
            return Ok(None);
        };
        let settings = ProfileSettings::load(self.library.root())?;
        if !matches!(
            settings.memory_provider,
            MemoryProvider::Auto | MemoryProvider::Reliquary
        ) || !self.requires_governed_memory()?
        {
            return Ok(None);
        }
        let catalog = self
            .auth
            .teams
            .catalog()
            .context("Governed memory policy is unavailable")?;
        let snapshot = catalog.snapshot(&catalog.trusted_recovery_actor()?)?;
        let profile = catalog.profile();
        let (kind, scope, home, project) = match self.library.roster_audience(&summary.id)? {
            Some(mercury_library::RosterAudience::Bot {
                registration_id,
                profile_name,
            }) => (
                ScopeKind::Bot,
                resource_scope(profile, ScopeKind::Bot, &registration_id),
                self.library.bot_profile(&profile_name)?,
                None,
            ),
            Some(mercury_library::RosterAudience::Group { group_id }) => (
                ScopeKind::Group,
                resource_scope(profile, ScopeKind::Group, &group_id),
                self.library.root().to_owned(),
                None,
            ),
            None => match &summary.project_id {
                Some(project) => {
                    ensure!(
                        self.library
                            .projects()?
                            .iter()
                            .any(|entry| entry.id == *project),
                        "Governed project registration is unavailable"
                    );
                    (
                        ScopeKind::Project,
                        resource_scope(profile, ScopeKind::Project, project),
                        self.library.root().to_owned(),
                        Some(project.as_str()),
                    )
                }
                None => (
                    ScopeKind::General,
                    general_scope(profile),
                    self.library.root().to_owned(),
                    None,
                ),
            },
        };
        let definition = snapshot
            .scopes
            .get(&scope)
            .filter(|definition| definition.kind == kind)
            .context("Governed memory scope is not registered")?;
        let preferred = if kind == ScopeKind::Group {
            None
        } else if let Some(saved) = saved {
            Some(
                saved
                    .rel_id
                    .as_str()
                    .parse::<RelOwnerId>()
                    .context("Invalid saved REL owner identity")?,
            )
        } else {
            plugin
                .registered_capture_owner(&home, project)?
                .map(RelOwnerId::from_bytes)
        };
        let owner = select_owner(definition, preferred)?;
        if kind == ScopeKind::Group {
            ensure!(
                !snapshot
                    .scopes
                    .iter()
                    .any(|(id, other)| *id != scope && other.rels.contains(&owner)),
                "A group's primary REL must be dedicated to that group"
            );
        }
        ensure!(
            snapshot.rels.contains(&owner),
            "Governed REL owner is not registered"
        );
        #[cfg(feature = "reliquary")]
        self.protected_service_config()?;
        Ok(Some(ProtectedRoute {
            profile,
            scope,
            owner,
            source_identity: saved.map(|binding| SourceIdentity {
                profile: binding.profile_id.clone(),
                principal: binding.principal_id.clone(),
            }),
        }))
    }
}

fn select_owner(definition: &ScopeDefinition, preferred: Option<RelOwnerId>) -> Result<RelOwnerId> {
    if let Some(owner) = preferred {
        ensure!(
            definition.rels.contains(&owner),
            "Recorded REL is unavailable in the governed scope"
        );
        return Ok(owner);
    }
    ensure!(
        definition.kind != ScopeKind::Bot,
        "The bot has no existing enrolled REL"
    );
    let mut owners = definition.rels.iter().copied();
    let owner = owners
        .next()
        .context("Scope has no protected REL binding")?;
    ensure!(owners.next().is_none(), "Scope has no unique primary REL");
    Ok(owner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_roster_never_falls_back_to_another_rel() {
        let bot = RelOwnerId::from_bytes([1; 16]);
        let other = RelOwnerId::from_bytes([2; 16]);
        let mut scope = ScopeDefinition {
            name: "Bot".into(),
            kind: ScopeKind::Bot,
            rels: [other].into(),
        };
        assert!(select_owner(&scope, Some(bot)).is_err());
        assert!(select_owner(&scope, None).is_err());
        scope.rels.insert(bot);
        assert_eq!(select_owner(&scope, Some(bot)).unwrap(), bot);
        scope.kind = ScopeKind::Group;
        assert!(select_owner(&scope, None).is_err());
        scope.rels.remove(&other);
        assert_eq!(select_owner(&scope, None).unwrap(), bot);
    }

    #[cfg(feature = "reliquary")]
    #[tokio::test]
    async fn protected_routes_follow_saved_audience_and_legacy_namespace() {
        use reliquary_governance::{
            PolicyChange, PolicyMutation, RequestId, VerifiedIdentity,
        };

        let home = tempfile::tempdir().unwrap();
        let project_home = tempfile::tempdir().unwrap();
        let mut config = GatewayConfig::new(
            home.path(),
            Config {
                base_url: "http://127.0.0.1:1/v1".into(),
                api_key: String::new(),
                model: "fixture".into(),
                ..Default::default()
            },
        );
        config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
        let gateway = Gateway::start(config).await.unwrap();
        let shared = &gateway.shared;
        let library = &shared.library;
        let project = library
            .create_project(project_home.path(), Some("Project"), false)
            .unwrap();
        let general = library.create_session(None, None).unwrap();
        let project_chat = library.create_session(Some(&project.id), None).unwrap();
        let ada = library.create_bot("Ada", "", "", "").unwrap();
        let bo = library.create_bot("Bo", "", "", "").unwrap();
        let bot_id = library.bot_registration(&ada.name).unwrap();
        let bot_chat = library.bot_chat(&ada.name).unwrap();
        let group = library.create_group("Group", &[ada.name, bo.name]).unwrap();
        let group_chat = library.group_chat(&group.id).unwrap();
        let issuer = "https://accounts.google.com";
        let policy = shared
            .auth
            .teams
            .initialize(
                issuer,
                VerifiedIdentity::from_verified_claims(issuer, "fixture-owner"),
            )
            .unwrap();
        let profile = policy.profile();
        let recovery = policy.trusted_recovery_actor().unwrap();
        let general_scope = general_scope(profile);
        let general_rel = RelOwnerId::from_bytes([1; 16]);
        let project_scope = resource_scope(profile, ScopeKind::Project, &project.id);
        let project_rel = RelOwnerId::from_bytes([2; 16]);
        let bot_scope = resource_scope(profile, ScopeKind::Bot, &bot_id);
        let bot_rel = RelOwnerId::from_bytes([3; 16]);
        let group_scope = resource_scope(profile, ScopeKind::Group, &group.id);
        let group_rel = RelOwnerId::from_bytes([4; 16]);
        let mut changes = vec![
            PolicyChange::RegisterRel { owner: general_rel },
            PolicyChange::BindRelScope {
                scope: general_scope,
                owner: general_rel,
            },
        ];
        for (scope, kind, owner) in [
            (project_scope, ScopeKind::Project, project_rel),
            (bot_scope, ScopeKind::Bot, bot_rel),
            (group_scope, ScopeKind::Group, group_rel),
        ] {
            changes.push(PolicyChange::RegisterRel { owner });
            changes.push(PolicyChange::SetScope {
                scope,
                definition: ScopeDefinition {
                    kind,
                    name: format!("{kind:?}"),
                    rels: [owner].into(),
                },
            });
        }
        policy
            .apply(
                &recovery,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: policy.revision().unwrap(),
                    changes,
                },
            )
            .unwrap();

        assert!(shared.protected_route(&general, None).is_err());
        let path = home.path().join(SERVICE_CONFIG);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            json!({
                "directory": home.path().join("service"),
                "handoff_key_file": home.path().join("service-key"),
            })
            .to_string(),
        )
        .unwrap();
        for (chat, scope, owner) in [
            (&general, general_scope, general_rel),
            (&project_chat, project_scope, project_rel),
            (&group_chat, group_scope, group_rel),
        ] {
            let route = shared.protected_route(chat, None).unwrap().unwrap();
            assert_eq!(
                (route.profile, route.scope, route.owner),
                (profile, scope, owner)
            );
            assert!(route.source_identity.is_none());
        }
        assert!(shared.protected_route(&bot_chat, None).is_err());
        let legacy_bot = CaptureBinding {
            profile_id: "old-profile".into(),
            principal_id: "old-bot-principal".into(),
            rel_id: bot_rel.to_string(),
            phy_id: "old-phy".into(),
            project_id: None,
        };
        let route = shared
            .protected_route(&bot_chat, Some(&legacy_bot))
            .unwrap()
            .unwrap();
        assert_eq!(
            (route.profile, route.scope, route.owner),
            (profile, bot_scope, bot_rel)
        );
        assert_eq!(
            route.source_identity,
            Some(SourceIdentity {
                profile: legacy_bot.profile_id.clone(),
                principal: legacy_bot.principal_id.clone(),
            })
        );
        assert!(
            shared
                .protected_route(&project_chat, Some(&legacy_bot))
                .is_err()
        );
        gateway.shutdown().await.unwrap();
    }
}

#[cfg(feature = "reliquary")]
mod service {
    use super::context::ProtectedContext;
    use super::*;
    use mercury_engine::native_memory::{
        ContextHandoff, ContextProjection, MemoryQuery, MemoryRequest, MemorySelection, MemoryTool,
    };
    use mercury_library::memory_plugin::MemorySources;
    use mercury_reliquary_plugin::{
        ContextHistory, GovernedClient, GovernedClientSession, GovernedContextOperation,
        GovernedRelOperation, GovernedRelTarget, HostHandoffKey, MemoryContextFollowUp, OwnerId,
    };
    use reliquary_governance::{
        AccessRequest, Permission, PolicyActor, PolicyCatalog, PolicyRevision,
    };
    use std::sync::Weak;
    use zeroize::Zeroizing;

    impl ServiceConfig {
        fn read_handoff_key(&self) -> Result<HostHandoffKey> {
            let metadata = fs::symlink_metadata(&self.handoff_key_file)
                .context("Protected host key is unavailable")?;
            ensure!(
                metadata.is_file() && metadata.len() <= 66,
                "Invalid protected host key"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                ensure!(
                    metadata.permissions().mode() & 0o077 == 0,
                    "Protected host key must be private"
                );
            }
            let mut file = File::open(&self.handoff_key_file)?;
            let mut encoded = Zeroizing::new(Vec::new());
            std::io::Read::read_to_end(&mut std::io::Read::take(&mut file, 67), &mut encoded)?;
            let encoded = std::str::from_utf8(&encoded)?.trim().as_bytes();
            ensure!(encoded.len() == 64, "Invalid protected host key");
            let mut key = Zeroizing::new([0u8; 32]);
            for (slot, pair) in key.iter_mut().zip(encoded.chunks_exact(2)) {
                let high = (pair[0] as char)
                    .to_digit(16)
                    .context("Invalid protected host key")?;
                let low = (pair[1] as char)
                    .to_digit(16)
                    .context("Invalid protected host key")?;
                *slot = ((high << 4) | low) as u8;
            }
            Ok(HostHandoffKey::from_bytes(*key))
        }
    }

    impl Shared {
        pub(crate) fn protected_reply_actor(
            &self,
            login: &auth::mercury::VerifiedLogin,
        ) -> Option<PolicyActor> {
            if !self.auth.verified_login_is_live(login) {
                return None;
            }
            self.auth
                .teams
                .catalog()?
                .resolve_teams_registered_identity(&login.identity().policy_binding())
                .ok()
        }

        pub(crate) fn publish_protected_turn<T>(
            &self,
            route: &ProtectedRoute,
            login: &auth::mercury::VerifiedLogin,
            before: PolicyRevision,
            publish: impl FnOnce() -> T,
        ) -> Result<T> {
            let (catalog, actor) = self.governed_actor(route, login)?;
            Ok(catalog.with_authorized_publication(
                &actor,
                &[route.request(Permission::Recall)],
                |current| {
                    ensure!(
                        current == before,
                        "Protected memory access changed before publication"
                    );
                    Ok(publish())
                },
            )??)
        }
    }

    impl ProtectedRoute {
        pub(crate) fn source_identity(
            &self,
        ) -> Option<mercury_reliquary_plugin::GovernedSourceIdentity> {
            self.source_identity.as_ref().map(|source| {
                mercury_reliquary_plugin::GovernedSourceIdentity {
                    profile: source.profile.clone(),
                    principal: source.principal.clone(),
                }
            })
        }
    }

    impl ProtectedRoute {
        pub(crate) fn request(&self, permission: Permission) -> AccessRequest {
            AccessRequest::Rel {
                scope: self.scope,
                owner: self.owner,
                permission,
            }
        }

        pub(crate) fn target(&self) -> GovernedRelTarget {
            GovernedRelTarget {
                scope: self.scope,
                owner: OwnerId::from_bytes(self.owner.as_bytes()),
            }
        }
    }

    impl Shared {
        pub(crate) fn governed_actor(
            &self,
            route: &ProtectedRoute,
            login: &auth::mercury::VerifiedLogin,
        ) -> Result<(PolicyCatalog, PolicyActor)> {
            ensure!(
                self.auth.verified_login_is_live(login),
                "Verified Mercury login expired or was revoked"
            );
            let catalog = self
                .auth
                .teams
                .catalog()
                .context("Governed memory policy is unavailable")?;
            ensure!(
                catalog.profile() == route.profile,
                "Governed memory profile changed"
            );
            let actor =
                catalog.resolve_teams_registered_identity(&login.identity().policy_binding())?;
            Ok((catalog, actor))
        }

        pub(crate) fn check_protected(
            &self,
            route: &ProtectedRoute,
            login: &auth::mercury::VerifiedLogin,
            permission: Permission,
        ) -> Result<PolicyRevision> {
            let (catalog, actor) = self.governed_actor(route, login)?;
            Ok(catalog.authorize(&actor, &[route.request(permission)])?)
        }

        pub(super) fn open_protected(
            &self,
            route: &ProtectedRoute,
            login: &auth::mercury::VerifiedLogin,
        ) -> Result<(GovernedClient, GovernedClientSession)> {
            let (_, actor) = self.governed_actor(route, login)?;
            let config = self.protected_service_config()?;
            let key = config.read_handoff_key()?;
            let client = GovernedClient::for_profile(&config.directory, route.profile)?;
            let identity = login.identity();
            let session =
                client.authenticate_host(&key, login.id(), &identity.issuer, &identity.subject)?;
            ensure!(
                actor
                    .phy()
                    .is_some_and(|owner| owner.as_bytes() == session.phy().as_bytes()),
                "Governed PHY registration changed"
            );
            Ok((client, session))
        }

        pub(crate) fn operate_protected(
            &self,
            route: &ProtectedRoute,
            login: &auth::mercury::VerifiedLogin,
            operation: GovernedRelOperation,
        ) -> Result<Value> {
            let (client, session) = self.open_protected(route, login)?;
            Ok(client.operate_rel(&session, route.target(), operation)?)
        }
    }

    #[derive(Clone)]
    struct ProtectedQuery {
        gateway: Weak<Shared>,
        route: ProtectedRoute,
        login: auth::mercury::VerifiedLogin,
        session: String,
        turn: String,
        admitted_ns: i64,
        calendar_zone: String,
        revision: PolicyRevision,
        context_history: Option<ContextHistory>,
        context: Arc<StdMutex<Option<ProtectedContext>>>,
    }

    impl ProtectedQuery {
        fn current_gateway(&self) -> Result<Arc<Shared>> {
            let owner = self
                .gateway
                .upgrade()
                .context("The protected gateway is unavailable")?;
            let summary = owner.library.session(&self.session)?;
            let saved = Settings::read(&summary.directory)?;
            ensure!(
                !summary.archived
                    && !memory_capture::source_ended(&summary.directory)
                    && !memory_capture::CaptureSources(owner.library.clone())
                        .copied_source_change_pending(&self.session)?
                    && saved.governed_memory.as_ref() == Some(&self.route)
                    && owner
                        .protected_route(&summary, saved.memory_binding.as_ref())?
                        .as_ref()
                        == Some(&self.route),
                "Protected conversation is unavailable"
            );
            ensure!(
                owner.check_protected(&self.route, &self.login, Permission::Recall)?
                    == self.revision,
                "Protected memory access changed before publication"
            );
            Ok(owner)
        }

        fn with_context<T>(
            &self,
            call: impl FnOnce(&mut ProtectedContext) -> Result<T>,
        ) -> Result<T> {
            let owner = self.current_gateway()?;
            let history = self
                .context_history
                .clone()
                .context("Protected Context is unavailable")?;
            let mut state = lock(&self.context);
            if state.is_none() {
                let (client, session) = owner.open_protected(&self.route, &self.login)?;
                *state = Some(ProtectedContext::begin(
                    client,
                    session,
                    self.route.target(),
                    &self.session,
                    &self.turn,
                    history,
                )?);
            }
            let context = state.as_mut().expect("initialized Context controller");
            context.reconcile()?;
            let result = call(context)?;
            self.current_gateway()?;
            Ok(result)
        }

        fn context_request(&self, operation: GovernedContextOperation) -> Result<MemorySelection> {
            let result_id = self.with_context(|context| context.call(operation))?;
            Ok(MemorySelection::Context { result_id })
        }
    }

    impl MemoryQuery for ProtectedQuery {
        fn initial_recall(&self, prompt: &str, config: &Config) -> Result<Option<MemorySelection>> {
            // Context mode has its own availability notice and consumer confirmation.
            if self.context_history.is_some() {
                return Ok(None);
            }
            self.invoke(
                MemoryRequest::Query {
                    query: prompt.to_owned(),
                },
                config,
            )
            .map(Some)
        }

        fn tools(&self) -> Vec<MemoryTool> {
            let mut tools = vec![MemoryTool::Query];
            if self.context_history.is_some() {
                let exact = self.context.try_lock().ok().is_some_and(|state| {
                    state
                        .as_ref()
                        .is_some_and(ProtectedContext::has_exact_tools)
                });
                tools.extend(MemoryTool::context_tools(exact));
            }
            tools
        }

        fn context_notice(&self, prompt: &str, _config: &Config) -> Result<Option<String>> {
            if self.context_history.is_none() {
                return Ok(None);
            }
            self.with_context(|context| {
                context.call(GovernedContextOperation::Notice {
                    prompt: prompt.into(),
                })
            })
        }

        fn context_projections(&self, ids: &[String]) -> Result<Vec<ContextProjection>> {
            self.with_context(|context| Ok(context.projections(ids)))
        }

        fn prepare_context(&self, projections: &[ContextProjection]) -> Result<ContextHandoff> {
            self.with_context(|context| context.prepare(projections))
        }

        fn settle_context(&self, operation: &str, received: bool) -> Result<()> {
            // The provider's receipt is already known here. Persist its status
            // before attempting the next round's privileged service access.
            let mut state = lock(&self.context);
            state
                .as_mut()
                .context("Unknown protected Context delivery")?
                .record_receipt(operation, received)?;
            drop(state);
            self.with_context(|_| Ok(()))
        }

        fn invoke(&self, request: MemoryRequest, config: &Config) -> Result<MemorySelection> {
            let query =
                match request {
                    MemoryRequest::Query { query } => query,
                    MemoryRequest::Context {
                        question,
                        earlier_packages,
                    } => {
                        let result_id = self.with_context(|context| {
                            context.retrieve(
                                question,
                                earlier_packages,
                                self.admitted_ns,
                                &self.calendar_zone,
                            )
                        })?;
                        return Ok(MemorySelection::Context { result_id });
                    }
                    MemoryRequest::ArchiveRead { reference } => {
                        return self.context_request(GovernedContextOperation::Exact {
                            kind: MemoryContextFollowUp::Archive,
                            reference,
                        });
                    }
                    MemoryRequest::EchoRead { reference } => {
                        return self.context_request(GovernedContextOperation::Exact {
                            kind: MemoryContextFollowUp::Echo,
                            reference,
                        });
                    }
                    MemoryRequest::MemoryRead { reference } => {
                        return self.context_request(GovernedContextOperation::Exact {
                            kind: MemoryContextFollowUp::Memory,
                            reference,
                        });
                    }
                    MemoryRequest::ContextTraverse { reference } => {
                        return self.context_request(GovernedContextOperation::Exact {
                            kind: MemoryContextFollowUp::Traverse,
                            reference,
                        });
                    }
                    _ => return Ok(MemorySelection::Rejected {
                        code: "unavailable",
                        message:
                            "This memory operation is unavailable for the protected conversation"
                                .into(),
                    }),
                };
            let query = query.trim().to_owned();
            ensure!(
                !query.is_empty() && query.len() <= 8192,
                "Enter a bounded memory query"
            );
            let owner = self.current_gateway()?;
            let content = owner.operate_protected(
                &self.route,
                &self.login,
                GovernedRelOperation::Recall {
                    query,
                    turn: self.turn.clone(),
                    limit: 8,
                },
            )?;
            let encoded = content.to_string();
            ensure!(
                !mercury_engine::memory_capture::contains_inline_data(&encoded)
                    && (config.api_key.is_empty() || !encoded.contains(&config.api_key)),
                "The protected memory result contains excluded content"
            );
            let count = content["preview"]["ranked"].as_array().map_or(0, Vec::len);
            let checked = self.clone();
            Ok(MemorySelection::Result {
                count,
                content,
                check_disclosure: Box::new(move || checked.current_gateway().map(|_| ())),
            })
        }
    }

    pub(super) fn query(
        gateway: &Arc<Shared>,
        session: &LiveSession,
        receipt: &Receipt,
    ) -> Option<(Arc<dyn MemoryQuery>, PolicyRevision)> {
        let route = receipt.governed_memory.clone()?;
        let login = receipt.verified_login.clone()?;
        let (catalog, actor) = gateway.governed_actor(&route, &login).ok()?;
        let revision = catalog
            .authorize(&actor, &[route.request(Permission::Recall)])
            .ok()?;
        let summary = lock(&session.summary);
        let settings =
            mercury_engine::settings::ProfileSettings::load(gateway.library.root()).ok()?;
        let calendar_zone = if settings.timezone.is_empty() {
            "UTC".into()
        } else {
            settings.timezone
        };
        let context_history = settings
            .memory_context_enabled
            .then(|| {
                let phy = actor.phy()?;
                let mut requests = [
                    Permission::Recall,
                    Permission::Browse,
                    Permission::ReadMemory,
                    Permission::SearchArchive,
                    Permission::ReadArchive,
                    Permission::ReadEcho,
                ]
                .into_iter()
                .map(|permission| route.request(permission))
                .collect::<Vec<_>>();
                requests.push(AccessRequest::Scope {
                    scope: route.scope,
                    permission: Permission::UseSession,
                });
                requests.push(AccessRequest::Phy {
                    owner: phy,
                    permission: Permission::ReadPhy,
                });
                (catalog.authorize(&actor, &requests).ok()? == revision)
                    .then(|| ContextHistory::new(summary.directory.join("governed-memory-context")))
            })
            .flatten();
        let query = Arc::new(ProtectedQuery {
            gateway: Arc::downgrade(gateway),
            route,
            login,
            session: summary.id.clone(),
            turn: format!("mercury-{}-{}", summary.id, receipt.id),
            admitted_ns: receipt.admitted_ns,
            calendar_zone,
            revision,
            context_history,
            context: Arc::new(StdMutex::new(None)),
        });
        Some((query, revision))
    }
}

#[cfg(feature = "reliquary")]
pub(super) fn turn_query(
    gateway: &Arc<Shared>,
    session: &LiveSession,
    receipt: &Receipt,
) -> Option<(
    Arc<dyn mercury_engine::native_memory::MemoryQuery>,
    reliquary_governance::PolicyRevision,
)> {
    service::query(gateway, session, receipt)
}
