use crate::{fallback::FallbackProvider, models::GenerationOptions, settings::ProfileSettings};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DelegationSettings {
    pub default_role: String,
    /// Resume eligible background children on their next attended parent turn.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub auto_resume: bool,
    pub roles: BTreeMap<String, DelegationRole>,
    pub routes: BTreeMap<String, FallbackProvider>,
}

impl Default for DelegationSettings {
    fn default() -> Self {
        Self {
            default_role: "default".into(),
            auto_resume: false,
            roles: BTreeMap::new(),
            routes: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DelegationRole {
    pub routes: BTreeSet<String>,
    pub max_depth: usize,
    pub max_concurrent: usize,
    pub max_turns: Option<usize>,
    pub timeout_seconds: Option<u64>,
    pub max_output_tokens: Option<u32>,
    pub allow_background: bool,
    pub allow_profile_fallbacks: bool,
    pub file_tools: bool,
    pub terminal_tools: bool,
    pub mcp_tools: bool,
    pub memory_tool: bool,
}

impl Default for DelegationRole {
    fn default() -> Self {
        Self {
            routes: BTreeSet::from(["parent".into()]),
            max_depth: 1,
            max_concurrent: super::MAX_CONCURRENT,
            max_turns: None,
            timeout_seconds: None,
            max_output_tokens: None,
            allow_background: false,
            allow_profile_fallbacks: false,
            file_tools: true,
            terminal_tools: true,
            mcp_tools: true,
            memory_tool: true,
        }
    }
}

impl DelegationSettings {
    pub(crate) fn validate(&self) -> Result<()> {
        fn valid(name: &str) -> bool {
            !name.is_empty()
                && name.len() <= 64
                && name.bytes().all(|ch| {
                    ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, b'-' | b'_')
                })
        }
        ensure!(
            self.default_role == "default" || self.roles.contains_key(&self.default_role),
            "The default delegation role must exist"
        );
        for (name, route) in &self.routes {
            ensure!(
                valid(name) && name != "parent",
                "Invalid named delegation route"
            );
            crate::fallback::validate(std::slice::from_ref(route))?;
        }
        for (name, role) in &self.roles {
            ensure!(valid(name), "Invalid delegation role");
            ensure!(
                role.routes
                    .iter()
                    .all(|route| route == "parent" || self.routes.contains_key(route)),
                "The delegation role refers to an unknown route"
            );
            ensure!(
                role.max_depth <= 8 && (1..=super::MAX_TASKS).contains(&role.max_concurrent),
                "Delegation roles support depth 0–8 and 1–6 simultaneous children"
            );
            ensure!(
                role.max_turns.is_none_or(|n| (1..=1000).contains(&n))
                    && role
                        .timeout_seconds
                        .is_none_or(|n| (1..=86400).contains(&n))
                    && role
                        .max_output_tokens
                        .is_none_or(|n| (1..=1_048_576).contains(&n)),
                "Invalid delegation resource budget"
            );
        }
        Ok(())
    }

    pub(super) fn role(&self, name: &str) -> Option<DelegationRole> {
        self.roles.get(name).cloned().or_else(|| {
            (name == "default").then(|| DelegationRole {
                allow_profile_fallbacks: true,
                ..DelegationRole::default()
            })
        })
    }
}

#[derive(Clone)]
pub(crate) struct ChildGrant {
    pub(super) role: String,
    pub(super) remaining_depth: usize,
    pub(super) limits: DelegationRole,
    pub(super) approval_mode: String,
}

impl ChildGrant {
    pub(crate) fn may_delegate(&self) -> bool {
        self.remaining_depth > 0
    }
    pub(crate) fn may_fallback(&self) -> bool {
        self.limits.allow_profile_fallbacks
    }

    pub(crate) fn apply(&self, settings: &mut ProfileSettings, options: &mut GenerationOptions) {
        settings.file_tools &= self.limits.file_tools;
        settings.terminal_tools &= self.limits.terminal_tools;
        settings.mcp_tools &= self.limits.mcp_tools;
        settings.memory_tool &= self.limits.memory_tool;
        if let Some(cap) = self.limits.max_turns {
            settings.max_turns = settings.max_turns.min(cap);
        }
        if let Some(cap) = self.limits.max_output_tokens {
            options.max_output_tokens = Some(
                options
                    .max_output_tokens
                    .map_or(cap, |value| value.min(cap)),
            );
        }
        let strictness = |mode: &str| match mode {
            "manual" => 2,
            "smart" => 1,
            _ => 0,
        };
        if strictness(&settings.approval_mode)
            .cmp(&strictness(&self.approval_mode))
            .is_lt()
        {
            settings.approval_mode.clone_from(&self.approval_mode);
        }
    }

    pub(super) fn child(
        name: &str,
        approved: DelegationRole,
        settings: &ProfileSettings,
        parent: Option<&Self>,
        background: bool,
    ) -> Result<Self> {
        fn cap<T: Ord + Copy>(requested: Option<T>, parent: Option<T>) -> Option<T> {
            match (requested, parent) {
                (Some(requested), Some(parent)) => Some(requested.min(parent)),
                (requested, parent) => requested.or(parent),
            }
        }
        let mut limits = approved;
        let mut depth = limits.max_depth;
        if let Some(parent) = parent {
            ensure!(
                !background,
                "Only the conversation can start background delegation"
            );
            ensure!(
                parent.role == name,
                "A child must delegate within its own role"
            );
            depth = depth.min(parent.remaining_depth);
            limits
                .routes
                .retain(|route| parent.limits.routes.contains(route));
            limits.max_concurrent = limits.max_concurrent.min(parent.limits.max_concurrent);
            limits.max_turns = cap(limits.max_turns, parent.limits.max_turns);
            limits.timeout_seconds = cap(limits.timeout_seconds, parent.limits.timeout_seconds);
            limits.max_output_tokens =
                cap(limits.max_output_tokens, parent.limits.max_output_tokens);
            limits.file_tools &= parent.limits.file_tools;
            limits.terminal_tools &= parent.limits.terminal_tools;
            limits.mcp_tools &= parent.limits.mcp_tools;
            limits.memory_tool &= parent.limits.memory_tool;
            limits.allow_background = false;
            limits.allow_profile_fallbacks &= parent.limits.allow_profile_fallbacks;
        }
        ensure!(
            depth > 0,
            "This delegation role has reached its depth limit"
        );
        ensure!(
            !background || limits.allow_background,
            "This delegation role requires a foreground join"
        );
        limits.file_tools &= settings.file_tools;
        limits.terminal_tools &= settings.terminal_tools;
        limits.mcp_tools &= settings.mcp_tools;
        limits.memory_tool &= settings.memory_tool;
        limits.max_turns = cap(limits.max_turns, Some(settings.max_turns));
        Ok(Self {
            role: name.into(),
            remaining_depth: depth - 1,
            limits,
            approval_mode: settings.approval_mode.clone(),
        })
    }
}

#[test]
fn a_nested_child_keeps_its_role_and_parent_limits() {
    let settings = ProfileSettings {
        terminal_tools: false,
        max_turns: 9,
        approval_mode: "manual".into(),
        ..Default::default()
    };
    let original = DelegationRole {
        max_depth: 2,
        max_concurrent: 1,
        max_turns: Some(3),
        timeout_seconds: Some(30),
        max_output_tokens: Some(128),
        allow_background: true,
        file_tools: false,
        ..Default::default()
    };
    let parent = ChildGrant::child("research", original, &settings, None, false).unwrap();
    let later = DelegationRole {
        routes: BTreeSet::from(["parent".into(), "new".into()]),
        max_depth: 8,
        max_concurrent: 6,
        max_output_tokens: Some(256),
        allow_background: true,
        ..Default::default()
    };
    assert!(ChildGrant::child("research", later.clone(), &settings, Some(&parent), true).is_err());
    assert!(ChildGrant::child("other", later.clone(), &settings, Some(&parent), false).is_err());
    let child = ChildGrant::child("research", later, &settings, Some(&parent), false).unwrap();
    assert!(!child.may_delegate());
    assert!(!child.limits.allow_background);
    assert_eq!(child.limits.routes, BTreeSet::from(["parent".into()]));
    assert_eq!(child.limits.max_concurrent, 1);
    assert_eq!(child.limits.timeout_seconds, Some(30));
    let mut next = ProfileSettings::default();
    let mut options = GenerationOptions {
        max_output_tokens: Some(256),
        ..Default::default()
    };
    child.apply(&mut next, &mut options);
    assert!(!next.file_tools && !next.terminal_tools);
    assert_eq!(next.max_turns, 3);
    assert_eq!(next.approval_mode, "manual");
    assert_eq!(options.max_output_tokens, Some(128));
}

#[test]
fn delegation_role_names_accept_only_the_documented_alphabet_and_length() {
    for (name, allowed) in [
        ("a-0_z".to_owned(), true),
        ("a".repeat(64), true),
        (String::new(), false),
        ("a".repeat(65), false),
        ("Research".into(), false),
        ("a/b".into(), false),
    ] {
        let policy = DelegationSettings {
            roles: BTreeMap::from([(name.clone(), DelegationRole::default())]),
            ..Default::default()
        };
        assert_eq!(policy.validate().is_ok(), allowed, "{name:?}");
    }
}

#[test]
fn nested_delegation_intersects_live_tools_and_pins_approval() {
    let enabled = ProfileSettings {
        file_tools: true,
        terminal_tools: true,
        mcp_tools: true,
        memory_tool: true,
        approval_mode: "smart".into(),
        ..Default::default()
    };
    let disabled = ProfileSettings {
        file_tools: false,
        terminal_tools: false,
        mcp_tools: false,
        memory_tool: false,
        ..enabled.clone()
    };
    let role = DelegationRole {
        max_depth: 2,
        allow_profile_fallbacks: true,
        ..Default::default()
    };
    let allowed = ChildGrant::child("research", role.clone(), &enabled, None, false).unwrap();
    assert!(allowed.may_delegate());
    assert!(allowed.may_fallback());
    assert!(DelegationSettings::default().role("default").unwrap().allow_profile_fallbacks);

    let denied_role = DelegationRole {
        allow_profile_fallbacks: false,
        ..role.clone()
    };
    let parent = ChildGrant::child("research", denied_role, &disabled, None, false).unwrap();
    let nested = ChildGrant::child("research", role, &enabled, Some(&parent), false).unwrap();
    assert!(!nested.may_delegate());
    assert!(!nested.may_fallback());
    let mut live = enabled.clone();
    live.approval_mode = "off".into();
    let mut options = GenerationOptions::default();
    nested.apply(&mut live, &mut options);
    assert_eq!(
        [live.file_tools, live.terminal_tools, live.mcp_tools, live.memory_tool],
        [false; 4]
    );
    assert_eq!(live.approval_mode, "smart");

    let mut live = disabled;
    live.approval_mode = "manual".into();
    allowed.apply(&mut live, &mut options);
    assert!(!live.mcp_tools);
    assert_eq!(live.approval_mode, "manual");
}
