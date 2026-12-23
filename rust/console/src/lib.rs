//! The open-pr-agent web console: teams, git host connections, review runs,
//! findings and agent settings behind OIDC sign-in.

pub mod auth;
pub mod config;
pub mod crypto;
pub mod db;
pub mod hooks;
pub mod hosts;
pub mod runner;
pub mod time;
pub mod views;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<config::Config>,
    pub db: db::Db,
    pub vault: crypto::Vault,
    pub http: reqwest::Client,
    pub runner: Arc<runner::Runner>,
    /// The identity provider's endpoints, read at the first sign-in.
    pub provider: Arc<tokio::sync::OnceCell<auth::Provider>>,
}

impl AppState {
    pub async fn new(config: config::Config) -> Result<Self, String> {
        let db = db::Db::connect(&config.database_url).await?;
        db.fail_interrupted_runs(time::now())
            .await
            .map_err(|error| format!("cannot read the database: {error}"))?;
        let http = reqwest::Client::builder()
            .user_agent("open-pr-agent-console")
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|error| format!("cannot set up the HTTP client: {error}"))?;
        Ok(Self {
            vault: crypto::Vault::new(&config.secret_key),
            runner: Arc::new(runner::Runner::new(config.max_concurrent_reviews)),
            config: Arc::new(config),
            db,
            http,
            provider: Arc::default(),
        })
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .merge(auth::routes())
        .merge(hooks::routes())
        .merge(views::routes())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::same_origin,
        ))
        .with_state(state)
}

/// Why a request failed, as the person sees it.
#[derive(Debug)]
pub enum AppError {
    NotFound,
    /// Signed in, but not a member of the team that owns the thing.
    Forbidden,
    /// Signed in, but not a console administrator.
    AdminOnly,
    /// The request cannot be done as asked; the text says what to change.
    Invalid(String),
    Internal(String),
}

impl std::fmt::Display for AppError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => formatter.write_str("Not found."),
            Self::Forbidden => {
                formatter.write_str("This belongs to a team you are not a member of.")
            }
            Self::AdminOnly => formatter.write_str(
                "This page is for console administrators. An operator adds administrators in CONSOLE_ADMIN_EMAILS.",
            ),
            Self::Invalid(message) | Self::Internal(message) => formatter.write_str(message),
        }
    }
}

impl From<sqlx::Error> for AppError {
    fn from(error: sqlx::Error) -> Self {
        Self::Internal(format!("The console database failed: {error}"))
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = match &self {
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Forbidden | Self::AdminOnly => StatusCode::FORBIDDEN,
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::Internal(message) => {
                eprintln!("console:request {message}");
                let hidden = "Internal error; the console log has the details.";
                return (StatusCode::INTERNAL_SERVER_ERROR, hidden).into_response();
            }
        };
        (status, self.to_string()).into_response()
    }
}
