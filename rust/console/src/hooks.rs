//! Webhooks from the git hosts. Each connection has its own address and its
//! own secret, and a request without the right secret is refused before
//! anything else happens.

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::Value;

use crate::crypto::{constant_time_eq, hmac_sha256_hex};
use crate::db::{Connection, PullUpdate, Repo};
use crate::runner::{self, ReviewRequest};
use crate::{AppError, AppState, hosts, time};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/hooks/github/{connection}", post(github))
        .route("/hooks/gitlab/{connection}", post(gitlab))
}

/// The address a host delivers events for a connection to.
pub fn url(state: &AppState, connection: &Connection) -> String {
    format!(
        "{}/hooks/{}/{}",
        state.config.public_url, connection.kind, connection.id
    )
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// The connection a hook address names and its webhook secret.
async fn connection(
    state: &AppState,
    id: i64,
    kind: &str,
) -> Result<(Connection, String), AppError> {
    let connection = state
        .db
        .connection(id)
        .await?
        .filter(|connection| connection.kind == kind)
        .ok_or(AppError::NotFound)?;
    let secret = state
        .vault
        .open(&connection.hook_secret_enc)
        .map_err(AppError::Internal)?;
    Ok((connection, secret))
}

fn refused(reason: &'static str) -> Response {
    (StatusCode::FORBIDDEN, reason).into_response()
}

/// What an event says about one pull request.
struct Event<'a> {
    number: i64,
    title: &'a str,
    author: &'a str,
    url: &'a str,
    state: &'a str,
    head_sha: &'a str,
    /// The event brings code to review: a new pull request or new commits.
    review: bool,
}

/// Record the pull request and queue a review when the event calls for one.
async fn record(
    state: &AppState,
    repo: Option<Repo>,
    event: Event<'_>,
) -> Result<Response, AppError> {
    let Some(repo) = repo.filter(|repo| repo.enabled) else {
        return Ok((
            StatusCode::OK,
            "reviews are not enabled for this repository",
        )
            .into_response());
    };
    if event.number <= 0 || event.url.is_empty() {
        return Err(AppError::Invalid("the event names no pull request".into()));
    }
    let update = PullUpdate {
        repository: repo.id,
        number: event.number,
        title: event.title,
        author: event.author,
        url: event.url,
        state: event.state,
        head_sha: event.head_sha,
    };
    state.db.upsert_pull(&update, time::now()).await?;
    if !event.review || event.state != "open" {
        return Ok((StatusCode::OK, "recorded").into_response());
    }
    let request = ReviewRequest {
        repo,
        pr_number: event.number,
        pr_url: event.url.to_string(),
        origin: "webhook",
        requested_by: String::new(),
    };
    runner::enqueue(state, request).await?;
    Ok((StatusCode::OK, "review queued").into_response())
}

async fn github(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    body: String,
) -> Result<Response, AppError> {
    let (connection, secret) = connection(&state, id, hosts::GITHUB).await?;
    // `X-Hub-Signature-256` is an HMAC of the raw body, spelled `sha256=<hex>`.
    let expected = hmac_sha256_hex(secret.as_bytes(), body.as_bytes());
    let given = header(&headers, "x-hub-signature-256")
        .strip_prefix("sha256=")
        .unwrap_or_default();
    if !constant_time_eq(expected.as_bytes(), given.as_bytes()) {
        return Ok(refused("invalid X-Hub-Signature-256"));
    }
    if header(&headers, "x-github-event") != "pull_request" {
        return Ok((StatusCode::OK, "ignored event").into_response());
    }
    let event: Value = serde_json::from_str(&body)
        .map_err(|error| AppError::Invalid(format!("malformed JSON: {error}")))?;
    let pull = &event["pull_request"];
    let name = text(&event["repository"]["full_name"]);
    let repo = state
        .db
        .repo_for_hook(connection.id, "full_name", name)
        .await?;
    let pull_state = match (text(&pull["state"]), pull["merged"] == true) {
        ("open", _) => "open",
        (_, true) => "merged",
        _ => "closed",
    };
    let action = text(&event["action"]);
    let event = Event {
        number: pull["number"].as_i64().unwrap_or_default(),
        title: text(&pull["title"]),
        author: text(&pull["user"]["login"]),
        url: text(&pull["html_url"]),
        state: pull_state,
        head_sha: text(&pull["head"]["sha"]),
        review: matches!(
            action,
            "opened" | "synchronize" | "reopened" | "ready_for_review"
        ),
    };
    record(&state, repo, event).await
}

async fn gitlab(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    body: String,
) -> Result<Response, AppError> {
    let (connection, secret) = connection(&state, id, hosts::GITLAB).await?;
    if !constant_time_eq(
        header(&headers, "x-gitlab-token").as_bytes(),
        secret.as_bytes(),
    ) {
        return Ok(refused("invalid X-Gitlab-Token"));
    }
    let event: Value = serde_json::from_str(&body)
        .map_err(|error| AppError::Invalid(format!("malformed JSON: {error}")))?;
    if text(&event["object_kind"]) != "merge_request" {
        return Ok((StatusCode::OK, "ignored event").into_response());
    }
    let request = &event["object_attributes"];
    let project = event["project"]["id"].to_string();
    let repo = state
        .db
        .repo_for_hook(connection.id, "external_id", &project)
        .await?;
    let action = text(&request["action"]);
    let event = Event {
        number: request["iid"].as_i64().unwrap_or_default(),
        title: text(&request["title"]),
        // The event names who acted, which is the author only on `open`;
        // an empty author keeps the recorded one.
        author: if action == "open" {
            text(&event["user"]["username"])
        } else {
            ""
        },
        url: text(&request["url"]),
        state: match text(&request["state"]) {
            "opened" => "open",
            "merged" => "merged",
            _ => "closed",
        },
        head_sha: text(&request["last_commit"]["id"]),
        // `update` also fires for a changed title; `oldrev` marks new commits.
        review: matches!(action, "open" | "reopen")
            || (action == "update" && request["oldrev"].is_string()),
    };
    record(&state, repo, event).await
}
