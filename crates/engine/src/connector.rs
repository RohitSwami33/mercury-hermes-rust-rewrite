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
    // A fresh key is normalized exactly like every other credential
    // entry point (case-insensitive Bearer stripping included), so the
    // stored value can never be re-presented as a double Bearer.
    let new_key=if new_key.trim().is_empty(){String::new()}else{crate::mcp_store::normalize_credential(new_key)?};
    ensure!(url.len()<8192,"Endpoint URL is invalid");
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
                        // A URL change drops secret headers exactly like
                        // the token; an explicit clear_key does the same
                        // even at the same URL (plain headers survive).
                        if !same||clear_key{
                            entry.headers.retain(|name,_|!crate::mcp_store::is_secret_header(name));
                        }
                        // A fresh key at the same URL is the sole
                        // credential of its kind: a stored Authorization
                        // header would present a second principal beside
                        // the token. Other secret headers are a distinct
                        // mechanism and survive, as in set_server_api_key.
                        if !clear_key&&!new_key.is_empty(){
                            entry.headers.retain(|name,_|!name.eq_ignore_ascii_case("authorization"));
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
    if url.is_empty(){
        // Clearing the legacy endpoint deletes its file under both locks
        // instead of writing an empty endpoint that would shadow the
        // environment forever.
        match fs::remove_file(root.join("mcp-endpoint.json")){
            Ok(())=>crate::mcp_store::sync_parent_dir(root),
            Err(error) if error.kind()==std::io::ErrorKind::NotFound=>{},
            Err(error)=>return Err(error.into()),
        }
        drop(lock);drop(store_lock);
        return summary(root);
    }
    let token=token.map(|token|if crate::secret::is_sealed(&token){Ok(token)}else{crate::secret::seal(root,&token)}).transpose()?;
    let endpoint=Endpoint{url,token};
    let mut temp=tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer_pretty(&mut temp,&endpoint)?;temp.flush()?;temp.as_file().sync_all()?;
    crate::history::persist_with_retry(temp,&root.join("mcp-endpoint.json"))?;
    // The rename has committed; a directory-sync failure is logged by
    // the helper and must not fail the save.
    crate::mcp_store::sync_parent_dir(root);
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
        // An a844-pinned environment token on the default entry flips
        // back to env-sourced here, so this load view (and rotation)
        // behaves as if it had never been pinned.
        crate::mcp_store::normalize_pinned_env_token(&mut servers);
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
    // One credential only, enforced at the engine layer (the gateway's
    // strip is defense in depth): a token beside an Authorization header
    // would present two principals on the wire.
    if token.is_some(){
        headers.retain(|name,_|!name.eq_ignore_ascii_case("authorization"));
    }
    let base=servers(root)?;
    ensure!(!base.iter().any(|server|server.name==name),"server '{name}' already exists");
    let entry=crate::mcp_store::Server{name:name.clone(),url,headers,token,env_token:false,enabled};
    let written=crate::mcp_store::mutate(root,||servers(root),move|servers|{let added=entry.name.clone();ensure!(!servers.iter().any(|server|server.name==added),"server '{added}' already exists");servers.push(entry);Ok(())})?;
    Ok(written.into_iter().find(|server|server.name==name).context("Added MCP server was not persisted")?)
}

