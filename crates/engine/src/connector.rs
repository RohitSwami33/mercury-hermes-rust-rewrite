//! Profile override of the existing HTTP MCP transport, scoped to the exact
//! configured URL. Environment-based setups keep working without migration.
//!
//! Named servers live in [`crate::mcp_store`]; this module owns the effective
//! view: the store file when present, otherwise the legacy single endpoint
//! (`mcp-endpoint.json`, migrated as the default server named `mcp` on first
//! mutation), otherwise the `MERCURY_MCP_URL` environment endpoint.
use crate::mcp::Mcp;
use anyhow::{Context,Result,ensure};
use reqwest::Url;
use serde::{Deserialize,Serialize};
use std::{collections::BTreeMap, fs, io::Write, path::Path};

#[derive(Default,Deserialize,Serialize,PartialEq)]
struct Endpoint {url:String,token:Option<String>}
#[derive(Clone,Default)]
pub struct Summary{pub url:String,pub has_token:bool,pub environment:bool}
fn read(root:&Path)->Result<Option<Endpoint>>{
    let path=root.join("mcp-endpoint.json");
    match fs::symlink_metadata(&path){
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(None),
        Err(e)=>Err(e.into()),
        Ok(metadata)=>{ensure!(metadata.is_file()&&metadata.len()<=32768,"Invalid MCP configuration file");Ok(Some(serde_json::from_reader(fs::File::open(path)?)?))}
    }
}
fn effective(root:&Path)->Result<(Endpoint,bool)>{
    match read(root)?{
        Some(ep)=>Ok((ep,false)),
        None=>Ok((Endpoint{url:crate::environment::nonempty("MERCURY_MCP_URL")?.unwrap_or_default(),token:crate::environment::var("MERCURY_MCP_TOKEN")?},true))
    }
}
pub fn summary(root:&Path)->Result<Summary>{
    if crate::mcp_store::exists(root){
        let servers=crate::mcp_store::read(root)?;
        return Ok(match servers.iter().find(|server|server.name==crate::mcp_store::DEFAULT_NAME){
            Some(server)=>Summary{url:server.url.clone(),has_token:server.has_token(),environment:false},
            None=>Summary::default(),
        });
    }
    let (ep,environment)=effective(root)?;
    let url=if ep.url.is_empty(){String::new()}else{validated(&ep.url)?.to_string()};
    Ok(Summary{url,has_token:ep.token.as_deref().is_some_and(|s|!s.is_empty()),environment})
}
pub fn validated(url:&str)->Result<Url>{
    let url=Url::parse(url.trim()).context("Invalid MCP server URL")?;
    ensure!(url.scheme()=="https" || (url.scheme()=="http" && matches!(url.host_str(),Some("localhost"|"127.0.0.1"|"[::1]"))),"MCP requires HTTPS or a loopback HTTP endpoint");
    ensure!(url.host().is_some()&&url.username().is_empty()&&url.password().is_none()&&url.query().is_none()&&url.fragment().is_none(),"Enter an MCP URL without embedded credentials, query or fragment");
    Ok(url)
}
pub fn save(root:&Path,url:&str,new_key:&str,clear_key:bool)->Result<Summary>{
    if crate::mcp_store::exists(root){
        // The named-server store owns the default entry now; the token rules
        // below mirror the legacy path exactly (kept only for the same URL).
        let current=servers(root)?;
        let old=current.iter().find(|server|server.name==crate::mcp_store::DEFAULT_NAME).cloned();
        let url=if url.trim().is_empty(){String::new()}else{validated(url)?.to_string()};
        ensure!(url.len()<8192&&new_key.len()<8192&&!new_key.chars().any(char::is_control),"Endpoint URL or credential is invalid");
        let same=old.as_ref().is_some_and(|old|old.url==url);
        let token=if clear_key||url.is_empty(){None}else if !new_key.is_empty(){Some(new_key.to_owned())}else if same{old.as_ref().and_then(|server|server.token.clone())}else{None};
        let headers=old.as_ref().map_or_else(BTreeMap::new,|server|server.headers.clone());
        let enabled=old.as_ref().is_none_or(|server|server.enabled);
        crate::mcp_store::mutate(root,current,move|servers|{
            let entry=crate::mcp_store::Server{name:crate::mcp_store::DEFAULT_NAME.to_owned(),url:url.clone(),headers,token,enabled};
            match servers.iter().position(|server|server.name==crate::mcp_store::DEFAULT_NAME){
                Some(index) if !url.is_empty()=>servers[index]=entry,
                Some(index)=>{servers.remove(index);},
                None if !url.is_empty()=>servers.push(entry),
                None=>{},
            }
            Ok(())
        })?;
        return summary(root);
    }
    let lock=fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(root.join("mcp-endpoint.lock"))?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let (old,_)=effective(root)?;
    let url=if url.trim().is_empty(){String::new()}else{validated(url)?.to_string()};
    ensure!(url.len()<8192&&new_key.len()<8192&&!new_key.chars().any(char::is_control),"Endpoint URL or credential is invalid");
    let same=validated(&old.url).is_ok_and(|old|old.as_str()==url);
    let token=if clear_key||url.is_empty(){None}else if !new_key.is_empty(){Some(new_key.to_owned())}else if same{old.token}else{None};
    let token=token.map(|token|if crate::secret::is_sealed(&token){Ok(token)}else{crate::secret::seal(root,&token)}).transpose()?;
    let endpoint=Endpoint{url,token};
    let mut temp=tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer_pretty(&mut temp,&endpoint)?;temp.flush()?;temp.as_file().sync_all()?;
    temp.persist(root.join("mcp-endpoint.json"))?;
    summary(root)
}

