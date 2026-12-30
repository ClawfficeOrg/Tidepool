//! Host registry HTTP surface (task 1.2.1).
//!
//! - `GET    /v1/hosts`       — list live hosts
//! - `POST   /v1/hosts`       — register a host (slug derived from hostname)
//! - `GET    /v1/hosts/{id}`  — fetch one live host
//! - `PATCH  /v1/hosts/{id}`  — rename slug/display name; id is immutable
//! - `DELETE /v1/hosts/{id}`  — revoke the pool relationship
//! - `POST   /v1/hosts/{id}/executions/{execution_id}/interrupt` — send
//!   `interrupt_execution` to the host running that execution
//!
//! Revoked hosts are absent from every endpoint. Mutating routes reject a
//! viewer with the hub problem contract.

use crate::api::problem::{Problem, ProblemCode};
use crate::entities::host::HostView;
use crate::entities::host_capability::{AgentCapability, AgentSelection};
use crate::entities::host_execution::HostExecutionView;
use crate::middleware::auth::OperatorAuth;
use crate::services::api_keys::{AuditActor, AuditEntry};
use crate::services::enrollment;
use crate::services::host_capability::{self as capability_svc, HostCapabilityError};
use crate::services::host_presence;
use crate::services::host_protocol::{self as protocol_svc, HostProtocolError};
use crate::services::hosts::{self as host_svc, HostServiceError, NewHost, RenameHost};
use actix_web::{HttpRequest, HttpResponse, http::StatusCode, web};
use serde::{Deserialize, Serialize};
use sqlx::MySqlPool;
use validator::Validate;

/// Register the host routes.
pub fn config(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/v1/hosts")
            .route("", web::get().to(list_hosts))
            .route("", web::post().to(register_host))
            .route(
                "/enrollment-tokens",
                web::post().to(crate::api::enrollment::mint_enrollment_token),
            )
            .route(
                "/enroll",
                web::post().to(crate::api::enrollment::enroll_host),
            )
            .route("/{id}/execution", web::post().to(grant_execution))
            .route("/{id}/execution", web::delete().to(revoke_execution))
            .route("/{id}/capabilities", web::get().to(get_capabilities))
            .route("/{id}/capabilities", web::post().to(report_capabilities))
            .route("/{id}/executions", web::post().to(create_execution))
            .route(
                "/{id}/executions/{execution_id}/interrupt",
                web::post().to(interrupt_execution),
            )
            .route("/{id}", web::get().to(get_host))
            .route("/{id}", web::patch().to(rename_host))
            .route("/{id}", web::delete().to(revoke_host)),
    );
}

/// List response.
#[derive(Debug, Serialize)]
pub struct HostsResponse {
    /// Live hosts, ordered by slug.
    pub hosts: Vec<HostView>,
}

/// Registration payload.
#[derive(Debug, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct CreateHostRequest {
    /// Hostname reported by the machine.
    #[validate(length(min = 1, max = 255))]
    pub hostname: String,
    /// Optional display name; defaults to the hostname.
    #[validate(length(min = 1, max = 128))]
    pub display_name: Option<String>,
}

/// Rename payload; at least one field is required.
#[derive(Debug, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct RenameHostRequest {
    /// New friendly slug.
    #[validate(length(min = 1, max = 255))]
    pub slug: Option<String>,
    /// New display name.
    #[validate(length(min = 1, max = 128))]
    pub display_name: Option<String>,
}

fn actor(auth: &OperatorAuth) -> AuditActor {
    AuditActor::member(&auth.operator.public_id, &auth.operator.email)
}

#[tracing::instrument(skip(pool, auth))]
async fn list_hosts(
    pool: Option<web::Data<MySqlPool>>,
    auth: OperatorAuth,
    req: HttpRequest,
) -> HttpResponse {
    let Some(pool) = pool else {
        return db_unavailable(&req);
    };
    if let Err(error) = host_presence::refresh_stale(pool.get_ref(), chrono::Utc::now()).await {
        tracing::warn!(error = %error, "host presence refresh failed");
    }
    match host_svc::list_hosts(pool.get_ref(), auth.organization_id()).await {
        Ok(hosts) => HttpResponse::Ok().json(HostsResponse {
            hosts: hosts.iter().map(HostView::from).collect(),
        }),
        Err(e) => map_error(e, &req),
    }
}

