//! Scheduler reads expose a selected set of fields, never scripts, paths or
//! delivery destinations. Changes under /api/jobs require a one-use private
//! grant. The owner's browser has a separate Inbox-only creation route.
use super::scheduler::{JobOperation as Operation, PublicJobDraft as Draft};
use super::*;

pub(super) fn routes() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/webapp/inbox/routines", post(create_inbox_routine))
        .route("/api/jobs", get(list).post(create))
        .route("/api/jobs/{job_id}", get(inspect).delete(remove))
        .route("/api/jobs/{job_id}/pause", post(pause))
        .route("/api/jobs/{job_id}/resume", post(resume))
        .route("/api/jobs/{job_id}/run", post(trigger))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InboxRoutine {
    scope: String,
    request_id: String,
    name: String,
    prompt: String,
    schedule: String,
}

async fn create_inbox_routine(
    RunAccess(access): RunAccess,
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    profile: Result<Query<ProfileQuery>, QueryRejection>,
    input: Result<Json<InboxRoutine>, JsonRejection>,
) -> Result<Response, Response> {
    check_profile(&shared, query(profile)?.profile.as_deref())?;
    let draft = body(input)?;
    if !shared.auth.permits_inbox_creation(&access, &headers, &shared.profile_id, &draft.scope) {
        return Err(failure(
            StatusCode::FORBIDDEN,
            4403,
            "permission_denied",
            "Sign in as this profile's owner to create an Inbox routine",
        ));
    }
    let op = Operation::CreateInbox {
        key: draft.request_id,
        name: draft.name,
        prompt: draft.prompt,
        schedule: draft.schedule,
    };
    Ok(change(shared, access, op).await)
}

struct Operator(auth::Access);

impl FromRequestParts<Arc<Shared>> for Operator {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, shared: &Arc<Shared>) -> Result<Self, Response> {
        let RunAccess(access) = RunAccess::from_request_parts(parts, shared).await?;
        let q = query(Query::<ProfileQuery>::from_request_parts(parts, shared).await)?;
        check_profile(shared, q.profile.as_deref())?;
        if !access.provider_admin() {
            return Err(failure(
                StatusCode::FORBIDDEN,
                4403,
                "permission_denied",
                "Job access requires a profile operator",
            ));
        }
        Ok(Self(access))
    }
}

struct Change(auth::Access);

impl FromRequestParts<Arc<Shared>> for Change {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, shared: &Arc<Shared>) -> Result<Self, Response> {
        let Operator(access) = Operator::from_request_parts(parts, shared).await?;
        let mut tickets = parts.headers.get_all("x-mercury-job-ticket").iter();
        let token = tickets.next().and_then(|v| v.to_str().ok());
        if access.audience != auth::Audience::Local
            || tickets.next().is_some()
            || !token.is_some_and(|value| shared.tickets.redeem_job(value, &shared.profile_id))
        {
            return Err(failure(
                StatusCode::FORBIDDEN,
                4403,
                "permission_denied",
                "Use a fresh private job ticket on the local owner connection",
            ));
        }
        Ok(Self(access))
    }
}

async fn read(shared: Arc<Shared>, access: auth::Access, id: Option<String>) -> Response {
    result(
        scheduler::public_jobs(shared, id).await,
        StatusCode::OK,
        &access,
    )
}

async fn list(Operator(access): Operator, State(shared): State<Arc<Shared>>) -> Response {
    read(shared, access, None).await
}

async fn inspect(
    Operator(access): Operator,
    State(shared): State<Arc<Shared>>,
    path: Result<Path<String>, PathRejection>,
) -> Result<Response, Response> {
    Ok(read(shared, access, Some(route_path(path)?)).await)
}

async fn change(shared: Arc<Shared>, access: auth::Access, op: Operation) -> Response {
    let status = match op {
        Operation::Create(_) | Operation::CreateInbox { .. } => StatusCode::CREATED,
        Operation::Trigger(..) => StatusCode::ACCEPTED,
        _ => StatusCode::OK,
    };
    result(scheduler::change_job(shared, op).await, status, &access)
}

async fn create(
    Change(access): Change,
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    input: Result<Json<Draft>, JsonRejection>,
) -> Result<Response, Response> {
    if headers.contains_key("idempotency-key") {
        return Err(invalid(
            "Idempotency-Key applies to firing an existing job. Creating a job is not retryable.",
        ));
    }
    Ok(change(shared, access, Operation::Create(body(input)?)).await)
}

async fn pause(
    Change(access): Change,
    State(shared): State<Arc<Shared>>,
    path: Result<Path<String>, PathRejection>,
) -> Result<Response, Response> {
    Ok(change(shared, access, Operation::Pause(route_path(path)?)).await)
}

async fn resume(
    Change(access): Change,
    State(shared): State<Arc<Shared>>,
    path: Result<Path<String>, PathRejection>,
) -> Result<Response, Response> {
    Ok(change(shared, access, Operation::Resume(route_path(path)?)).await)
}

async fn remove(
    Change(access): Change,
    State(shared): State<Arc<Shared>>,
    path: Result<Path<String>, PathRejection>,
) -> Result<Response, Response> {
    Ok(change(shared, access, Operation::Remove(route_path(path)?)).await)
}

async fn trigger(
    Change(access): Change,
    State(shared): State<Arc<Shared>>,
    path: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
) -> Result<Response, Response> {
    let key = keys::key(&headers, &access, "job-run")?.unwrap_or_else(run_projection::request_id);
    Ok(change(shared, access, Operation::Trigger(route_path(path)?, key)).await)
}