/// The effective named servers: store entries when a store file exists, else
/// the legacy single endpoint as `mcp` (or the environment endpoint as `mcp`
/// when no file exists), else none. Reads never write; the migration is
/// persisted by the first mutation through the store.
pub fn servers(root:&Path)->Result<Vec<crate::mcp_store::Server>>{
    if crate::mcp_store::exists(root){return crate::mcp_store::read(root)}
    let (endpoint,_)=effective(root)?;
    if endpoint.url.trim().is_empty(){return Ok(Vec::new())}
    Ok(vec![crate::mcp_store::Server{
        name:crate::mcp_store::DEFAULT_NAME.to_owned(),
        url:validated(&endpoint.url)?.to_string(),
        headers:BTreeMap::new(),
        token:endpoint.token,
        enabled:true,
    }])
}

pub fn server(root:&Path,name:&str)->Result<Option<crate::mcp_store::Server>>{
    Ok(servers(root)?.into_iter().find(|server|server.name==name))
}

/// Add a named HTTP server. `token` is a plain credential (the caller has
/// already stripped any `Bearer ` scheme); it is sealed into the store.
pub fn add_server(root:&Path,name:&str,url:&str,headers:BTreeMap<String,String>,token:Option<&str>,enabled:bool)->Result<crate::mcp_store::Server>{
    let name=crate::mcp_store::validate_name(name)?;
    let url=validated(url)?.to_string();
    crate::mcp_store::validate_headers(&headers)?;
    let token=token.map(crate::mcp_store::normalize_credential).transpose()?;
    let base=servers(root)?;
    ensure!(!base.iter().any(|server|server.name==name),"server '{name}' already exists");
    let entry=crate::mcp_store::Server{name:name.clone(),url,headers,token,enabled};
    let written=crate::mcp_store::mutate(root,base,move|servers|{let added=entry.name.clone();ensure!(!servers.iter().any(|server|server.name==added),"server '{added}' already exists");servers.push(entry);Ok(())})?;
    Ok(written.into_iter().find(|server|server.name==name).context("Added MCP server was not persisted")?)
}

pub fn remove_server(root:&Path,name:&str)->Result<bool>{
    let base=servers(root)?;
    if !base.iter().any(|server|server.name==name){return Ok(false)}
    crate::mcp_store::mutate(root,base,|servers|{servers.retain(|server|server.name!=name);Ok(())})?;
    Ok(true)
}

pub fn set_server_api_key(root:&Path,name:&str,value:&str)->Result<crate::mcp_store::Server>{
    let token=crate::mcp_store::normalize_credential(value)?;
    let base=servers(root)?;
    ensure!(base.iter().any(|server|server.name==name),"server '{name}' not found");
    let written=crate::mcp_store::mutate(root,base,move|servers|{
        let entry=servers.iter_mut().find(|server|server.name==name).context("server not found")?;
        entry.token=Some(token);
        Ok(())
    })?;
    Ok(written.into_iter().find(|server|server.name==name).context("Updated MCP server was not persisted")?)
}