#[tracing::instrument(skip(pool, auth, body))]
async fn register_host(
    pool: Option<web::Data<MySqlPool>>,
    auth: OperatorAuth,
    body: web::Json<CreateHostRequest>,
    req: HttpRequest,
) -> HttpResponse {
    if let Err(e) = auth.require_mutating() {
        return error_response(e);
    }
    let Some(pool) = pool else {
        return db_unavailable(&req);
    };
    if let Err(e) = body.validate() {
        return validation_error(&req, &e.to_string());
    }

    let input = NewHost {
        hostname: body.hostname.clone(),
        display_name: body.display_name.clone(),
    };
    match host_svc::register_host(pool.get_ref(), auth.organization_id(), input, actor(&auth)).await
    {
        Ok(host) => HttpResponse::Created().json(HostView::from(&host)),
        Err(e) => map_error(e, &req),
    }
}

#[tracing::instrument(skip(pool, auth))]
async fn get_host(
    pool: Option<web::Data<MySqlPool>>,
    auth: OperatorAuth,
    path: web::Path<String>,
    req: HttpRequest,
) -> HttpResponse {
    let Some(pool) = pool else {
        return db_unavailable(&req);
    };
    if let Err(error) = host_presence::refresh_stale(pool.get_ref(), chrono::Utc::now()).await {
        tracing::warn!(error = %error, "host presence refresh failed");
    }
    match host_svc::find_host(pool.get_ref(), auth.organization_id(), &path.into_inner()).await {
        Ok(Some(host)) => HttpResponse::Ok().json(HostView::from(&host)),
        Ok(None) => not_found(&req),
        Err(e) => map_error(e, &req),
    }
}

#[tracing::instrument(skip(pool, auth, body))]
async fn rename_host(
    pool: Option<web::Data<MySqlPool>>,
    auth: OperatorAuth,
    path: web::Path<String>,
    body: web::Json<RenameHostRequest>,
    req: HttpRequest,
) -> HttpResponse {
    if let Err(e) = auth.require_mutating() {
        return error_response(e);
    }
    let Some(pool) = pool else {
        return db_unavailable(&req);
    };
    if let Err(e) = body.validate() {
        return validation_error(&req, &e.to_string());
    }

    let input = RenameHost {
        slug: body.slug.clone(),
        display_name: body.display_name.clone(),
    };
    match host_svc::rename_host(
        pool.get_ref(),
        auth.organization_id(),
        &path.into_inner(),
        input,
        actor(&auth),
    )
    .await
    {
        Ok(host) => HttpResponse::Ok().json(HostView::from(&host)),
        Err(e) => map_error(e, &req),
    }
}

#[tracing::instrument(skip(pool, auth))]
async fn revoke_host(
    pool: Option<web::Data<MySqlPool>>,
    auth: OperatorAuth,
    path: web::Path<String>,
    req: HttpRequest,
) -> HttpResponse {
    if let Err(e) = auth.require_mutating() {
        return error_response(e);
    }
    let Some(pool) = pool else {
        return db_unavailable(&req);
    };
    let public_id = path.into_inner();
    match host_svc::revoke_host(
        pool.get_ref(),
        auth.organization_id(),
        &public_id,
        actor(&auth),
    )
    .await
    {
        Ok(()) => {
            if let Err(error) = host_presence::forget_host(pool.get_ref(), &public_id).await {
                tracing::warn!(error = %error, "failed to forget revoked host presence");
            }
            HttpResponse::NoContent().finish()
        }
        Err(e) => map_error(e, &req),
    }
}

/// Capability report payload sent by the host.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityReportRequest {
    /// Reported variants; an empty list means the host can run nothing.
    pub capabilities: Vec<AgentCapability>,
}

