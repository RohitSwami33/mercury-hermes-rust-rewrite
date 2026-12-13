//! Teams administration on the selected authenticated gateway.
use crate::i18n::tr;
use super::{Mercury, Message, remote, settings, ui};
use crate::appearance::text;
use iced::{Alignment, Element, Fill, Task, widget::{button, checkbox, column, container, pick_list, row, text_input}};
use serde_json::{Value, json};
use std::{collections::BTreeSet, fmt, sync::Arc};

type Reply = Result<Value, (String, Option<String>)>;
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Choice { id: String, label: String }
impl fmt::Display for Choice { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.label) } }
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Resource { id: String, kind: &'static str, label: String }
impl fmt::Display for Resource { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.label) } }

#[derive(Clone, Debug)]
pub(super) enum Action {
    Refresh, Status(String, u64, Reply), Policy(String, u64, Reply), Pending(String, u64, Reply), Audit(String, u64, Reply), Resources(String, u64, &'static str, Reply),
    Scope(Choice), Lookup(String), FindPending, Initialize, Applied(String, u64, Reply),
    Enable(bool), Enroll(String), Role(Choice), RoleName(String), RoleTier(String), TogglePermissions, Permission(String, bool), RoleScope(String, bool),
    NewRole, CreateRole, EditRole, AskRetire(bool), RetireRole, Member(Choice), AssignRole, Unassign(Value), RevokeMember, Resource(Resource), RegisterScope,
    PhyOwner(String), RegisterPhy, WithdrawPhy, Rel(Choice), RelOwner(String), NewRelOwner, RegisterAndBindRel, BindEnteredRel, BindRel, UnbindRel, FineGrained(bool),
}
#[derive(Default)]
pub(super) struct State {
    key: String, generation: u64, operation: u64, loading: bool, saving: bool, needs_reload: bool,
    status: Value, policy: Value, pending: Vec<Value>, audit: Vec<Value>, scope: Option<Choice>,
    role: Option<Choice>, member: Option<Choice>, name: String, tier: String, grants: BTreeSet<String>, role_scopes: BTreeSet<String>, lookup: String,
    show_permissions: bool,
    resources: Vec<Resource>, resource: Option<Resource>,
    phy_owner: String, rel: Option<Choice>, rel_owner: String, confirm_retire: bool,
    notice: Option<String>, error: Option<String>,
}

fn connection(app: &mut Mercury) -> Result<(String, Arc<remote::Connection>), String> {
    let conn = app.chat_connection()?;
    let root = app.library.as_ref().ok_or(tr("Open a profile first"))?.root().to_string_lossy();
    let key = format!("{}:{}", root, conn.route.view_key().unwrap_or_else(|| "local".into()));
    Ok((key, conn))
}
fn scopes(status: &Value) -> Vec<Choice> {
    status["administration_scopes"].as_object().into_iter().flat_map(|m| m.iter()).map(|(id, v)| Choice { id:id.clone(), label: format!("{} ({})", v["name"].as_str().unwrap_or(tr("Scope")), v["kind"].as_str().unwrap_or("scope")) }).collect()
}
fn choices(map: &Value, label: impl Fn(&str, &Value) -> String) -> Vec<Choice> {
    map.as_object().into_iter().flat_map(|m|m.iter()).map(|(id,v)| Choice { id:id.clone(), label:label(id,v) }).collect()
}
fn roles(policy: &Value) -> Vec<Choice> { choices(&policy["roles"], |id,v| format!("{} · {}",v["name"].as_str().unwrap_or(tr("Role")), short(id))) }
fn members(policy: &Value) -> Vec<Choice> { choices(&policy["members"], |id,v| format!("{}{}", short(id), if v["revoked"] == true { tr(" · revoked") } else { "" })) }
fn registered_rels(policy: &Value) -> Vec<Choice> {
    policy["registered_rels"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|id|Choice{id:id.into(),label:id.into()}).collect()
}
fn scope_rels<'a>(state: &'a State) -> &'a [Value] {
    let scope=state.scope.as_ref().map(|scope|scope.id.as_str()).unwrap_or_default();
    let definition=if state.status["owner"]==true {&state.policy["scopes"][scope]} else {&state.policy["scope"]};
    definition["rels"].as_array().map(Vec::as_slice).unwrap_or(&[])
}
fn phy_change(member:&str,owner:Option<&str>)->Value {
    match owner {Some(owner)=>json!({"kind":"register_phy","member":member,"owner":owner}),None=>json!({"kind":"withdraw_phy","member":member})}
}
fn rel_change(scope:&str,owner:&str,bind:bool)->Value {
    json!({"kind":if bind {"bind_rel"}else{"unbind_rel"},"scope":scope,"owner":owner})
}
fn short(s: &str) -> String { s.chars().take(8).collect() }
fn allowed(state: &State, action: &str) -> bool {
    if state.status["owner"] == true { return true; }
    let Some(scope) = &state.scope else { return false };
    state.status["administration_permissions"][&scope.id].as_array().is_some_and(|v|v.iter().any(|item|item == action))
}
fn active(state: &State, action: &str) -> bool {
    !state.loading && !state.saving && !state.needs_reload && state.policy.is_object()
        && state.policy["revision"] == state.status["revision"] && allowed(state, action)
}
fn same(state: &State, key: &str, generation: u64) -> bool { state.key == key && state.generation == generation }
fn call(conn: Arc<remote::Connection>, method: &'static str, params: Value, key: String, generation: u64,
        result: fn(String,u64,Reply)->Action) -> Task<Message> {
    Task::perform(async move { conn.request_reason(method, params).await }, move |r| Message::Teams(result(key.clone(), generation, r)))
}
fn refresh(app: &mut Mercury) -> Task<Message> {
    if app.teams.saving { return Task::none(); }
    let (key, conn) = match connection(app) { Ok(v)=>v, Err(e)=> { app.teams.error=Some(e); return Task::none(); } };
    let state=&mut app.teams;
    state.generation=state.generation.wrapping_add(1); state.key=key.clone(); state.loading=true;
    state.needs_reload=false; state.status=Value::Null; state.policy=Value::Null; state.pending.clear(); state.audit.clear(); state.error=None;
    state.notice=None; state.role=None; state.member=None; state.name.clear(); state.tier.clear(); state.grants.clear(); state.role_scopes.clear(); state.show_permissions=false; state.resources.clear(); state.resource=None; state.phy_owner.clear(); state.rel=None; state.rel_owner.clear(); state.confirm_retire=false;
    call(conn,"teams.status",json!({}),key,state.generation,Action::Status)
}
fn projections(app: &mut Mercury) -> Task<Message> {
    let (key,conn)=match connection(app) { Ok(v)=>v, Err(e)=>{app.teams.error=Some(e); return Task::none()} };
    let state=&app.teams; if state.key != key { return Task::none(); }
    let generation=state.generation; let owner=state.status["owner"]==true;
    let scope=state.scope.as_ref().map(|s|s.id.clone());
    let can_policy = ["create_roles","edit_roles","assign_roles","enroll_members","remove_members","bind_phy","bind_scope"].iter().any(|permission| allowed(state, permission));
    let policy=if owner { Some(json!({})) } else if can_policy { scope.as_ref().map(|id|json!({"scope":id})) } else { None };
    let mut tasks=Vec::new();
    if let Some(params)=policy { tasks.push(call(conn.clone(),"teams.policy",params,key.clone(),generation,Action::Policy)); }
    if owner { tasks.push(call(conn.clone(),"teams.pending",json!({}),key.clone(),generation,Action::Pending)); }
    if owner {
        for (method,kind) in [("projects.list","project"),("bots.list","bot"),("groups.list","group")] {
            let conn=conn.clone(); let key=key.clone();
            tasks.push(Task::perform(async move { conn.request_reason(method,json!({})).await },move |r|Message::Teams(Action::Resources(key.clone(),generation,kind,r))));
        }
    }
    if allowed(state,"read_audit") {
        let params=if owner {json!({"limit":50})} else {json!({"scope":scope,"limit":50})};
        tasks.push(call(conn,"teams.audit",params,key,generation,Action::Audit));
    }
    Task::batch(tasks)
}
fn apply(app: &mut Mercury, change: Value, operation: &str) -> Task<Message> {
    apply_changes(app, vec![change], operation)
}

