//! Read-only stock client inventories. No management actions are forwarded.
use super::*;
use auth::{Access, error, protected};
use mercury_engine::skill_catalog;

#[derive(Clone, Copy)]
enum Inventory {
    Skills,
    Jobs,
    Servers,
    Providers,
    Plugins,
}

pub(super) fn routes() -> Router<Arc<Shared>> {
    [
        ("/api/skills", Inventory::Skills),
        ("/api/cron/jobs", Inventory::Jobs),
        ("/api/mcp/servers", Inventory::Servers),
        ("/api/providers", Inventory::Providers),
        ("/api/plugins", Inventory::Plugins),
    ]
    .into_iter()
    .fold(Router::new(), |router, (path, kind)| {
        router.route(path, get(read).layer(axum::Extension(kind)))
    })
}

#[derive(Deserialize)]
struct Scope {
    profile: Option<String>,
}

async fn read(
    access: Access,
    State(shared): State<Arc<Shared>>,
    Query(scope): Query<Scope>,
    axum::Extension(kind): axum::Extension<Inventory>,
) -> Response {
    if !access.provider_admin()
        || !rest::profile_matches(
            &shared,
            scope.profile.as_deref(),
            matches!(kind, Inventory::Jobs),
        )
    {
        return error(
            StatusCode::FORBIDDEN,
            "This inventory requires the current profile owner",
        );
    }
    let unavailable = || {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Profile inventory unavailable",
        )
    };
    if matches!(kind, Inventory::Plugins) {
        return match shared.rpc_plugins_manage(&json!({"action":"list"})).await {
            Ok(value) => protected(value),
            Err(_) => unavailable(),
        };
    }
    match tokio::task::spawn_blocking(move || inventory(&shared, kind)).await {
        Ok(Ok(value)) => protected(value),
        _ => unavailable(),
    }
}

fn inventory(shared: &Shared, kind: Inventory) -> Result<Value> {
    let root = shared.library.root();
    match kind {
        Inventory::Skills => {
            let status = skill_catalog::status(root)?;
            let entries: HashMap<_, _> = skill_catalog::entries()
                .iter()
                .map(|e| (e.id.as_str(), e))
                .collect();
            Ok(Value::Array(
                status
                    .installed
                    .iter()
                    .map(|id| {
                        let entry = entries.get(id.as_str());
                        let name = id.rsplit('/').next().unwrap_or(id);
                        json!({"id":id,"name":name,"enabled":!status.disabled.contains(id),
                    "description":entry.map_or("",|e|e.description.as_str()),
                    "category":entry.map_or("general",|e|e.category.as_str())})
                    })
                    .collect(),
            ))
        }
        Inventory::Jobs => Ok(Value::Array(
            shared
                .scheduler
                .jobs()?
                .iter()
                .map(|job| {
                    let mut row = methods::cron_job_row(job);
                    row["id"] = json!(job.id);
                    row["profile"] = json!(shared.profile_name);
                    row
                })
                .collect(),
        )),
        Inventory::Servers => {
            let summary = mercury_engine::connector::summary(root)?;
            let servers: Vec<_> = (!summary.url.is_empty())
                .then(|| {
                    json!({
                        "name":"mcp","transport":"http","url":summary.url,"command":null,
                        "args":[],"env":{},"auth":summary.has_token.then_some("bearer"),
                        "enabled":true,"tools":null,"source":"config","plugin":null
                    })
                })
                .into_iter()
                .collect();
            Ok(json!({"servers":servers}))
        }
        Inventory::Providers => {
            let config = shared.provider();
            let mut providers = vec![json!({"id":"current","name":provider_label(&config),
                "model":config.model,"is_current":true})];
            for entry in provider_catalog::entries(root)? {
                if !entry.config.contains_credential(&entry.name) {
                    providers.push(json!({"id":entry.id,"name":entry.name,"model":entry.config.model,"is_current":false}));
                }
            }
            Ok(json!({"providers":providers}))
        }
        Inventory::Plugins => unreachable!("plugin listing uses the async gateway handler"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mobile_inventories_require_auth_and_stay_in_profile() {
        let home = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(GatewayConfig::new(
            home.path(),
            Config {
                base_url: "http://127.0.0.1:1/v1".into(),
                model: "fixture".into(),
                api_key: "private-fixture-value".into(),
                ..Default::default()
            },
        ))
        .await
        .unwrap();
        let client = reqwest::Client::new();
        for (path, key) in [
            ("skills", ""),
            ("cron/jobs", ""),
            ("mcp/servers", "servers"),
            ("plugins", "plugins"),
            ("providers", "providers"),
        ] {
            let url = format!("{}/api/{path}", gateway.http_url());
            assert_eq!(
                client.get(&url).send().await.unwrap().status(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                client
                    .get(format!("{url}?profile=another"))
                    .bearer_auth(gateway.token())
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::FORBIDDEN
            );
            let response = client
                .get(&url)
                .bearer_auth(gateway.token())
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let data: Value = response.json().await.unwrap();
            assert!(!data.to_string().contains("private-fixture-value"));
            let rows = if key.is_empty() { &data } else { &data[key] };
            assert!(rows.is_array(), "{path}");
            if path == "skills" {
                assert!(rows[0]["enabled"].is_boolean());
            }
            if path == "providers" {
                assert_eq!(rows[0]["model"], "fixture");
            }
        }
        gateway.shutdown().await.unwrap();
    }
}