/// Expand `${VAR}` header templates from the process environment (the
/// upstream config shape); an unset variable stays literal.
fn expand_header(value:&str)->String{
    let mut out=String::with_capacity(value.len());
    let mut rest=value;
    while let Some(start)=rest.find("${"){
        out.push_str(&rest[..start]);
        let after=&rest[start+2..];
        match after.find('}'){
            Some(end) if !after[..end].is_empty()&&after[..end].chars().all(|c|c.is_ascii_alphanumeric()||c=='_')=>{
                match crate::environment::var(&after[..end]){
                    Ok(Some(resolved))=>out.push_str(&resolved),
                    _=>{out.push_str("${");out.push_str(&after[..end]);out.push('}');}
                }
                rest=&after[end+1..];
            }
            _=>{out.push_str("${");rest=after;}
        }
    }
    out.push_str(rest);
    out
}

async fn connect_entry(root:&Path,entry:&crate::mcp_store::Server)->Result<Option<Mcp>>{
    if entry.url.trim().is_empty()||!entry.enabled{return Ok(None)}
    let token=entry.token.as_deref().map(crate::secret::unseal).transpose()?;
    let url=validated(&entry.url)?;
    let headers=entry.headers.iter().map(|(name,value)|(name.clone(),expand_header(value))).collect();
    // A new credential can select a different principal at the same URL.
    let sealed_token=entry.token.as_deref().unwrap_or_default();
    let owner=if entry.name==crate::mcp_store::DEFAULT_NAME{
        crate::prompt_snapshot::identity(&["profile MCP",url.as_str(),sealed_token])
    }else{
        crate::prompt_snapshot::identity(&["profile MCP",&entry.name,url.as_str(),sealed_token])
    };
    let name=entry.name.clone();
    let filter=crate::settings::ProfileSettings::load(root)?
        .mcp_server_settings
        .remove(url.as_str())
        .unwrap_or_default()
        .tools;
    let mut server=Mcp::connect_http(url.as_str(),token,headers,&entry.name).await?;
    server.filter_tools(filter.clone());
    let snapshot=entry.clone();
    let bound_url=url.clone();
    Ok(Some(server.bound(root,owner,move|profile,settings|{
        settings.connect_profile_mcp()
            && settings.mcp_server_settings.get(bound_url.as_str()).map(|s|&s.tools).unwrap_or(&Default::default())==&filter
            && servers(profile).is_ok_and(|current|current.iter().find(|server|server.name==name)==Some(&snapshot))
    })))
}

pub(crate) async fn connect(root:&Path)->Result<Option<Mcp>>{
    match server(root,crate::mcp_store::DEFAULT_NAME)?{
        Some(entry)=>connect_entry(root,&entry).await,
        None=>Ok(None),
    }
}

/// Connect every enabled named server for one turn. A server that fails is
/// skipped (and reported in the second element) without affecting the rest.
pub(crate) async fn connect_all(root:&Path)->Result<(Vec<Mcp>,bool)>{
    let mut connected=Vec::new();
    let mut failed=false;
    for entry in servers(root)?{
        if !entry.enabled{continue}
        match connect_entry(root,&entry).await{
            Ok(Some(server))=>connected.push(server),
            Ok(None)=>{},
            Err(error)=>{failed=true;eprintln!("MCP server '{}' unavailable: {error:#}",entry.name);}
        }
    }
    Ok((connected,failed))
}