#[tracing::instrument(skip(pool, auth))]
async fn grant_execution(
    pool: Option<web::Data<MySqlPool>>,
    auth: OperatorAuth,
    path: web::Path<String>,
    req: HttpRequest,
) -> HttpResponse {
    if let Err(e) = auth.require_mutating() {
        return error_response(e);
    }
    let Some(pool) = pool else {
        return db_unavailable(&req);
    };
    match capability_svc::grant_execution(
        pool.get_ref(),
        auth.organization_id(),
        &path.into_inner(),
        actor(&auth),
    )
    .await
    {
        Ok(host) => HttpResponse::Ok().json(HostView::from(&host)),
        Err(e) => map_capability_error(e, &req),
    }
}

#[tracing::instrument(skip(pool, auth))]
async fn revoke_execution(
    pool: Option<web::Data<MySqlPool>>,
    auth: OperatorAuth,
    path: web::Path<String>,
    req: HttpRequest,
) -> HttpResponse {
    if let Err(e) = auth.require_mutating() {
        return error_response(e);
    }
    let Some(pool) = pool else {
        return db_unavailable(&req);
    };
    match capability_svc::revoke_execution(
        pool.get_ref(),
        auth.organization_id(),
        &path.into_inner(),
        actor(&auth),
    )
    .await
    {
        Ok(host) => HttpResponse::Ok().json(HostView::from(&host)),
        Err(e) => map_capability_error(e, &req),
    }
}

#[tracing::instrument(skip(pool, auth))]
async fn get_capabilities(
    pool: Option<web::Data<MySqlPool>>,
    auth: OperatorAuth,
    path: web::Path<String>,
    req: HttpRequest,
) -> HttpResponse {
    let Some(pool) = pool else {
        return db_unavailable(&req);
    };
    match capability_svc::get_report(pool.get_ref(), auth.organization_id(), &path.into_inner())
        .await
    {
        Ok(Some(report)) => HttpResponse::Ok().json(report),
        Ok(None) => not_found(&req),
        Err(e) => map_capability_error(e, &req),
    }
}

/// Host-facing report. Authenticates with the relationship credential and
/// requires the execution grant.
#[tracing::instrument(skip(pool, req, body))]
async fn report_capabilities(
    pool: Option<web::Data<MySqlPool>>,
    path: web::Path<String>,
    body: web::Json<CapabilityReportRequest>,
    req: HttpRequest,
) -> HttpResponse {
    let Some(pool) = pool else {
        return db_unavailable(&req);
    };
    let host_id = path.into_inner();
    let header_host = match req
        .headers()
        .get("x-host-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(value) => value.to_string(),
        None => return unauthorized(&req, "X-Host-Id is required"),
    };
    if header_host != host_id {
        return unauthorized(&req, "X-Host-Id does not match the route");
    }
    let Some(credential) = req
        .headers()
        .get("x-host-credential")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return unauthorized(&req, "X-Host-Credential is required");
    };

    match enrollment::authenticate_host(pool.get_ref(), &host_id, credential).await {
        Ok(_) => {}
        Err(enrollment::EnrollmentError::InvalidCredentials) => {
            return unauthorized(&req, "invalid host credential");
        }
        Err(error) => {
            tracing::error!(error = %error, "host capability report authentication failed");
            return internal_error(&req);
        }
    }

    // The host does not need a member organization; resolve it from the row.
    let organization_id: u64 = match sqlx::query_scalar(
        "SELECT organization_id FROM hosts WHERE public_id = ? AND status <> 'revoked'",
    )
    .bind(&host_id)
    .fetch_optional(pool.get_ref())
    .await
    {
        Ok(Some(id)) => id,
        Ok(None) => return not_found(&req),
        Err(error) => {
            tracing::error!(error = %error, "host organization lookup failed");
            return internal_error(&req);
        }
    };

    match capability_svc::report_capabilities(
        pool.get_ref(),
        organization_id,
        &host_id,
        body.capabilities.clone(),
    )
    .await
    {
        Ok(report) => HttpResponse::Ok().json(report),
        Err(e) => map_capability_error(e, &req),
    }
}

