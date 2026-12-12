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
        // servers() materializes an environment-sourced token, so a
        // migrated default entry reports its credential without any disk copy.
        let servers=servers(root)?;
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
    let url=if url.trim().is_empty(){String::new()}else{validated(url)?.to_string()};
    ensure!(url.len()<8192&&new_key.len()<8192&&!new_key.chars().any(char::is_control),"Endpoint URL or credential is invalid");
    // Single lock ordering: the store lock is held before the
    // store/legacy check and before any legacy write, so a racing
    // migration can never split the two files' views of the endpoint.
    let store_lock=crate::mcp_store::lock_store(root)?;
    if crate::mcp_store::exists(root){
        // The named-server store owns the default entry now. The edit is
        // decided against the entry re-read inside the store lock, so a
        // token rotated concurrently is preserved, never overwritten by
        // a stale snapshot. Token rules mirror the legacy path (kept
        // only for the same URL); secret headers drop on a URL change
        // exactly like the token, plain headers survive.
        crate::mcp_store::mutate_locked(root,&store_lock,||servers(root),move|servers|{
            match servers.iter().position(|server|server.name==crate::mcp_store::DEFAULT_NAME){
                Some(index)=>{
                    if url.is_empty(){
                        servers.remove(index);
                    }else{
                        let entry=&mut servers[index];
                        let same=entry.url==url;
                        if clear_key{
                            entry.token=None;entry.env_token=false;
                        }else if !new_key.is_empty(){
                            entry.token=Some(new_key.to_owned());entry.env_token=false;
                        }else if !same{
                            entry.token=None;entry.env_token=false;
                        }
                        if !same{
                            entry.headers.retain(|name,_|!crate::mcp_store::is_secret_header(name));
                        }
                        entry.url=url.clone();
                    }
                },
                None if !url.is_empty()=>{
                    let token=if clear_key||new_key.is_empty(){None}else{Some(new_key.to_owned())};
                    servers.push(crate::mcp_store::Server{name:crate::mcp_store::DEFAULT_NAME.to_owned(),url:url.clone(),headers:BTreeMap::new(),token,env_token:false,enabled:true});
                },
                None=>{},
            }
            Ok(())
        })?;
        drop(store_lock);
        return summary(root);
    }
    let lock=fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(root.join("mcp-endpoint.lock"))?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let (old,environment)=effective(root)?;
    let same=validated(&old.url).is_ok_and(|old|old.as_str()==url);
    if environment&&same&&new_key.is_empty()&&!clear_key{
        // The environment endpoint is being saved unchanged: leave the
        // environment authoritative instead of pinning its token to disk.
        drop(lock);drop(store_lock);
        return summary(root);
    }
    let token=if clear_key||url.is_empty(){None}else if !new_key.is_empty(){Some(new_key.to_owned())}else if same{old.token}else{None};
    let token=token.map(|token|if crate::secret::is_sealed(&token){Ok(token)}else{crate::secret::seal(root,&token)}).transpose()?;
    let endpoint=Endpoint{url,token};
    let mut temp=tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer_pretty(&mut temp,&endpoint)?;temp.flush()?;temp.as_file().sync_all()?;
    crate::history::persist_with_retry(temp,&root.join("mcp-endpoint.json"))?;
    #[cfg(unix)] fs::File::open(root)?.sync_all()?;
    drop(lock);drop(store_lock);
    summary(root)
}

/// Fill in the token of every environment-sourced entry from the current
/// environment. The value lives only in this in-memory view: the store
/// strips it again before persisting, so `MERCURY_MCP_TOKEN` rotation is
/// seen on the next read and no disk copy is ever made.
fn materialize_env_tokens(servers:&mut Vec<crate::mcp_store::Server>)->Result<()>{
    for server in servers.iter_mut(){
        if server.env_token{
            server.token=crate::environment::var("MERCURY_MCP_TOKEN")?;
        }
    }
    Ok(())
}