pub async fn discover(root:&Path)->Result<Vec<String>>{
    let mut server=connect(root).await?.context("Configure an MCP server first")?;
    let names=server.specs().iter().filter_map(|s|s["function"]["name"].as_str().map(str::to_owned)).collect();
    server.close().await;Ok(names)
}
/// Connect once, list the server's tools and disconnect: the `mcp.servers.test` probe.
pub async fn probe(root:&Path)->Result<Vec<serde_json::Value>>{
    probe_named(root,crate::mcp_store::DEFAULT_NAME).await
}
/// The `mcp.servers.test` probe for one named server.
pub async fn probe_named(root:&Path,name:&str)->Result<Vec<serde_json::Value>>{
    let entry=server(root,name)?.context("Configure an MCP server first")?;
    let mut server=connect_entry(root,&entry).await?.context("Configure an MCP server first")?;
    let tools=server.tool_summaries();
    server.close().await;Ok(tools)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server with three tools that answers without credentials.
    async fn three_tools() -> String {
        use axum::{Json, Router, response::IntoResponse, routing::post};
        let route = post(|Json(msg): Json<serde_json::Value>| async move {
            let reply = |result: serde_json::Value| {
                Json(serde_json::json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response()
            };
            match msg["method"].as_str().unwrap_or_default() {
                "initialize" => reply(serde_json::json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})),
                "tools/list" => {
                    let tools = ["read_file", "write_file", "delete_file"]
                        .map(|name| serde_json::json!({"name":name,"inputSchema":{"type":"object"}}));
                    reply(serde_json::json!({ "tools": tools }))
                }
                _ => axum::http::StatusCode::ACCEPTED.into_response(),
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
        url
    }

    #[tokio::test]
    async fn a_filtered_tool_is_neither_offered_nor_callable() {
        let dir = tempfile::tempdir().unwrap();
        let url = three_tools().await;
        save(dir.path(), &url, "", false).unwrap();
        let canonical = validated(&url).unwrap().to_string();
        let filter = |tools: serde_json::Value| {
            let settings = serde_json::json!({"mcp_server_settings":{(canonical.clone()):{"tools":tools}}});
            crate::settings::ProfileSettings::update(dir.path(), settings.as_object().unwrap()).unwrap();
        };
        let names = |dir: &Path| {
            let dir = dir.to_owned();
            async move {
                let mut names = discover(&dir).await.unwrap();
                names.sort();
                names
            }
        };
        assert_eq!(names(dir.path()).await, ["mcp__delete_file", "mcp__read_file", "mcp__write_file"]);

        filter(serde_json::json!({"exclude":["delete_*"]}));
        assert_eq!(names(dir.path()).await, ["mcp__read_file", "mcp__write_file"]);
        let mut server = connect(dir.path()).await.unwrap().unwrap();
        assert!(!server.contains("mcp__delete_file"));
        assert!(server.call("mcp__delete_file", &serde_json::json!({})).await.is_err());
        // A turn lists the tools again before each call; the filter still applies.
        server.refresh_tools().await.unwrap();
        assert!(!server.contains("mcp__delete_file"));
        assert!(server.contains("mcp__write_file"));
        let current = || server.current(dir.path(), &crate::settings::ProfileSettings::load(dir.path()).unwrap());
        assert!(current());
        filter(serde_json::json!({"include":["read_file"]}));
        assert!(!current(), "the previous connection must not authorize a newly excluded tool");
        server.close().await;

        // include wins over exclude, and an empty include keeps nothing.
        filter(serde_json::json!({"include":["read_file"],"exclude":["read_file"]}));
        assert_eq!(names(dir.path()).await, ["mcp__read_file"]);
        filter(serde_json::json!({"include":[]}));
        assert!(names(dir.path()).await.is_empty());
    }

    #[test]
    fn the_saved_token_is_encrypted_and_kept_until_the_server_changes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        // Saved as text by an earlier version.
        fs::write(dir.path().join("mcp-endpoint.json"), r#"{"url":"https://mcp.example/mcp","token":"fixture-token"}"#).unwrap();
        assert!(summary(dir.path()).unwrap().has_token);
        assert!(save(dir.path(), "https://mcp.example/mcp", "", false).unwrap().has_token);
        for _ in 0..2 {
            let text = fs::read_to_string(dir.path().join("mcp-endpoint.json")).unwrap();
            assert!(!text.contains("fixture-token"), "{text}");
            let token = effective(dir.path()).unwrap().0.token.unwrap();
            assert_eq!(crate::secret::unseal(&token).unwrap(), "fixture-token");
            save(dir.path(), "https://mcp.example/mcp", "", false).unwrap();
        }
        assert!(!save(dir.path(), "https://other.example/mcp", "", false).unwrap().has_token);
    }

    #[test]
    fn legacy_endpoint_migrates_as_the_default_named_server() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        fs::write(root.join("mcp-endpoint.json"), r#"{"url":"https://mcp.example/mcp","token":"fixture-token"}"#).unwrap();
        let migrated = servers(root).unwrap();
        assert_eq!(migrated.len(), 1);
        assert_eq!(migrated[0].name, "mcp");
        assert!(migrated[0].has_token());
        assert!(!crate::mcp_store::exists(root), "reads must not write the store");

        // The first mutation persists the migration with the token sealed.
        add_server(root, "files", "http://127.0.0.1:9/mcp", BTreeMap::new(), None, true).unwrap();
        let text = fs::read_to_string(root.join("mcp-servers.json")).unwrap();
        assert!(!text.contains("fixture-token"), "{text}");
        let now = servers(root).unwrap();
        assert_eq!(now.len(), 2);
        assert_eq!(
            crate::secret::unseal(now[0].token.as_deref().unwrap()).unwrap(),
            "fixture-token"
        );
        assert_eq!(summary(root).unwrap().url, "https://mcp.example/mcp");

        // The legacy save path now edits the store's default entry.
        assert!(save(root, "https://mcp.example/mcp", "", false).unwrap().has_token);
        assert_eq!(servers(root).unwrap().len(), 2);
        assert!(!save(root, "https://other.example/mcp", "", false).unwrap().has_token);

        let keyed = set_server_api_key(root, "files", "Bearer files-secret").unwrap();
        assert!(keyed.has_token());
        let text = fs::read_to_string(root.join("mcp-servers.json")).unwrap();
        assert!(!text.contains("files-secret"), "{text}");
        assert_eq!(
            crate::secret::unseal(servers(root).unwrap()[1].token.as_deref().unwrap()).unwrap(),
            "files-secret"
        );

        assert!(remove_server(root, "mcp").unwrap());
        assert_eq!(summary(root).unwrap().url, "");
        assert!(!remove_server(root, "mcp").unwrap());
        assert!(set_server_api_key(root, "mcp", "x").is_err());
        assert!(add_server(root, "files", "http://127.0.0.1:9/mcp", BTreeMap::new(), None, true).is_err());
    }

    #[tokio::test]
    async fn named_servers_connect_per_turn_with_their_own_filters() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let alpha_url = three_tools().await;
        let beta_url = three_tools().await;
        add_server(root, "alpha", &alpha_url, BTreeMap::new(), None, true).unwrap();
        add_server(root, "beta", &beta_url, BTreeMap::new(), None, true).unwrap();
        let beta_canonical = validated(&beta_url).unwrap().to_string();
        let settings = serde_json::json!({"mcp_server_settings":{(beta_canonical):{"tools":{"include":["read_file"]}}}});
        crate::settings::ProfileSettings::update(root, settings.as_object().unwrap()).unwrap();

        let (mut connected, failed) = connect_all(root).await.unwrap();
        assert!(!failed);
        assert_eq!(connected.len(), 2);
        let mut exposed: Vec<String> = connected
            .iter()
            .flat_map(|server| server.specs().into_iter().filter_map(|spec| spec["function"]["name"].as_str().map(str::to_owned)).collect::<Vec<_>>())
            .collect();
        exposed.sort();
        assert_eq!(
            exposed,
            [
                "alpha__delete_file", "alpha__read_file", "alpha__write_file",
                "beta__read_file",
            ]
        );
        let settings = crate::settings::ProfileSettings::load(root).unwrap();
        assert!(connected.iter().all(|server| server.current(root, &settings)));
        assert!(remove_server(root, "beta").unwrap());
        assert!(
            connected.iter().any(|server| !server.current(root, &settings)),
            "removing a server must unbind its live connection"
        );
        for server in &mut connected {
            server.close().await;
        }

        let probed = probe_named(root, "alpha").await.unwrap();
        assert_eq!(probed.len(), 3);
        assert!(probe_named(root, "beta").await.is_err());
    }

    #[test]
    fn environment_endpoint_is_shadowed_by_file_then_store() {
        const CHILD: &str = "MERCURY_TEST_MCP_ENV_PRECEDENCE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            // No file and no store: the environment endpoint is the default.
            let env_summary = summary(root).unwrap();
            assert_eq!(env_summary.url, "http://127.0.0.1:4321/mcp");
            assert!(env_summary.environment);
            assert_eq!(servers(root).unwrap()[0].url, "http://127.0.0.1:4321/mcp");
            // A legacy file shadows the environment, as before.
            fs::write(root.join("mcp-endpoint.json"), r#"{"url":"https://file.example/mcp"}"#).unwrap();
            let file_summary = summary(root).unwrap();
            assert_eq!(file_summary.url, "https://file.example/mcp");
            assert!(!file_summary.environment);
            // Migrating into the store keeps the file's endpoint, not the env's.
            add_server(root, "other", "http://127.0.0.1:9/mcp", BTreeMap::new(), None, true).unwrap();
            let stored = servers(root).unwrap();
            assert_eq!(stored[0].name, "mcp");
            assert_eq!(stored[0].url, "https://file.example/mcp");
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "connector::tests::environment_endpoint_is_shadowed_by_file_then_store"])
            .env(CHILD, "1")
            .env("MERCURY_MCP_URL", "http://127.0.0.1:4321/mcp")
            .env_remove("HERMES_RUST_MCP_URL")
            .env_remove("MERCURY_MCP_TOKEN")
            .env_remove("HERMES_RUST_MCP_TOKEN")
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr),
        );
    }
}
