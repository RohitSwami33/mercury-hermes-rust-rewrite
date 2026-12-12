//! Select a configured proxy before issuing a health or live quota check.
use super::{configuration, provider_group, status::bounded_report};
use anyhow::{Result, ensure};
use futures_util::{StreamExt, stream};
use mercury_engine::{
    Config, ProviderKind,
    cliproxyapi::valid_group,
    credentials::EndpointStore,
    models::{cliproxyapi_management_root, cliproxyapi_status},
};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::Path,
    time::{Duration, Instant},
};

const HELP: &str = "Use /cpa for pool health, /cpa ENDPOINT [PROVIDER] for details, or /cpa quota ENDPOINT [PROVIDER] for live usage.";
const LIVE_HELP: &str = "Use /cpa quota ENDPOINT [PROVIDER]. Live quota covers Claude, Codex, xAI, Antigravity, Devin, Kimi and CPA quota plugins. Use /cpa to list configured endpoints.";

struct Instance {
    label: String,
    names: Vec<String>,
    config: Config,
}

impl Instance {
    fn key(&self) -> &str {
        self.config
            .cliproxyapi
            .as_deref()
            .map_or("", |settings| settings.management_api_key.trim())
    }

    fn imported_problem(&self) -> Option<String> {
        let profile = self.config.cliproxyapi.as_deref()?.imported.as_ref()?;
        profile.error.clone().or_else(|| {
            let name = profile.management_key_env.as_deref()?;
            if !self.key().is_empty() {
                return None;
            }
            Some(if name.is_empty() {
                "Set mgmt_key_env to a management key variable name".into()
            } else {
                format!("Set {name} to a valid CLIProxyAPI management key")
            })
        })
    }
}

fn slug(name: &str) -> String {
    name.split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase()
}

fn provider_selector(word: &str) -> Option<String> {
    if matches!(word, "kimi.ai" | "kimi.com") || valid_group(word) && word == slug(word) {
        provider_group(word)
    } else {
        None
    }
}

fn quota_provider_hint(word: &str) -> bool {
    provider_selector(word).is_some_and(|group| {
        matches!(
            group.as_str(),
            "claude" | "codex" | "xai" | "antigravity" | "devin" | "kimi" | "meta" | "plugin"
        )
    })
}