/// The effective named servers: store entries when a store file exists, else
/// the legacy single endpoint as `mcp` (or the environment endpoint as `mcp`
/// when no file exists), else none. Reads never write; the migration is
/// persisted by the first mutation through the store. An entry migrated
/// from the environment carries `env_token` and no persisted token; its
/// token here is the environment's current value.
pub fn servers(root:&Path)->Result<Vec<crate::mcp_store::Server>>{
    if crate::mcp_store::exists(root){
        let mut servers=crate::mcp_store::read(root)?;
        materialize_env_tokens(&mut servers)?;
        return Ok(servers);
    }
    let (endpoint,environment)=effective(root)?;
    if endpoint.url.trim().is_empty(){return Ok(Vec::new())}
    let mut servers=vec![crate::mcp_store::Server{
        name:crate::mcp_store::DEFAULT_NAME.to_owned(),
        url:validated(&endpoint.url)?.to_string(),
        headers:BTreeMap::new(),
        // An environment-sourced token stays environment-sourced across
        // the migration instead of being pinned into the store file.
        token:if environment{None}else{endpoint.token},
        env_token:environment,
        enabled:true,
    }];
    materialize_env_tokens(&mut servers)?;
    Ok(servers)
}

pub fn server(root:&Path,name:&str)->Result<Option<crate::mcp_store::Server>>{
    Ok(servers(root)?.into_iter().find(|server|server.name==name))
}

/// Add a named HTTP server. `token` is a plain credential (the caller has
/// already stripped any `Bearer ` scheme); it is sealed into the store.
pub fn add_server(root:&Path,name:&str,url:&str,mut headers:BTreeMap<String,String>,token:Option<&str>,enabled:bool)->Result<crate::mcp_store::Server>{
    let name=crate::mcp_store::validate_name(name)?;
    let url=validated(url)?.to_string();
    crate::mcp_store::normalize_header_names(&mut headers)?;
    crate::mcp_store::validate_new_headers(&headers)?;
    let token=token.map(crate::mcp_store::normalize_credential).transpose()?;
    let base=servers(root)?;
    ensure!(!base.iter().any(|server|server.name==name),"server '{name}' already exists");
    let entry=crate::mcp_store::Server{name:name.clone(),url,headers,token,env_token:false,enabled};
    let written=crate::mcp_store::mutate(root,||servers(root),move|servers|{let added=entry.name.clone();ensure!(!servers.iter().any(|server|server.name==added),"server '{added}' already exists");servers.push(entry);Ok(())})?;
    Ok(written.into_iter().find(|server|server.name==name).context("Added MCP server was not persisted")?)
}

pub fn remove_server(root:&Path,name:&str)->Result<bool>{
    // A corrupt store refuses every mutation, so the remove verb is its
    // repair path: clear the unreadable file and report the removal. The
    // boolean is decided from the entries seen inside the store lock, so
    // a racing removal reports false instead of a fabricated success.
    let base=match servers(root){
        Ok(servers)=>servers,
        Err(_) if crate::mcp_store::exists(root)=>return crate::mcp_store::remove_corrupt(root),
        Err(error)=>return Err(error),
    };
    if !base.iter().any(|server|server.name==name){return Ok(false)}
    let mut removed=false;
    crate::mcp_store::mutate(root,||servers(root),|servers|{
        let before=servers.len();
        servers.retain(|server|server.name!=name);
        removed=servers.len()<before;
        Ok(())
    })?;
    Ok(removed)
}