pub fn remove_server(root:&Path,name:&str)->Result<bool>{
    // A corrupt store refuses every mutation, so the remove verb is its
    // repair path: clear the unreadable file and report the removal. The
    // repair deletes the whole store, so only the default name may
    // trigger it; any other name refuses with a clear error and leaves
    // the file untouched. The boolean is decided from the entries seen
    // inside the store lock, so a racing removal reports false instead
    // of a fabricated success.
    let mut base=match servers(root){
        Ok(servers)=>servers,
        Err(_) if crate::mcp_store::exists(root)=>{
            ensure!(name==crate::mcp_store::DEFAULT_NAME,"cannot repair a corrupt MCP server store by removing '{name}'; remove 'mcp' to clear the store");
            return crate::mcp_store::remove_corrupt(root);
        },
        Err(error)=>return Err(error),
    };
    // An already-empty parsed store shadows the legacy/environment
    // fallback forever, so removing against it can be the repair: clear
    // the file under the lock and report success (the fallback then
    // resumes, by design) — but only as a legitimate retry, when `name`
    // is recorded in the store's tombstone as the removal that emptied
    // it. Any other name is not found (`false`, mapping to 4064 at the
    // gateway) and the tombstone stays intact. Emptying a non-empty
    // store never reaches here — it writes the empty tombstone file.
    if base.is_empty()&&crate::mcp_store::exists(root){
        if crate::mcp_store::clear_empty_store(root,name)?{return Ok(true)}
        // A racing writer repopulated the store; decide from a fresh read.
        base=servers(root)?;
        if base.is_empty(){return Ok(false)}
    }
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

/// Remove `name` only if the entry currently stored under that name is
/// still the exact snapshot (`url` + sealed `token`) the caller added,
/// decided inside the store lock together with the delete: a same-named
/// replacement committed concurrently is a different server and is
/// preserved. An empty or mismatched store is a no-op `false` — nothing
/// is written and the empty-store clear is never triggered, so a stale
/// conditional removal cannot resurrect the legacy/environment fallback.
pub fn remove_server_matching(root:&Path,name:&str,url:&str,sealed_token:Option<&str>)->Result<bool>{
    let lock=crate::mcp_store::lock_store(root)?;
    let mut removed=false;
    crate::mcp_store::mutate_locked_conditional(root,&lock,||servers(root),|servers|{
        if servers.iter().any(|server|server.name==name&&server.url==url&&server.token.as_deref()==sealed_token){
            servers.retain(|server|server.name!=name);
            removed=true;
            Ok(true)
        }else{
            Ok(false)
        }
    })?;
    Ok(removed)
}

/// Set `name`'s sealed credential only if the entry currently stored
/// under that name still has `expected_url`, decided inside the store
/// lock together with the write: a same-named entry whose URL changed
/// since the caller snapshot it (an OAuth flow's resource) is a different
/// server and is left untouched. Returns `None` — having written
/// nothing — on a URL mismatch or a missing entry.
pub fn set_server_api_key_if_url_matches(root:&Path,name:&str,value:&str,expected_url:&str)->Result<Option<crate::mcp_store::Server>>{
    let token=crate::mcp_store::normalize_credential(value)?;
    let lock=crate::mcp_store::lock_store(root)?;
    let mut matched=false;
    let written=crate::mcp_store::mutate_locked_conditional(root,&lock,||servers(root),|servers|{
        match servers.iter_mut().find(|server|server.name==name){
            Some(entry) if entry.url==expected_url=>{
                entry.token=Some(token);
                entry.env_token=false;
                entry.headers.retain(|header,_|!header.eq_ignore_ascii_case("authorization"));
                matched=true;
                Ok(true)
            },
            _=>Ok(false),
        }
    })?;
    Ok(if matched{written.into_iter().find(|server|server.name==name)}else{None})
}

/// Snapshot `name`'s stored credential shape exactly as a conditional
/// write inside the store lock will see it: the raw store entries when
/// a store file exists, else the effective (migrated) view the store
/// lock's fallback base produces. Environment tokens are deliberately
/// not materialized here — the snapshot must compare equal to the raw
/// stored entry, whose environment-sourced token is never pinned.
pub fn credential_snapshot(root:&Path,name:&str)->Result<Option<crate::mcp_store::CredentialSnapshot>>{
    let entries=if crate::mcp_store::exists(root){crate::mcp_store::read(root)?}else{servers(root)?};
    Ok(entries.into_iter().find(|server|server.name==name).map(|server|crate::mcp_store::CredentialSnapshot::of(&server)))
}

/// Set `name`'s sealed credential only if the entry currently stored
/// under that name still matches `snapshot` exactly (URL, sealed token,
/// env-sourced flag, enabled flag, Authorization header), decided
/// inside the store lock together with the write. A credential
/// installed after the snapshot — same URL or not — is a different
/// credential shape and is left untouched. Returns `None` — having
/// written nothing — on a snapshot mismatch or a missing entry.
pub fn set_server_api_key_if_snapshot_matches(root:&Path,name:&str,value:&str,snapshot:&crate::mcp_store::CredentialSnapshot)->Result<Option<crate::mcp_store::Server>>{
    let token=crate::mcp_store::normalize_credential(value)?;
    let lock=crate::mcp_store::lock_store(root)?;
    let mut matched=false;
    let written=crate::mcp_store::mutate_locked_conditional(root,&lock,||servers(root),|servers|{
        match servers.iter_mut().find(|server|server.name==name){
            Some(entry) if snapshot.matches(entry)=>{
                entry.token=Some(token);
                entry.env_token=false;
                entry.headers.retain(|header,_|!header.eq_ignore_ascii_case("authorization"));
                matched=true;
                Ok(true)
            },
            _=>Ok(false),
        }
    })?;
    Ok(if matched{written.into_iter().find(|server|server.name==name)}else{None})
}

pub fn set_server_api_key(root:&Path,name:&str,value:&str)->Result<crate::mcp_store::Server>{
    let token=crate::mcp_store::normalize_credential(value)?;
    let base=servers(root)?;
    ensure!(base.iter().any(|server|server.name==name),"server '{name}' not found");
    let written=crate::mcp_store::mutate(root,||servers(root),move|servers|{
        let entry=servers.iter_mut().find(|server|server.name==name).with_context(||format!("server '{name}' not found"))?;
        entry.token=Some(token);
        entry.env_token=false;
        // The token is now the sole credential: a stored Authorization
        // header would present a second, possibly different principal.
        entry.headers.retain(|header,_|!header.eq_ignore_ascii_case("authorization"));
        Ok(())
    })?;
    Ok(written.into_iter().find(|server|server.name==name).context("Updated MCP server was not persisted")?)
}

/// Expand `${VAR}` header templates from the process environment (the
/// upstream config shape); an unset variable stays literal.
fn expand_header(value:&str)->String{
    let mut out=String::with_capacity(value.len());
    let mut rest=value;
    while let Some((before, after))=rest.split_once("${"){
        out.push_str(before);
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
    // connect time; a stored token is unsealed. Only secret-named header
    // values are unsealed (the same pattern list that seals them), and
    // unsealing precedes `${VAR}` expansion; plain headers pass verbatim
    // even when their value merely looks sealed, so a sealed-looking
    // plain value is never fed to the unsealer.
    let token=if entry.env_token{
        crate::environment::var("MERCURY_MCP_TOKEN")?
    }else{
        entry.token.as_deref().map(crate::secret::unseal).transpose()?
    };
    let url=validated(&entry.url)?;
    let headers=entry.headers.iter().map(|(name,value)|{
        let plain=if crate::mcp_store::is_secret_header(name){crate::secret::unseal(value)?}else{value.clone()};
        Ok((name.clone(),expand_header(&plain)))
    }).collect::<Result<Vec<_>>>()?;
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
2    let tools=server.tool_summaries();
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
            assert!(crate::secret::unseal(&token).unwrap() == "fixture-token", "stored fixture credential did not match");
            save(dir.path(), "https://mcp.example/mcp", "", false).unwrap();
        }
        assert!(!save(dir.path(), "https://other.example/mcp", "", false).unwrap().has_token);
    }

2    #[tokio::test]
    async fn probe_lists_the_servers_tools() {
        let dir = tempfile::tempdir().unwrap();
        let url = three_tools().await;
        save(dir.path(), &url, "", false).unwrap();
        let tools = probe(dir.path()).await.unwrap();
        assert_eq!(tools.len(), 3);
        let names: Vec<&str> = tools.iter().filter_map(|tool| tool["name"].as_str()).collect();
        for expected in ["read_file", "write_file", "delete_file"] {
            assert!(names.contains(&expected), "{names:?}");
        }
        assert!(tools.iter().all(|tool| tool["description"] == "External MCP tool"));
        let schema_chars = serde_json::to_string(&serde_json::json!({"type": "object"})).unwrap().len() as u64;
        assert!(tools.iter().all(|tool| tool["schema_chars"].as_u64() == Some(schema_chars)));
    }

    #[tokio::test]
    async fn probe_without_a_configured_server_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert!(probe(dir.path()).await.is_err());
    }
}