fn unauthorized(req: &HttpRequest, detail: &str) -> HttpResponse {
    Problem::from_request(
        req,
        StatusCode::UNAUTHORIZED,
        ProblemCode::Unauthorized,
        detail,
    )
    .into_response()
}

fn internal_error(req: &HttpRequest) -> HttpResponse {
    Problem::from_request(
        req,
        StatusCode::INTERNAL_SERVER_ERROR,
        ProblemCode::InternalError,
        "internal error",
    )
    .into_response()
}

fn map_capability_error(error: HostCapabilityError, req: &HttpRequest) -> HttpResponse {
    let (status, code, detail) = match error {
        HostCapabilityError::NotFound => (
            StatusCode::NOT_FOUND,
            ProblemCode::NotFound,
            "host not found".to_string(),
        ),
        HostCapabilityError::NotGranted => (
            StatusCode::FORBIDDEN,
            ProblemCode::Forbidden,
            "host.execute: execution has not been granted for this host".to_string(),
        ),
        HostCapabilityError::Invalid(message) => (
            StatusCode::BAD_REQUEST,
            ProblemCode::InvalidRequest,
            message,
        ),
        HostCapabilityError::Unavailable { field, value } => (
            StatusCode::UNPROCESSABLE_ENTITY,
            ProblemCode::ValidationFailed,
            format!("{field}: host cannot run '{value}'"),
        ),
        HostCapabilityError::Database(error) => {
            tracing::error!(error = %error, "host capability operation failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                ProblemCode::InternalError,
                "internal error".to_string(),
            )
        }
    };
    Problem::from_request(req, status, code, detail).into_response()
}

/// Create-agent intent from the pool.
#[derive(Debug, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct CreateExecutionRequest {
    /// Stable idempotency key chosen by the pool.
    #[validate(length(min = 1, max = 64))]
    pub execution_id: String,
    /// Prompt text.
    #[validate(length(min = 1, max = 1_000_000))]
    pub prompt: String,
    /// Optional agent selection, checked against the host's capability report
    /// and sent in `create_agent`.
    #[serde(default)]
    pub agent: Option<AgentSelection>,
    /// Optional project name sent in `create_agent`; never a path.
    #[serde(default)]
    pub project: Option<String>,
}

/// Create/replay response.
#[derive(Debug, Serialize)]
pub struct CreateExecutionResponse {
    /// Execution state.
    pub execution: HostExecutionView,
    /// True when the intent already existed and was replayed.
    pub replayed: bool,
}