pub fn set_server_api_key(root:&Path,name:&str,value:&str)->Result<crate::mcp_store::Server>{
    let token=crate::mcp_store::normalize_credential(value)?;
    let base=servers(root)?;
    ensure!(base.iter().any(|server|server.name==name),"server '{name}' not found");
    let written=crate::mcp_store::mutate(root,||servers(root),move|servers|{
        let entry=servers.iter_mut().find(|server|server.name==name).with_context(||format!("server '{name}' not found"))?;
        entry.token=Some(token);
        entry.env_token=false;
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
    // An environment-sourced token is re-read from the environment at
    // connect time; a stored token is unsealed. Header values are
    // unsealed first (a no-op for plain values and `${VAR}` templates)
    // and only then expanded.
    let token=if entry.env_token{
        crate::environment::var("MERCURY_MCP_TOKEN")?
    }else{
        entry.token.as_deref().map(crate::secret::unseal).transpose()?
    };
    let url=validated(&entry.url)?;
    let headers=entry.headers.iter().map(|(name,value)|Ok((name.clone(),expand_header(&crate::secret::unseal(value)?)))).collect::<Result<Vec<_>>>()?;
    // A new credential can select a different principal at the same URL,
    // so the resolved token and every resolved header value take part in
    // the snapshot owner identity.
    let mut owner_parts:Vec<&str>=vec!["profile MCP"];
    if entry.name!=crate::mcp_store::DEFAULT_NAME{owner_parts.push(&entry.name);}
    owner_parts.push(url.as_str());
    owner_parts.push(token.as_deref().unwrap_or_default());
    for (name,value) in &headers{
        owner_parts.push(name);
        owner_parts.push(value);
    }
    let owner=crate::prompt_snapshot::identity(&owner_parts);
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

    #[test]
    fn emptying_the_store_resumes_the_legacy_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        fs::write(root.join("mcp-endpoint.json"), r#"{"url":"https://mcp.example/mcp","token":"fixture-token"}"#).unwrap();
        add_server(root, "files", "http://127.0.0.1:9/mcp", BTreeMap::new(), None, true).unwrap();
        assert!(crate::mcp_store::exists(root));
        assert!(remove_server(root, "files").unwrap());
        assert!(crate::mcp_store::exists(root), "the migrated default entry remains");
        assert!(remove_server(root, "mcp").unwrap());
        assert!(!crate::mcp_store::exists(root), "an emptied store is deleted under the lock");
        let resumed = servers(root).unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].name, "mcp");
        assert_eq!(resumed[0].url, "https://mcp.example/mcp");
        assert_eq!(resumed[0].token.as_deref(), Some("fixture-token"));
        assert_eq!(summary(root).unwrap().url, "https://mcp.example/mcp");
    }

    #[test]
    fn save_preserves_a_rotated_token_and_drops_secret_headers_on_url_change() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        let headers = BTreeMap::from([
            ("x-trace".to_owned(), "on".to_owned()),
            ("x-api-key".to_owned(), "header-secret".to_owned()),
        ]);
        add_server(root, "mcp", "https://mcp.example/mcp", headers, Some("first-secret"), true).unwrap();
        set_server_api_key(root, "mcp", "rotated-secret").unwrap();
        // Saving the same URL with no new key must not clobber the rotation.
        save(root, "https://mcp.example/mcp", "", false).unwrap();
        let entry = server(root, "mcp").unwrap().unwrap();
        assert_eq!(
            crate::secret::unseal(entry.token.as_deref().unwrap()).unwrap(),
            "rotated-secret"
        );
        assert_eq!(
            crate::secret::unseal(&entry.headers["x-api-key"]).unwrap(),
            "header-secret"
        );
        // A URL change drops the token and the secret headers, keeps plain ones.
        save(root, "https://other.example/mcp", "", false).unwrap();
        let entry = server(root, "mcp").unwrap().unwrap();
        assert!(!entry.has_token());
        assert!(!entry.headers.contains_key("x-api-key"));
        assert_eq!(entry.headers["x-trace"], "on");
        save(root, "https://other.example/mcp", "new-secret", false).unwrap();
        let entry = server(root, "mcp").unwrap().unwrap();
        assert_eq!(
            crate::secret::unseal(entry.token.as_deref().unwrap()).unwrap(),
            "new-secret"
        );
    }

    /// A server that only answers when both sealed headers arrive intact.
    async fn header_checked_tools() -> String {
        use axum::{Json, Router, http::HeaderMap, response::IntoResponse, routing::post};
        let route = post(|headers: HeaderMap, Json(msg): Json<serde_json::Value>| async move {
            let checked = headers.get("x-api-key").is_some_and(|value| value == "wire-secret")
                && headers.get("authorization").is_some_and(|value| value == "Basic basic-wire");
            if !checked {
                return axum::http::StatusCode::UNAUTHORIZED.into_response();
            }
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
    async fn secret_headers_round_trip_to_the_wire() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        let url = header_checked_tools().await;
        let headers = BTreeMap::from([
            ("x-api-key".to_owned(), "wire-secret".to_owned()),
            ("authorization".to_owned(), "Basic basic-wire".to_owned()),
        ]);
        add_server(root, "wire", &url, headers, None, true).unwrap();
        let text = fs::read_to_string(root.join("mcp-servers.json")).unwrap();
        assert!(!text.contains("wire-secret"), "{text}");
        assert!(!text.contains("basic-wire"), "{text}");
        assert_eq!(probe_named(root, "wire").await.unwrap().len(), 3);
    }

    #[test]
    fn environment_token_is_never_persisted_and_rotation_is_seen() {
        const CHILD: &str = "MERCURY_TEST_MCP_ENV_TOKEN_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            fs::write(root.join(".sealed-in-tests"), "").unwrap();
            // No file and no store: the environment endpoint is env-sourced.
            let initial = servers(root).unwrap();
            assert_eq!(initial.len(), 1);
            assert!(initial[0].env_token);
            assert_eq!(initial[0].token.as_deref(), Some("env-token-one"));
            assert!(summary(root).unwrap().has_token);
            // Migrating through an unrelated add must not copy the env
            // token into the store file.
            add_server(root, "other", "http://127.0.0.1:9/mcp", BTreeMap::new(), None, true).unwrap();
            let text = fs::read_to_string(root.join("mcp-servers.json")).unwrap();
            assert!(!text.contains("env-token-one"), "{text}");
            let stored = crate::mcp_store::read(root).unwrap();
            let stored_default = stored.iter().find(|server| server.name == "mcp").unwrap();
            assert!(stored_default.env_token);
            assert_eq!(stored_default.token, None);
            // Rotation is seen without any disk write. This child process
            // runs only this test, so no concurrent reader can race it.
            unsafe { std::env::set_var("MERCURY_MCP_TOKEN", "env-token-two") };
            let rotated = server(root, "mcp").unwrap().unwrap();
            assert_eq!(rotated.token.as_deref(), Some("env-token-two"));
            assert!(summary(root).unwrap().has_token);
            let text = fs::read_to_string(root.join("mcp-servers.json")).unwrap();
            assert!(!text.contains("env-token-two"), "{text}");
            // An explicit key takes the entry off environment sourcing.
            set_server_api_key(root, "mcp", "explicit-secret").unwrap();
            let explicit = server(root, "mcp").unwrap().unwrap();
            assert!(!explicit.env_token);
            assert_eq!(
                crate::secret::unseal(explicit.token.as_deref().unwrap()).unwrap(),
                "explicit-secret"
            );
            let text = fs::read_to_string(root.join("mcp-servers.json")).unwrap();
            assert!(!text.contains("explicit-secret"), "{text}");
            // Emptying the store resumes the environment fallback.
            assert!(remove_server(root, "other").unwrap());
            assert!(remove_server(root, "mcp").unwrap());
            assert!(!crate::mcp_store::exists(root));
            let resumed = server(root, "mcp").unwrap().unwrap();
            assert!(resumed.env_token);
            assert_eq!(resumed.token.as_deref(), Some("env-token-two"));
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "connector::tests::environment_token_is_never_persisted_and_rotation_is_seen"])
            .env(CHILD, "1")
            .env("MERCURY_MCP_URL", "http://127.0.0.1:4321/mcp")
            .env("MERCURY_MCP_TOKEN", "env-token-one")
            .env_remove("HERMES_RUST_MCP_URL")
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