fn endpoint_choices(instances: &BTreeMap<String, Vec<Instance>>) -> String {
    let names = instances
        .values()
        .flatten()
        .filter_map(|instance| instance.names.first().map(|name| (instance, name)))
        .filter(|(instance, name)| {
            name.len() <= 128
                && name.as_str() == slug(name)
                && !instance.config.contains_credential(name)
        })
        .map(|(_, name)| name.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .take(12)
        .collect::<Vec<_>>()
        .join(", ");
    if names.is_empty() {
        String::new()
    } else {
        format!(" Known endpoints · {names}")
    }
}

fn settings(root: &Path, current: Config) -> Result<BTreeMap<String, Vec<Instance>>> {
    let mut groups = BTreeMap::<String, Vec<Instance>>::new();
    let mut add = |label: String, names: Vec<String>, config: Config| {
        if let Some(root) = cliproxyapi_management_root(&config) {
            groups.entry(root).or_default().push(Instance {
                label,
                names,
                config,
            });
        }
    };
    add("Current endpoint".into(), vec!["current".into()], current);
    let dir = root.join("providers");
    let vault = EndpointStore::open(&dir)?;
    for profile in vault
        .list()?
        .into_iter()
        .filter(|profile| profile.kind == ProviderKind::CliProxyApi)
    {
        if let Ok(config) = vault.config(&profile.id) {
            let label: String = profile
                .name
                .chars()
                .filter(|ch| !ch.is_control())
                .take(80)
                .collect();
            let mut names = vec![profile.id.to_ascii_lowercase(), slug(&label)];
            if let Some(alias) = profile.id.strip_prefix("cpa-") {
                names.push(alias.to_ascii_lowercase());
            }
            let label = if config.contains_credential(&label) {
                "Saved endpoint".into()
            } else {
                label
            };
            add(label, names, config);
        }
    }
    Ok(groups)
}

struct Target {
    instance: Instance,
    aliases: Vec<String>,
}

fn overview(instances: BTreeMap<String, Vec<Instance>>) -> Vec<Target> {
    let mut targets = Vec::new();
    for (_, aliases) in instances {
        let first = targets.len();
        let mut keys = HashSet::new();
        let mut keyless = Vec::new();
        for alias in aliases {
            if alias.imported_problem().is_some() {
                targets.push(Target { instance: alias, aliases: Vec::new() });
            } else if alias.key().is_empty() {
                keyless.push(alias);
            } else if keys.insert(super::key_digest(alias.key())) {
                targets.push(Target {
                    instance: alias,
                    aliases: Vec::new(),
                });
            } else if let Some(target) = targets[first..]
                .iter_mut()
                .find(|target| target.instance.key() == alias.key())
            {
                target.aliases.push(alias.label);
            }
        }
        // Group aliases with a working management configuration when the same proxy has one.
        let owner = targets[first..].iter().position(|target| !target.instance.key().is_empty())
            .map(|index| first + index)
            .or_else(|| {
                let instance = keyless.pop()?;
                let index = targets.len();
                targets.push(Target { instance, aliases: Vec::new() });
                Some(index)
            });
        if let Some(target) = owner.and_then(|index| targets.get_mut(index)) {
            target
                .aliases
                .extend(keyless.into_iter().map(|alias| alias.label));
        }
    }
    targets
}

pub(super) async fn run(root: &Path, current: Config, args: &str) -> Result<String> {
    let args = args.to_ascii_lowercase();
    let words: Vec<_> = args.split_whitespace().collect();
    let (live, args) = match words.strip_prefix(&["quota"]) {
        Some(rest) => (true, rest),
        None => (false, words.as_slice()),
    };
    if live && args.is_empty()
        || args
            .first()
            .is_some_and(|word| matches!(*word, "help" | "--help" | "-h"))
        || args.len() > 2
    {
        return Ok(if live { LIVE_HELP } else { HELP }.into());
    }
    let endpoint = args.first().copied();
    let provider_only = live && args.len() == 1 && endpoint.is_some_and(quota_provider_hint);
    if endpoint.is_some_and(|name| name.len() > 128 || name != slug(name)) && !provider_only {
        return Ok(if live { LIVE_HELP } else { HELP }.into());
    }
    let provider = match args.get(1) {
        Some(word) => match provider_selector(word) {
            Some(group) => Some(group),
            None => return Ok(if live { LIVE_HELP } else { HELP }.into()),
        },
        None => None,
    };
    let group = provider.as_deref();
    let root = root.to_owned();
    let owned_endpoint = endpoint.map(str::to_owned);
    let (instances, diagnostics) = tokio::task::spawn_blocking(move || {
        let instances = settings(&root, current)?;
        let diagnostics = configuration::diagnostics(&root, owned_endpoint.as_deref());
        Ok::<_, anyhow::Error>((instances, diagnostics))
    }).await??;
    if instances.is_empty() {
        return Ok(if diagnostics.is_empty() {
            "Add a CLIProxyAPI endpoint in Provider settings".into()
        } else {
            bounded_report(diagnostics.join("\n"))
        });
    }
    let detail = endpoint.is_some();
    let targets = if let Some(name) = endpoint {
        let mut matches = instances.iter().flat_map(|(root, aliases)| {
            aliases
                .iter()
                .enumerate()
                .filter_map(move |(index, alias)| {
                    alias
                        .names
                        .iter()
                        .any(|candidate| candidate == name)
                        .then_some((root, index))
                })
        });
        let Some((root, index)) = matches.next() else {
            if !diagnostics.is_empty() {
                return Ok(bounded_report(diagnostics.join("\n")));
            }
            let choices = endpoint_choices(&instances);
            return Ok(if provider_only {
                format!("Specify an endpoint before the provider in /cpa quota.{choices}")
            } else {
                format!("Unknown CLIProxyAPI endpoint.{choices}")
            });
        };
        if live && group == Some("meta") {
            return Ok("Meta live quota requires a credential-file read in CLIProxyAPI. Use /cpa ENDPOINT meta for account health.".into());
        }
        ensure!(
            matches.next().is_none(),
            "Several endpoints share that name. Use a saved endpoint ID."
        );
        let root = root.clone();
        let mut aliases = instances
            .into_iter()
            .find(|(candidate, _)| candidate == &root)
            .unwrap()
            .1;
        let instance = aliases.remove(index);
        if instance.key().is_empty() && instance.imported_problem().is_none()
            && let Some(owner) = aliases.iter().find(|alias| !alias.key().is_empty())
        {
            let name = &owner.names[0];
            let command = if live { "/cpa quota" } else { "/cpa" };
            let provider = group.map_or(String::new(), |group| format!(" {group}"));
            return Ok(format!(
                "{} uses the same proxy as {}. Use {command} {name}{provider}.",
                instance.label, owner.label
            ));
        }
        vec![Target {
            instance,
            aliases: Vec::new(),
        }]
    } else {
        overview(instances)
    };

    let deadline = Instant::now() + Duration::from_secs(110);
    let mut reports = stream::iter(targets.into_iter().enumerate())
        .map(|(index, target)| async move {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let body = if let Some(problem) = target.instance.imported_problem() {
                problem
            } else {
                match tokio::time::timeout(
                    remaining,
                    cliproxyapi_status(target.instance.config, group, detail, live),
                ).await {
                    Ok(Ok(text)) => text,
                    Ok(Err(error)) => error.to_string(),
                    Err(_) => "Account status check timed out".into(),
                }
            };
            let mut report = target.instance.label;
            if !target.aliases.is_empty() {
                report.push_str("\nSame proxy: ");
                report.push_str(&target.aliases.join(", "));
            }
            report.push('\n');
            report.push_str(&body);
            (index, report)
        })
        .buffer_unordered(4)
        .collect::<Vec<_>>()
        .await;
    reports.sort_by_key(|(index, _)| *index);
    Ok(bounded_report(
        reports
            .into_iter()
            .map(|(_, report)| report)
            .chain(diagnostics)
            .collect::<Vec<_>>()
            .join("\n\n"),
    ))
}