#[tracing::instrument(skip(pool, auth, body))]
async fn create_execution(
    pool: Option<web::Data<MySqlPool>>,
    auth: OperatorAuth,
    path: web::Path<String>,
    body: web::Json<CreateExecutionRequest>,
    req: HttpRequest,
) -> HttpResponse {
    if let Err(e) = auth.require_mutating() {
        return error_response(e);
    }
    let Some(pool) = pool else {
        return db_unavailable(&req);
    };
    if let Err(e) = body.validate() {
        return validation_error(&req, &e.to_string());
    }

    let host_id = path.into_inner();
    if let Some(agent) = &body.agent
        && let Err(e) = capability_svc::validate_agent_for_host(
            pool.get_ref(),
            auth.organization_id(),
            &host_id,
            agent,
        )
        .await
    {
        return map_capability_error(e, &req);
    }
    let options = protocol_svc::CreateAgentOptions {
        agent: body.agent.clone(),
        project: body.project.clone(),
    };

    match protocol_svc::create_execution_with(
        pool.get_ref(),
        auth.organization_id(),
        &host_id,
        &body.execution_id,
        &body.prompt,
        &options,
    )
    .await
    {
        Ok((execution, replayed)) => {
            crate::services::api_keys::audit(
                pool.get_ref(),
                AuditEntry {
                    organization_id: auth.organization_id(),
                    actor: actor(&auth),
                    action: "host.execution_create",
                    target_kind: Some("execution"),
                    target_public_id: Some(&execution.id),
                    detail: serde_json::json!({ "replayed": replayed }),
                },
            )
            .await;
            let status = if replayed {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            HttpResponse::build(status).json(CreateExecutionResponse {
                execution,
                replayed,
            })
        }
        Err(e) => map_protocol_error(e, &req),
    }
}

/// Interrupt response.
#[derive(Debug, Serialize)]
pub struct InterruptExecutionResponse {
    /// Execution state as recorded when the request was handled. The host's
    /// `execution_completed` frame updates it later.
    pub execution: HostExecutionView,
    /// True when `interrupt_execution` was sent; false when the execution was
    /// already terminal and nothing was sent.
    pub sent: bool,
}

/// Require a single dispatch record for this key. Older runs and missing
/// audit evidence stay under operator control.
async fn owns_manual_execution(
    pool: &MySqlPool,
    key: &crate::middleware::api_key::ApiKeyAuth,
    host_id: &str,
    execution_id: &str,
) -> Result<bool, sqlx::Error> {
    let count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM run_steps s
         JOIN runs r ON r.id = s.run_id
         JOIN audit_events a ON a.organization_id = r.organization_id
            AND a.target_kind = 'run' AND a.target_public_id = r.public_id
         WHERE r.organization_id = ? AND r.origin = 'manual'
            AND s.host_public_id = ? AND s.execution_id = ?
            AND a.action = 'run.dispatch' AND a.actor_kind = 'api_key'
            AND a.actor_public_id = ?",
    )
    .bind(key.organization_id())
    .bind(host_id)
    .bind(execution_id)
    .bind(&key.key.public_id)
    .fetch_one(pool)
    .await?;
    Ok(count == 1)
}

/// Ask the host running an execution to stop it.
#[tracing::instrument(skip(pool, auth))]
async fn interrupt_execution(
    pool: Option<web::Data<MySqlPool>>,
    auth: crate::api::manual_runs::HubAuth,
    path: web::Path<(String, String)>,
    req: HttpRequest,
) -> HttpResponse {
    use crate::api::manual_runs::HubAuth;
    use crate::entities::api_key::ApiKeyScope;
    if let Err(e) = auth.require_write(ApiKeyScope::RunsDispatch) {
        return error_response(e);
    }
    let Some(pool) = pool else {
        return db_unavailable(&req);
    };
    let (host_id, execution_id) = path.into_inner();

    let principal = match &auth {
        HubAuth::Member(member) => actor(member),
        HubAuth::Key(key) => {
            if let Err(e) = key.require_scope(ApiKeyScope::ProjectsRead) {
                return error_response(e);
            }
            let owned = owns_manual_execution(pool.get_ref(), key, &host_id, &execution_id).await;
            match owned {
                Ok(true) => AuditActor::api_key(&key.key.public_id, &key.key.prefix),
                Ok(false) => return map_protocol_error(HostProtocolError::ExecutionNotFound, &req),
                Err(_) => return db_unavailable(&req),
            }
        }
    };

    match protocol_svc::interrupt_host_execution(
        pool.get_ref(),
        auth.organization_id(),
        &host_id,
        &execution_id,
    )
    .await
    {
        Ok((execution, sent)) => {
            crate::services::api_keys::audit(
                pool.get_ref(),
                AuditEntry {
                    organization_id: auth.organization_id(),
                    actor: principal,
                    action: "host.execution_interrupt",
                    target_kind: Some("execution"),
                    target_public_id: Some(&execution.id),
                    detail: serde_json::json!({ "sent": sent }),
                },
            )
            .await;
            let status = if sent {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            };
            HttpResponse::build(status).json(InterruptExecutionResponse { execution, sent })
        }
        Err(e) => map_protocol_error(e, &req),
    }
}