fn apply_changes(app: &mut Mercury, changes: Vec<Value>, operation: &str) -> Task<Message> {
    if !active(&app.teams,operation) { return Task::none(); }
    let Some(revision)=app.teams.status["revision"].as_u64() else { app.teams.error=Some(tr("Reload the policy before saving.").into()); return Task::none() };
    let (key,conn)=match connection(app) { Ok(v)=>v, Err(e)=>{app.teams.error=Some(e); return Task::none()} };
    if key!=app.teams.key { app.teams.error=Some(tr("The selected gateway changed. Reload Teams.").into()); return Task::none(); }
    app.teams.operation=app.teams.operation.wrapping_add(1); let op=app.teams.operation;
    app.teams.saving=true; app.teams.error=None; app.teams.notice=None;
    call(conn,"teams.apply",json!({"request_id":uuid::Uuid::new_v4().to_string(),"expected_revision":revision,"changes":changes}),key,op,Action::Applied)
}
fn role_definition(state:&State)->Result<Value,String> {
    let name=state.name.trim(); if name.is_empty() { return Err(tr("Enter a role name.").into()); }
    let tier=state.tier.parse::<u16>().map_err(|_|tr("Enter a role tier from 0 to 65535.").to_owned())?;
    let permissions=state.grants.iter().map(|v|serde_json::from_str::<Value>(v).map_err(|e|e.to_string())).collect::<Result<Vec<_>,_>>()?;
    Ok(json!({"name":name,"tier":tier,"permissions":permissions,"scopes":state.role_scopes}))
}
fn load_role(state:&mut State, choice:&Choice) {
    let definition=&state.policy["roles"][&choice.id];
    state.name=definition["name"].as_str().unwrap_or_default().into();
    state.tier=definition["tier"].as_u64().unwrap_or(0).to_string();
    state.grants=definition["permissions"].as_array().into_iter().flatten().map(Value::to_string).collect();
    state.role_scopes=definition["scopes"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
}
fn finish_apply(state: &mut State, result: Reply) {
    state.saving=false; state.needs_reload=true;
    match result {
        Ok(_)=>state.notice=Some(tr("Saved. Reload Teams to review the new revision.").into()),
        Err((error,reason))=>state.error=Some(if reason.as_deref()==Some("policy_revision_conflict") {tr("Policy revision conflict. Reload and review the current policy before saving again.").into()} else {error}),
    }
}
/// A policy event fences displayed data and in-flight reads. A save result still reports its conflict.
pub(super) fn invalidate(app:&mut Mercury, route:&remote::Route) {
    let Some(root)=app.library.as_ref().map(|l|l.root().to_string_lossy().into_owned()) else{return};
    let key=format!("{}:{}",root,route.view_key().unwrap_or_else(||"local".into()));
    if app.teams.key!=key { return; }
    app.teams.generation=app.teams.generation.wrapping_add(1); app.teams.loading=false; app.teams.needs_reload=true;
    app.teams.status=Value::Null; app.teams.policy=Value::Null; app.teams.pending.clear(); app.teams.audit.clear(); app.teams.scope=None;
    app.teams.resources.clear(); app.teams.resource=None;
    app.teams.role=None; app.teams.member=None; app.teams.name.clear(); app.teams.tier.clear(); app.teams.grants.clear(); app.teams.role_scopes.clear(); app.teams.phy_owner.clear(); app.teams.rel=None; app.teams.rel_owner.clear(); app.teams.confirm_retire=false;
    app.teams.notice=Some(tr("Policy changed. Reload and review it before making changes.").into());
}
pub(super) fn clear(app: &mut Mercury) {
    let generation = app.teams.generation.wrapping_add(1);
    let operation = app.teams.operation.wrapping_add(1);
    app.teams = State { generation, operation, ..Default::default() };
}
pub(super) fn disconnected(app:&mut Mercury, route:&remote::Route) {
    let old_generation=app.teams.generation;
    invalidate(app,route);
    if app.teams.generation!=old_generation {app.teams.notice=Some(tr("Gateway disconnected. Reconnect and reload Teams.").into());}
}
pub(super) fn update(app:&mut Mercury, action:Action)->Task<Message> {
    match action {
        Action::Refresh => return refresh(app),
        Action::Status(key,generation,result) if same(&app.teams,&key,generation) => {
            app.teams.loading=false;
            match result {
                Ok(status)=>{
                    let options=scopes(&status);
                    app.teams.scope=app.teams.scope.as_ref().and_then(|s|options.iter().find(|o|o.id==s.id).cloned()).or_else(||options.first().cloned());
                    app.teams.status=status;
                    if app.teams.status["initialized"]==true { return projections(app); }
                }
                Err((error,_))=>app.teams.error=Some(error),
            }
        }
        Action::Policy(key,generation,result) if same(&app.teams,&key,generation) => match result {
            Ok(policy) if policy["revision"]==app.teams.status["revision"] => app.teams.policy=policy,
            Ok(_)=>{app.teams.needs_reload=true; app.teams.error=Some(tr("Policy revision changed while loading. Reload to review it.").into());}
            Err((error,_))=>app.teams.error=Some(error),
        },
        Action::Pending(key,generation,result) if same(&app.teams,&key,generation) => match result { Ok(v)=>app.teams.pending=v["accounts"].as_array().cloned().unwrap_or_default(), Err((e,_))=>app.teams.error=Some(e) },
        Action::Audit(key,generation,result) if same(&app.teams,&key,generation) => match result { Ok(v)=>app.teams.audit=v["receipts"].as_array().cloned().unwrap_or_default(), Err((e,_))=>app.teams.error=Some(e) },
        Action::Resources(key,generation,kind,result) if same(&app.teams,&key,generation) => {
            if let Ok(value)=result {
                let field=match kind {"project"=>"projects","bot"=>"bots",_=>"groups"};
                for row in value[field].as_array().into_iter().flatten() {
                    if let Some(id)=row["id"].as_str() {
                        let name=row["display_name"].as_str().or_else(||row["name"].as_str()).unwrap_or(tr("Resource"));
                        app.teams.resources.push(Resource{id:id.into(),kind,label:format!("{kind}: {name}")});
                    }
                }
            }
        }
        Action::Scope(scope)=>{app.teams.scope=Some(scope); app.teams.policy=Value::Null; app.teams.pending.clear(); app.teams.audit.clear(); app.teams.resources.clear(); app.teams.resource=None; app.teams.generation=app.teams.generation.wrapping_add(1); app.teams.role=None; app.teams.member=None; app.teams.name.clear(); app.teams.tier.clear(); app.teams.grants.clear(); app.teams.role_scopes.clear(); app.teams.phy_owner.clear(); app.teams.rel=None; app.teams.rel_owner.clear(); app.teams.confirm_retire=false; return projections(app);}
        Action::Lookup(value)=>app.teams.lookup=value,
        Action::FindPending=>{
            if !active(&app.teams,"enroll_members") {return Task::none()}
            let Some(scope)=app.teams.scope.as_ref().map(|s|s.id.clone()) else{return Task::none()};
            let request=app.teams.lookup.trim().to_owned(); if request.is_empty(){return Task::none()}
            let (key,conn)=match connection(app){Ok(v)=>v,Err(e)=>{app.teams.error=Some(e); return Task::none()}};
            if key!=app.teams.key{return Task::none()}
            return call(conn,"teams.pending",json!({"scope":scope,"request":request}),key,app.teams.generation,Action::Pending);
        }
        Action::Initialize=>{
            if app.teams.needs_reload || app.teams.saving { return Task::none(); }
            let (key,conn)=match connection(app){Ok(v)=>v,Err(e)=>{app.teams.error=Some(e);return Task::none()}};
            if conn.route!=remote::Route::Local{return Task::none()}
            app.teams.key=key.clone(); app.teams.operation=app.teams.operation.wrapping_add(1); app.teams.saving=true;
            return call(conn,"teams.initialize",json!({}),key,app.teams.operation,Action::Applied);
        }
        Action::Applied(key,operation,result) if app.teams.key==key && app.teams.operation==operation=>{
            finish_apply(&mut app.teams, result);
        }
        Action::Enable(enabled)=>return apply(app,json!({"kind":"set_teams_enabled","enabled":enabled}),"owner"),
        Action::Enroll(request)=>{
            if let Some(scope)=app.teams.scope.as_ref().map(|s|s.id.clone()) { return apply(app,json!({"kind":"enroll_member","member":uuid::Uuid::new_v4().to_string(),"request":request,"scope":scope}),"enroll_members"); }
        }
        Action::Role(choice)=>{load_role(&mut app.teams,&choice); app.teams.role=Some(choice); app.teams.confirm_retire=false;}
        Action::RoleName(v)=>app.teams.name=v,
        Action::RoleTier(v)=>app.teams.tier=v,
        Action::TogglePermissions => app.teams.show_permissions = !app.teams.show_permissions,
        Action::Permission(p,true)=>{app.teams.grants.insert(p);}
        Action::Permission(p,false)=>{app.teams.grants.remove(&p);}
        Action::RoleScope(id,true)=>{app.teams.role_scopes.insert(id);}
        Action::RoleScope(id,false)=>{app.teams.role_scopes.remove(&id);}
        Action::NewRole=>{app.teams.role=None; app.teams.confirm_retire=false; app.teams.name.clear(); app.teams.tier="0".into(); app.teams.grants.clear(); app.teams.role_scopes=app.teams.scope.as_ref().map(|s|BTreeSet::from([s.id.clone()])).unwrap_or_default();}
        Action::CreateRole | Action::EditRole=>{
            let create=matches!(action,Action::CreateRole);
            let definition=match role_definition(&app.teams){Ok(v)=>v,Err(e)=>{app.teams.error=Some(e);return Task::none()}};
            let role=if create {uuid::Uuid::new_v4().to_string()} else {match &app.teams.role {Some(r)=>r.id.clone(),None=>return Task::none()}};
            return apply(app,json!({"kind":if create {"create_role"} else {"edit_role"},"role":role,"definition":definition}),if create {"create_roles"} else {"edit_roles"});
        }
        Action::AskRetire(confirm)=>app.teams.confirm_retire=confirm,
        Action::RetireRole=>{
            if !app.teams.confirm_retire {return Task::none()}
            let role=app.teams.role.as_ref().map(|role|role.id.clone()); app.teams.confirm_retire=false;
            if let Some(role)=role {return apply(app,json!({"kind":"retire_role","role":role}),"edit_roles");}
        }
        Action::Member(member)=>{app.teams.member=Some(member);app.teams.phy_owner.clear();},
        Action::AssignRole=>{
            if let (Some(member),Some(role),Some(scope))=(&app.teams.member,&app.teams.role,&app.teams.scope) {
                return apply(app,json!({"kind":"assign_role","assignment":{"member":member.id,"role":role.id,"scope":scope.id}}),"assign_roles");
            }
        }
        Action::Unassign(assignment)=>return apply(app,json!({"kind":"revoke_assignment","assignment":assignment}),"assign_roles"),
        Action::RevokeMember=>{
            if let Some(member)=&app.teams.member { return apply(app,json!({"kind":"revoke_member","member":member.id}),"remove_members"); }
        }
        Action::Resource(resource)=>app.teams.resource=Some(resource),
        Action::RegisterScope=>{
            if let Some(resource)=&app.teams.resource { return apply(app,json!({"kind":"register_scope","scope_kind":resource.kind,"registration":resource.id}),"owner"); }
        }
        Action::PhyOwner(value)=>app.teams.phy_owner=value,
        Action::RegisterPhy=>{
            if app.teams.status["reliquary_enabled"]==true && let Some(member)=&app.teams.member {
                let owner=app.teams.phy_owner.trim(); if !owner.is_empty() {let change=phy_change(&member.id,Some(owner));return apply(app,change,"bind_phy");}
            }
        }
        Action::WithdrawPhy=>{
            if app.teams.status["reliquary_enabled"]==true && let Some(member)=&app.teams.member {let change=phy_change(&member.id,None);return apply(app,change,"bind_phy");}
        }
        Action::Rel(rel)=>app.teams.rel=Some(rel),
        Action::RelOwner(value)=>app.teams.rel_owner=value,
        Action::NewRelOwner => {
            if app.teams.status["owner"] == true {
                app.teams.rel_owner = uuid::Uuid::new_v4().to_string();
            }
        }
        Action::RegisterAndBindRel => {
            if app.teams.status["owner"] != true {
                return Task::none();
            }
            let Some(scope) = app.teams.scope.as_ref().map(|scope| scope.id.clone()) else {
                return Task::none();
            };
            let Ok(owner) = uuid::Uuid::parse_str(app.teams.rel_owner.trim()) else {
                return Task::none();
            };
            return apply_changes(
                app,
                vec![
                    json!({"kind":"register_rel","owner":owner}),
                    json!({"kind":"bind_rel","scope":scope,"owner":owner}),
                ],
                "bind_scope",
            );
        }
        Action::BindEnteredRel=>{
            if app.teams.status["reliquary_enabled"]==true && let Some(scope)=&app.teams.scope && let Ok(owner)=uuid::Uuid::parse_str(app.teams.rel_owner.trim()) {
                let change=rel_change(&scope.id,&owner.to_string(),true); return apply(app,change,"bind_scope");
            }
        }
        Action::BindRel | Action::UnbindRel=>{
            if app.teams.status["reliquary_enabled"]==true && let (Some(scope),Some(rel))=(&app.teams.scope,&app.teams.rel) {
                let change=rel_change(&scope.id,&rel.id,matches!(action,Action::BindRel)); return apply(app,change,"bind_scope");
            }
        }
        Action::FineGrained(enabled)=>{
            if app.teams.status["reliquary_enabled"]==true {return apply(app,json!({"kind":"set_fine_grained_reads","enabled":enabled}),"owner");}
        }
        _=>{}
    }
    Task::none()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scoped_grants_remain_independent_and_conflict_blocks_saves() {
        let mut state=State { scope:Some(Choice{id:"scope-a".into(),label:"A".into()}),
            status:json!({"revision":7,"administration_permissions":{"scope-a":["create_roles","enroll_members"],"scope-b":["assign_roles"]}}), policy:json!({"revision":7}), ..Default::default() };
        assert!(active(&state,"create_roles")); assert!(!active(&state,"edit_roles")); assert!(!active(&state,"assign_roles"));
        state.scope=Some(Choice{id:"scope-b".into(),label:"B".into()});
        assert!(active(&state,"assign_roles")); assert!(!active(&state,"create_roles"));
        finish_apply(&mut state, Err(("stale".into(), Some("policy_revision_conflict".into()))));
        assert!(state.needs_reload); assert!(!active(&state,"assign_roles"));
        assert!(state.error.as_deref().unwrap().contains("revision conflict"));
    }
    #[test]
    fn editing_preserves_existing_grants_and_scopes() {
        let role=Choice{id:"role-a".into(),label:"Role".into()};
        let mut state=State {policy:json!({"roles":{"role-a":{"name":"Editor","tier":3,"permissions":["access",{"host":"mercury.rename_session"}],"scopes":["scope-a","scope-b"]}}}), ..Default::default()};
        load_role(&mut state,&role);
        let definition=role_definition(&state).unwrap();
        assert_eq!(definition["scopes"],json!(["scope-a","scope-b"]));
        assert!(definition["permissions"].as_array().unwrap().contains(&json!({"host":"mercury.rename_session"})));
    }
    #[test]
    fn provider_off_preserves_hidden_rel_grants_and_scope_rel_ids_are_projected() {
        let role=Choice{id:"role-a".into(),label:"Role".into()};
        let mut state=State { status:json!({"owner":true,"reliquary_enabled":false}), scope:Some(Choice{id:"scope-a".into(),label:"A".into()}),
            policy:json!({"registered_rels":["rel-a"],"scopes":{"scope-a":{"rels":["rel-a"]}},"roles":{"role-a":{"name":"Reader","tier":1,"permissions":["access","recall","read_memory"],"scopes":["scope-a"]}}}), ..Default::default() };
        load_role(&mut state,&role); state.grants.insert(json!("create_session").to_string());
        let definition=role_definition(&state).unwrap(); let permissions=definition["permissions"].as_array().unwrap();
        assert!(permissions.contains(&json!("recall")) && permissions.contains(&json!("read_memory")));
        assert_eq!(registered_rels(&state.policy)[0].id,"rel-a"); assert_eq!(scope_rels(&state),&[json!("rel-a")]);
        state.status=json!({"owner":false,"reliquary_enabled":true}); state.policy["scope"]=json!({"rels":["rel-b"]});
        assert_eq!(scope_rels(&state),&[json!("rel-b")]);
        assert_eq!(phy_change("member-a",Some("phy-a")),json!({"kind":"register_phy","member":"member-a","owner":"phy-a"}));
        assert_eq!(phy_change("member-a",None),json!({"kind":"withdraw_phy","member":"member-a"}));
        assert_eq!(rel_change("scope-a","rel-a",true),json!({"kind":"bind_rel","scope":"scope-a","owner":"rel-a"}));
        assert_eq!(rel_change("scope-a","rel-a",false),json!({"kind":"unbind_rel","scope":"scope-a","owner":"rel-a"}));
    }
    #[tokio::test]
    async fn policy_save_conflict_is_reported_without_retry() {
        use axum::{Router, Json, extract::{WebSocketUpgrade, ws::Message as WsMessage}, routing::{get,post}};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls=Arc::new(AtomicUsize::new(0)); let seen=calls.clone();
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base=format!("http://{}",listener.local_addr().unwrap());
        let server=Router::new().route("/api/auth/ws-ticket",post(||async { Json(json!({"ticket":"fixture"})) }))
            .route("/api/ws",get(move |ws:WebSocketUpgrade| {let seen=seen.clone(); async move {
                ws.protocols(["hermes-gateway-v1"]).on_upgrade(move |mut socket| async move {
                    while let Some(Ok(WsMessage::Text(text)))=socket.recv().await {
                        let request:Value=serde_json::from_str(&text).unwrap();
                        assert_eq!(request["method"],"teams.apply"); assert_eq!(request["params"]["expected_revision"],7);
                        assert_eq!(request["params"]["changes"][0]["kind"],"assign_role");
                        seen.fetch_add(1,Ordering::SeqCst);
                        let response=json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":4001,"message":"The current policy revision is 8","data":{"reason":"policy_revision_conflict"}}});
                        if socket.send(WsMessage::Text(response.to_string().into())).await.is_err(){break;}
                    }
                })
            }}));
        tokio::spawn(async move { axum::serve(listener,server).await.unwrap(); });
        let root=tempfile::tempdir().unwrap();
        let route=remote::Route::Remote{profile:None,origin:base,stock_base:None,token:"fixture".into(),binding:"fixture".into(),tls_ca:None,tls_pin:None};
        let config = mercury_engine::Config::default();
        let conn=remote::Connection::new(root.path().to_owned(),route,config);
        let result=conn.request_reason("teams.apply",json!({"request_id":uuid::Uuid::new_v4().to_string(),"expected_revision":7,"changes":[{"kind":"assign_role","assignment":{"member":"m","role":"r","scope":"s"}}]})).await;
        let mut state=State::default(); finish_apply(&mut state,result);
        assert!(state.needs_reload); assert!(state.error.unwrap().contains("revision conflict"));
        assert_eq!(calls.load(Ordering::SeqCst),1); conn.close();
    }
}

pub(super) fn view(app:&Mercury)->Element<'_,Message> {
    let s=&app.teams; let dark=app.dark; let p=ui::palette(dark);
    let action=|label:&'static str,enabled:bool,a:Action| button(text(label).size(12)).padding([6,10]).on_press_maybe(enabled.then_some(Message::Teams(a)));
    let mut body=column![row![text(tr("Teams")).size(18).font(ui::medium()), iced::widget::Space::new().width(Fill), action(tr("Reload"),!s.loading&&!s.saving,Action::Refresh)].align_y(Alignment::Center)].spacing(12);
    let gateway = if app.connections.config.mode==super::connections::Mode::Local { tr("Local gateway") } else { app.connections.config.url.as_str() };
    body=body.push(text(crate::tr_format!("Selected gateway: {gateway}", "所选网关：{gateway}", "所選閘道：{gateway}")).size(12).color(p.muted));
    if s.loading { body=body.push(text(tr("Loading Teams…")).size(12).color(p.muted)); }
    if let Some(error)=&s.error { body=body.push(text(error).size(12).color(iced::Color::from_rgb8(220,80,80))); }
    if let Some(note)=&s.notice { body=body.push(text(note).size(12).color(p.muted)); }
    if s.status["initialized"]==false {
        let local=app.connections.config.mode==super::connections::Mode::Local;
        body=body.push(text(tr("Teams is not initialized for this gateway. The local owner can initialize it after enrolling an OAuth owner.")).size(12))
            .push(action(tr("Initialize Teams"),local&&!s.saving&&!s.needs_reload,Action::Initialize));
    } else if s.status["initialized"]==true {
        body=body.push(text(crate::tr_format!("Revision {} · Teams {}", "版本 {} · 团队{}", "版本 {} · 團隊{}",s.status["revision"],if s.status["teams_enabled"]==true {"enabled"}else{"disabled"})).size(12).color(p.muted));
        body=body.push(text(crate::tr_format!("Profile {} · Your member {}", "配置 {} · 你的成员身份 {}", "設定檔 {} · 你的成員身分 {}",short(s.status["profile"].as_str().unwrap_or("")),short(s.status["member"].as_str().unwrap_or("")))).size(12).color(p.muted));
        if s.status["owner"]==true { let enabled=s.status["teams_enabled"]==true; body=body.push(action(if enabled {tr("Disable Teams")} else {tr("Enable Teams")},active(s,"owner"),Action::Enable(!enabled))); }
        if s.status["owner"]==true {
            body=body.push(row![pick_list(s.resources.clone(),s.resource.clone(),|resource|Message::Teams(Action::Resource(resource))).placeholder(tr("Select existing project, bot or group")).text_size(12).padding([6,10]).width(300),action(tr("Register scope"),active(s,"owner")&&s.resource.is_some(),Action::RegisterScope)].spacing(8));
        }
        let opts=scopes(&s.status);
        body=body.push(row![text(tr("Administration scope")).size(12),pick_list(opts,s.scope.clone(),|scope|Message::Teams(Action::Scope(scope))).placeholder(tr("No administration scopes")).text_size(12).padding([6,10]).width(250)].spacing(10).align_y(Alignment::Center));
        if allowed(s,"enroll_members") {
            body=body.push(text(tr("Verified enrollment requests")).size(14).font(ui::medium()));
            if s.status["owner"]!=true {
                body=body.push(row![text_input(tr("Request code"),&s.lookup).on_input(|v|Message::Teams(Action::Lookup(v))).size(12).padding([6,10]),action(tr("Find request"),active(s,"enroll_members"),Action::FindPending)].spacing(8));
            }
            if s.pending.is_empty() {body=body.push(text(tr("No requests loaded.")).size(12).color(p.muted));}
            for account in &s.pending {
                let request=account["request"].as_str().unwrap_or_default();
                let identity=&account["identity"];
                let issuer=identity["issuer"].as_str().filter(|s|!s.is_empty()); let subject=identity["subject"].as_str().filter(|s|!s.is_empty());
                body=body.push(row![text(format!("{} · {}",issuer.unwrap_or(tr("Unknown issuer")),subject.unwrap_or(tr("Unknown account")))).size(12).width(Fill), action(tr("Enroll"),active(s,"enroll_members")&&!request.is_empty()&&issuer.is_some()&&subject.is_some()&&s.scope.is_some(),Action::Enroll(request.into()))].spacing(8).align_y(Alignment::Center));
            }
        }
        if allowed(s,"create_roles") || allowed(s,"edit_roles") || allowed(s,"assign_roles") {
            body=body.push(text(tr("Roles and assignments")).size(14).font(ui::medium()));
            let available=roles(&s.policy); body=body.push(row![pick_list(available,s.role.clone(),|r|Message::Teams(Action::Role(r))).placeholder(tr("Select role")).text_size(12).padding([6,10]).width(250),action(tr("New role"),active(s,"create_roles"),Action::NewRole)].spacing(8));
            if allowed(s,"create_roles") || allowed(s,"edit_roles") {
                body=body.push(row![text_input(tr("Role name"),&s.name).on_input(|v|Message::Teams(Action::RoleName(v))).size(12).padding([6,10]),text_input(tr("Tier"),&s.tier).on_input(|v|Message::Teams(Action::RoleTier(v))).size(12).padding([6,10]).width(90)].spacing(8));
                body=body.push(text(tr("Role scopes")).size(12));
                for scope in scopes(&s.status) { let id=scope.id.clone(); let selected=s.role_scopes.contains(&id); body=body.push(checkbox(selected).label(scope.label).on_toggle(move |v|Message::Teams(Action::RoleScope(id.clone(),v))).text_size(12)); }
                body=body.push(button(text(crate::tr_format!("{} permissions · {} selected", "{} 项权限 · 已选择 {} 项", "{} 項權限 · 已選取 {} 項",if s.show_permissions {tr("Hide")} else {tr("Edit")},s.grants.len())).size(12)).padding([5,10]).on_press(Message::Teams(Action::TogglePermissions)));
                if s.show_permissions { for grant in s.status["actions"].as_array().into_iter().flatten() {
                    let key=grant.to_string(); let label=grant.as_str().map(str::to_owned).or_else(||grant["host"].as_str().map(str::to_owned)).unwrap_or_else(||key.clone());
                    let checked=s.grants.contains(&key); body=body.push(checkbox(checked).label(label).on_toggle(move |v|Message::Teams(Action::Permission(key.clone(),v))).text_size(12));
                }
                if s.status["reliquary_enabled"]==true {
                    body=body.push(text(tr("Reliquary permissions")).size(12).font(ui::medium()));
                    for grant in s.status["rel_permissions"].as_array().into_iter().flatten().filter(|grant|grant.is_string()) {
                        if s.status["actions"].as_array().is_some_and(|actions|actions.contains(grant)) {continue;}
                        let key=grant.to_string(); let label=grant.as_str().unwrap_or_default().to_owned(); let checked=s.grants.contains(&key);
                        body=body.push(checkbox(checked).label(label).on_toggle(move |v|Message::Teams(Action::Permission(key.clone(),v))).text_size(12));
                    }
                } else {
                    body=body.push(text(tr("Permissions not shown by this provider remain in existing roles.")).size(11).color(p.muted));
                }}
                body=body.push(row![action(tr("Create role"),active(s,"create_roles")&&s.role.is_none(),Action::CreateRole),action(tr("Save role changes"),active(s,"edit_roles")&&s.role.is_some(),Action::EditRole),action(tr("Retire role…"),active(s,"edit_roles")&&s.role.is_some()&&!s.confirm_retire,Action::AskRetire(true))].spacing(8));
                if s.confirm_retire {
                    body=body.push(text(tr("Retiring this role removes its assignments. Continue?")).size(12).color(p.muted))
                        .push(row![action(tr("Cancel"),!s.saving,Action::AskRetire(false)),action(tr("Retire role"),active(s,"edit_roles")&&s.role.is_some(),Action::RetireRole)].spacing(8));
                }
            }
            if allowed(s,"assign_roles") {
                body=body.push(row![pick_list(members(&s.policy),s.member.clone(),|m|Message::Teams(Action::Member(m))).placeholder(tr("Select member")).text_size(12).padding([6,10]).width(250),action(tr("Assign selected role"),active(s,"assign_roles")&&s.member.is_some()&&s.role.is_some()&&s.scope.is_some(),Action::AssignRole)].spacing(8));
                for assignment in s.policy["assignments"].as_array().into_iter().flatten() {
                    if assignment["scope"].as_str() != s.scope.as_ref().map(|scope|scope.id.as_str()) { continue; }
                    let member=assignment["member"].as_str().unwrap_or_default(); let role=assignment["role"].as_str().unwrap_or_default();
                    let name=s.policy["roles"][role]["name"].as_str().unwrap_or(tr("Role"));
                    body=body.push(row![text(format!("{} · {}",short(member),name)).size(12).width(Fill),action(tr("Remove assignment"),active(s,"assign_roles"),Action::Unassign(assignment.clone()))].spacing(8).align_y(Alignment::Center));
                }
            }
        }
        if allowed(s,"remove_members") {
            body=body.push(row![pick_list(members(&s.policy),s.member.clone(),|m|Message::Teams(Action::Member(m))).placeholder(tr("Select member")).text_size(12).padding([6,10]).width(250),action(tr("Remove member"),active(s,"remove_members")&&s.member.is_some(),Action::RevokeMember)].spacing(8));
        }
        if s.status["reliquary_enabled"]==true {
            body=body.push(text("Reliquary").size(14).font(ui::medium()));
            if allowed(s,"bind_phy") {
                let current=s.member.as_ref().and_then(|member|s.policy["members"][&member.id]["phy"].as_str());
                body=body.push(row![pick_list(members(&s.policy),s.member.clone(),|m|Message::Teams(Action::Member(m))).placeholder(tr("Select member")).text_size(12).padding([6,10]).width(250),
                    text(current.map(|id|crate::tr_format!("Linked PHY: {id}", "已关联 PHY：{id}", "已關聯 PHY：{id}")).unwrap_or_else(||tr("No PHY linked").into())).size(12).color(p.muted)].spacing(8).align_y(Alignment::Center))
                    .push(row![text_input(tr("Existing PHY owner UUID"),&s.phy_owner).on_input(|v|Message::Teams(Action::PhyOwner(v))).size(12).padding([6,10]),
                        action(tr("Link PHY"),active(s,"bind_phy")&&s.member.is_some()&&!s.phy_owner.trim().is_empty(),Action::RegisterPhy),
                        action(tr("Withdraw PHY"),active(s,"bind_phy")&&s.member.is_some()&&current.is_some(),Action::WithdrawPhy)].spacing(8));
            }
            if allowed(s,"bind_scope") {
                let selected=s.rel.as_ref().map(|rel|rel.id.as_str());
                let bound=selected.is_some_and(|id|scope_rels(s).iter().any(|rel|rel.as_str()==Some(id)));
                let current=scope_rels(s).iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
                body=body.push(text(if current.is_empty(){String::from(tr("No RELs bound to this scope."))}else{crate::tr_format!("Bound RELs: {current}", "已绑定的 REL：{current}", "已綁定的 REL：{current}")}).size(12).color(p.muted))
                    .push(row![pick_list(registered_rels(&s.policy),s.rel.clone(),|rel|Message::Teams(Action::Rel(rel))).placeholder(tr("Select registered REL")).text_size(12).padding([6,10]).width(300),
                        action(tr("Bind REL"),active(s,"bind_scope")&&s.scope.is_some()&&s.rel.is_some()&&!bound,Action::BindRel),
                        action(tr("Unbind REL"),active(s,"bind_scope")&&s.scope.is_some()&&s.rel.is_some()&&bound,Action::UnbindRel)].spacing(8))
                    .push(row![text_input(tr("REL owner UUID"),&s.rel_owner).on_input(|v|Message::Teams(Action::RelOwner(v))).size(12).padding([6,10]),
                        action(tr("Bind entered REL"),active(s,"bind_scope")&&s.scope.is_some()&&uuid::Uuid::parse_str(s.rel_owner.trim()).is_ok(),Action::BindEnteredRel)].spacing(8));
            }
            if s.status["owner"] == true {
                let scope_ready = active(s, "bind_scope") && s.scope.is_some();
                body = body.push(row![
                    action(tr("New REL owner ID"), scope_ready, Action::NewRelOwner),
                    action(
                        tr("Register and bind REL"),
                        scope_ready && uuid::Uuid::parse_str(s.rel_owner.trim()).is_ok(),
                        Action::RegisterAndBindRel,
                    ),
                ].spacing(8));
            }
            if s.status["owner"]==true && let Some(enabled)=s.policy["fine_grained_reads"].as_bool() {
                body=body.push(action(if enabled {tr("Disable fine-grained REL reads")}else{tr("Enable fine-grained REL reads")},active(s,"owner"),Action::FineGrained(!enabled)));
            }
        }
        if allowed(s,"read_audit") {
            body=body.push(text(tr("Recent policy audit")).size(14).font(ui::medium()));
            for receipt in &s.audit {
                let changes = receipt["changes"].as_array().into_iter().flatten().filter_map(|change|change["kind"].as_str()).collect::<Vec<_>>().join(", ");
                body=body.push(text(crate::tr_format!("Revision {} · actor {} · {}", "版本 {} · 操作者 {} · {}", "版本 {} · 操作者 {} · {}",receipt["revision"],short(receipt["actor"].as_str().unwrap_or("")),changes)).size(12).color(p.muted));
            }
        }
    } else if !s.loading { body=body.push(text(tr("Reload to connect to the selected gateway.")).size(12).color(p.muted)); }
    settings::settings_content(container(body).width(Fill).into())
}
