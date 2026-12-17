//! `groups.list_all`: the private owner of a shared host reads every served
//! profile's groups, and nobody bound to one profile learns of its siblings.
use mercury_engine::Config;
use mercury_gateway::{
    GatewayConfig, GatewayHost, SessionGrant, SessionOperation,
    client::{ClientOptions, GatewayClient},
    owner::{self, OwnerConnection},
};
use mercury_library::Library;
use serde_json::{Value, json};
use std::{net::SocketAddr, path::Path};
use tempfile::TempDir;

fn config(home: &Path) -> GatewayConfig {
    GatewayConfig::new(
        home,
        Config {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "host-groups-fixture".into(),
            ..Default::default()
        },
    )
}

/// Two bots and the named groups, written before the profile is served.
fn seed(home: &Path, groups: &[&str]) -> Vec<String> {
    let library = Library::open(home).unwrap();
    let members: Vec<String> = ["Ada", "Bo"]
        .iter()
        .map(|name| library.create_bot(name, "", "", "").unwrap().name)
        .collect();
    groups
        .iter()
        .map(|name| library.create_group(name, &members).unwrap().id)
        .collect()
}

async fn private(owner: &OwnerConnection) -> GatewayClient {
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    client
}

fn rows(page: &Value) -> Vec<(&str, &str)> {
    page["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row["name"].as_str().unwrap(), row["profile"].as_str().unwrap()))
        .collect()
}

#[tokio::test]
async fn the_host_owner_lists_and_opens_groups_across_served_profiles_only() {
    let sandbox = TempDir::new().unwrap();
    let registry = Library::open(sandbox.path().join("data")).unwrap();
    let alpha_home = registry.create_profile("alpha").unwrap().path;
    let beta_home = registry.create_profile("beta").unwrap().path;
    let unserved_home = registry.create_profile("unserved").unwrap().path;
    seed(&alpha_home, &["Planning", "Alpha only"]);
    let beta_groups = seed(&beta_home, &["Planning", "Zeta"]);
    seed(&unserved_home, &["Never served"]);

    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let alpha = host.start_profile(config(&alpha_home)).await.unwrap();
    let beta = host.start_profile(config(&beta_home)).await.unwrap();
    let alpha_owner = private(&alpha).await;
    let beta_owner = private(&beta).await;

    // Either profile's private owner sees the same host inventory, repeated names included.
    let all = alpha_owner.request("groups.list_all", json!({})).await.unwrap();
    let expected = [("Alpha only", "alpha"), ("Planning", "alpha"), ("Planning", "beta"), ("Zeta", "beta")];
    assert_eq!(rows(&all), expected);
    assert_eq!(all["next_offset"], Value::Null);
    assert_eq!(all["unread_profiles"], json!([]));
    assert_eq!(all["groups"][0]["members"].as_array().unwrap().len(), 2);
    let again = beta_owner.request("groups.list_all", json!({})).await.unwrap();
    assert_eq!(again, all);

    // Pages cover the merged list once.
    let first = alpha_owner.request("groups.list_all", json!({"limit":3})).await.unwrap();
    assert_eq!(rows(&first), expected[..3]);
    assert_eq!(first["next_offset"], 3);
    let rest = alpha_owner.request("groups.list_all", json!({"limit":3,"offset":3})).await.unwrap();
    assert_eq!(rows(&rest), expected[3..]);
    assert_eq!(rest["next_offset"], Value::Null);
    let past = alpha_owner.request("groups.list_all", json!({"offset":9})).await.unwrap();
    assert_eq!((rows(&past).len(), &past["next_offset"]), (0, &Value::Null));
    for bad in [json!({"limit":0}), json!({"limit":201}), json!({"limit":"3"}), json!({"offset":-1})] {
        assert!(alpha_owner.request("groups.list_all", bad).await.is_err());
    }

    // A row names the profile that owns it, and the group opens there and nowhere else.
    let row = &all["groups"][2];
    assert_eq!(row["id"], beta_groups[0]);
    let owning = owner::discover(Path::new(row["profile_id"].as_str().unwrap())).await.unwrap().unwrap();
    assert_eq!(owning.api_base_url(), beta.api_base_url());
    let selected = private(&owning).await;
    let opened = selected.request("groups.open", json!({"group_id":row["id"]})).await.unwrap();
    assert_eq!(opened["group"]["id"], row["id"]);
    let session = opened["session_id"].as_str().unwrap();
    assert!(Library::open(&beta_home).unwrap().session(session).is_ok());
    assert!(Library::open(&alpha_home).unwrap().session(session).is_err());
    assert!(alpha_owner.request("groups.open", json!({"group_id":row["id"]})).await.is_err());

    // A client bound to one profile cannot read the host.
    let bound = GatewayClient::new(ClientOptions::default());
    let grant = SessionGrant {
        actor: "bound".into(),
        sessions: [session.to_owned()].into(),
        operations: [SessionOperation::Discover, SessionOperation::Read].into(),
    };
    beta.connect_scoped(&bound, grant).await.unwrap();
    assert!(bound.request("groups.list_all", json!({})).await.is_err());
    let discovered = bound.request("rpc.discover", json!({})).await.unwrap();
    assert!(!discovered["methods"].as_array().unwrap().contains(&json!("groups.list_all")));

    // A deleted group leaves the inventory.
    beta_owner.request("groups.delete", json!({"group_id":beta_groups[1]})).await.unwrap();
    let after = alpha_owner.request("groups.list_all", json!({})).await.unwrap();
    assert_eq!(rows(&after), expected[..3]);

    // An unreadable store is named, and the readable profiles are still listed.
    let store = beta_home.join("groups.json");
    let saved = std::fs::read(&store).unwrap();
    std::fs::write(&store, b"not a group list").unwrap();
    let partial = alpha_owner.request("groups.list_all", json!({})).await.unwrap();
    assert_eq!(rows(&partial), expected[..2]);
    assert_eq!(partial["unread_profiles"], json!(["beta"]));
    std::fs::write(&store, saved).unwrap();

    // A profile that stopped being served is no longer listed or reported unread.
    drop((beta_owner, selected, bound));
    assert!(host.stop_profile(&beta_home).await.unwrap());
    let alone = alpha_owner.request("groups.list_all", json!({})).await.unwrap();
    assert_eq!(rows(&alone), expected[..2]);
    assert_eq!(alone["unread_profiles"], json!([]));
    drop(alpha_owner);
    host.shutdown().await.unwrap();
}