fn map_protocol_error(error: HostProtocolError, req: &HttpRequest) -> HttpResponse {
    let (status, code, detail) = match error {
        HostProtocolError::NotFound => (
            StatusCode::NOT_FOUND,
            ProblemCode::NotFound,
            "host not found".to_string(),
        ),
        HostProtocolError::ExecutionNotFound => (
            StatusCode::NOT_FOUND,
            ProblemCode::NotFound,
            "execution not found".to_string(),
        ),
        HostProtocolError::NotGranted => (
            StatusCode::FORBIDDEN,
            ProblemCode::Forbidden,
            "host.execute: execution has not been granted for this host".to_string(),
        ),
        HostProtocolError::DaemonNotConnected { slug } => (
            StatusCode::CONFLICT,
            ProblemCode::DaemonNotConnected,
            format!("daemon_not_connected: host '{slug}' is offline"),
        ),
        HostProtocolError::SocketGone => (
            StatusCode::CONFLICT,
            ProblemCode::DaemonNotConnected,
            "daemon_not_connected: host socket is gone".to_string(),
        ),
        HostProtocolError::Invalid(message) => (
            StatusCode::BAD_REQUEST,
            ProblemCode::InvalidRequest,
            message,
        ),
        HostProtocolError::Database(error) => {
            tracing::error!(error = %error, "host execution creation failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                ProblemCode::InternalError,
                "internal error".to_string(),
            )
        }
    };
    Problem::from_request(req, status, code, detail).into_response()
}

fn db_unavailable(req: &HttpRequest) -> HttpResponse {
    Problem::from_request(
        req,
        StatusCode::SERVICE_UNAVAILABLE,
        ProblemCode::ServiceUnavailable,
        "database unavailable",
    )
    .into_response()
}

fn validation_error(req: &HttpRequest, detail: &str) -> HttpResponse {
    Problem::from_request(
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        ProblemCode::ValidationFailed,
        format!("validation: {detail}"),
    )
    .into_response()
}

fn not_found(req: &HttpRequest) -> HttpResponse {
    Problem::from_request(
        req,
        StatusCode::NOT_FOUND,
        ProblemCode::NotFound,
        "host not found",
    )
    .into_response()
}

fn error_response(error: actix_web::Error) -> HttpResponse {
    error.error_response()
}

fn map_error(error: HostServiceError, req: &HttpRequest) -> HttpResponse {
    let (status, code, detail) = match error {
        HostServiceError::Invalid(message) => (
            StatusCode::BAD_REQUEST,
            ProblemCode::InvalidRequest,
            message,
        ),
        HostServiceError::NotFound => (
            StatusCode::NOT_FOUND,
            ProblemCode::NotFound,
            "host not found".to_string(),
        ),
        HostServiceError::SlugConflict(slug) => (
            StatusCode::CONFLICT,
            ProblemCode::Conflict,
            format!("slug is already in use: {slug}"),
        ),
        HostServiceError::UnknownHostSlug { field, slug } => (
            StatusCode::UNPROCESSABLE_ENTITY,
            ProblemCode::ValidationFailed,
            format!("{field}: unknown host slug '{slug}'"),
        ),
        other => {
            tracing::error!(error = %other, "host operation failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                ProblemCode::InternalError,
                "internal error".to_string(),
            )
        }
    };
    Problem::from_request(req, status, code, detail).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{App, http::StatusCode as TestStatus, test};

    #[actix_web::test]
    async fn list_requires_a_member_token() {
        let app = test::init_service(App::new().configure(config)).await;
        let req = test::TestRequest::get().uri("/v1/hosts").to_request();
        assert_eq!(
            test::call_service(&app, req).await.status(),
            TestStatus::UNAUTHORIZED
        );
    }

    fn interrupt_key(scopes: &str) -> crate::middleware::api_key::ApiKeyAuth {
        use crate::entities::api_key::{ApiKey, ApiKeyStatus};
        use crate::middleware::api_key::ApiKeyAuth;
        ApiKeyAuth {
            key: ApiKey {
                id: 1,
                public_id: "11111111-1111-4111-8111-111111111111".into(),
                organization_id: 7,
                name: "CI".into(),
                prefix: "tpk_11111111".into(),
                secret_hash: String::new(),
                scopes: scopes.into(),
                status: ApiKeyStatus::Active,
                created_by: Some(2),
                last_used_at: None,
                revoked_at: None,
                created_at: "2026-10-19T12:00:00Z".parse().expect("ts"),
                updated_at: "2026-10-19T12:00:00Z".parse().expect("ts"),
            },
            request_id: "req-test".into(),
        }
    }

    #[actix_web::test]
    async fn interrupt_rejects_keys_missing_either_scope() {
        let pool = sqlx::mysql::MySqlPoolOptions::new()
            .connect_lazy("mysql://localhost/test")
            .unwrap();
        for scopes in [r#"["runs:dispatch"]"#, r#"["projects:read"]"#] {
            let response = interrupt_execution(
                Some(web::Data::new(pool.clone())),
                crate::api::manual_runs::HubAuth::Key(interrupt_key(scopes)),
                web::Path::from(("host".into(), "execution".into())),
                test::TestRequest::post().to_http_request(),
            )
            .await;
            assert_eq!(response.status(), TestStatus::FORBIDDEN);
        }
    }

    #[actix_web::test]
    #[ignore = "requires MySQL in the SDK conformance job"]
    async fn manual_interrupt_ownership() {
        // Connection-local tables keep this test independent of application data.
        let pool = sqlx::mysql::MySqlPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("DATABASE_URL").unwrap())
            .await
            .unwrap();
        let mut key = interrupt_key(r#"["runs:dispatch","projects:read"]"#);
        for statement in [
            "CREATE TEMPORARY TABLE runs AS SELECT 1 id, 7 organization_id, 'manual' origin, 'r' public_id",
            "CREATE TEMPORARY TABLE run_steps AS SELECT 1 run_id, 'host' host_public_id, 'exec' execution_id",
            "CREATE TEMPORARY TABLE audit_events AS SELECT 7 organization_id, 'run' target_kind, 'r' target_public_id, 'run.dispatch' action, 'api_key' actor_kind, 'owner' actor_public_id WHERE FALSE",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }
        assert!(
            !owns_manual_execution(&pool, &key, "host", "exec")
                .await
                .unwrap()
        );
        key.key.public_id = "owner".into();
        assert!(
            !owns_manual_execution(&pool, &key, "host", "exec")
                .await
                .unwrap()
        );
        sqlx::query(
            "INSERT INTO audit_events VALUES (7, 'run', 'r', 'run.dispatch', 'api_key', 'owner')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let other = interrupt_key(r#"["runs:dispatch","projects:read"]"#);
        assert!(
            !owns_manual_execution(&pool, &other, "host", "exec")
                .await
                .unwrap()
        );
        assert!(
            owns_manual_execution(&pool, &key, "host", "exec")
                .await
                .unwrap()
        );
        assert!(
            !owns_manual_execution(&pool, &key, "other", "exec")
                .await
                .unwrap()
        );
        assert!(
            !owns_manual_execution(&pool, &key, "host", "other")
                .await
                .unwrap()
        );
        key.key.organization_id = 8;
        assert!(
            !owns_manual_execution(&pool, &key, "host", "exec")
                .await
                .unwrap()
        );
    }

    #[actix_web::test]
    async fn interrupt_requires_authentication() {
        let app = test::init_service(App::new().configure(config)).await;
        let req = test::TestRequest::post()
            .uri("/v1/hosts/host-1/executions/exec-1/interrupt")
            .to_request();
        assert_eq!(
            test::call_service(&app, req).await.status(),
            TestStatus::UNAUTHORIZED
        );
    }

    #[actix_web::test]
    async fn register_requires_a_member_token() {
        let app = test::init_service(App::new().configure(config)).await;
        let req = test::TestRequest::post()
            .uri("/v1/hosts")
            .set_json(serde_json::json!({"hostname": "studio-mac"}))
            .to_request();
        assert_eq!(
            test::call_service(&app, req).await.status(),
            TestStatus::UNAUTHORIZED
        );
    }
}
