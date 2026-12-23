//! The pages. HTML is rendered on the server; htmx swaps the fragments that
//! change (a repository row, the list of running reviews, a run's log).

mod findings;
mod home;
mod integrations;
mod repos;
mod runs;
mod settings;
mod teams;
mod users;

use axum::Router;
use axum::http::header;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use maud::{DOCTYPE, Markup, html};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;

use crate::db::User;
use crate::{AppError, AppState};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(home::page))
        .route("/partials/activity", get(home::activity))
        .route("/repositories", get(repos::page))
        .route("/repositories/{id}/toggle", post(repos::toggle))
        .route("/pulls", get(repos::pulls))
        .route("/pulls/{id}/review", post(repos::review))
        .route("/findings", get(findings::page))
        .route("/runs", get(runs::page))
        .route("/runs/{id}", get(runs::detail))
        .route("/runs/{id}/log", get(runs::log))
        .route(
            "/integrations",
            get(integrations::page).post(integrations::add),
        )
        .route("/integrations/{id}/sync", post(integrations::sync))
        .route("/integrations/{id}/delete", post(integrations::delete))
        .route("/teams", get(teams::page).post(teams::create))
        .route("/teams/{id}/members", post(teams::add_member))
        .route("/teams/{id}/members/role", post(teams::set_role))
        .route("/teams/{id}/members/remove", post(teams::remove_member))
        .route("/teams/{id}/delete", post(teams::delete))
        .route("/users", get(users::page))
        .route("/users/admin/grant", post(users::grant_admin))
        .route("/users/admin/revoke", post(users::revoke_admin))
        .route("/users/teams", post(users::assign_team))
        .route("/users/teams/remove", post(users::remove_from_team))
        .route("/settings", get(settings::page).post(settings::save))
        .route("/settings/check", post(settings::check))
        .route("/assets/app.css", get(stylesheet))
        .route("/assets/htmx.min.js", get(htmx))
}

async fn stylesheet() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../../assets/app.css"),
    )
}

/// htmx 2.0.4, vendored so the console needs no outside network.
async fn htmx() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        include_str!("../../assets/htmx.min.js"),
    )
}

/// The result of an action, carried to the next page in its address.
#[derive(Deserialize, Default)]
pub struct Notice {
    pub notice: Option<String>,
    pub error: Option<String>,
}

/// Go to a page and show what the action did.
pub fn done(path: &str, message: &str) -> Response {
    go(path, "notice", message)
}

/// Go to a page and show why the action failed.
pub fn failed(path: &str, message: &str) -> Response {
    go(path, "error", message)
}

fn go(path: &str, key: &str, message: &str) -> Response {
    let message = utf8_percent_encode(message, NON_ALPHANUMERIC);
    Redirect::to(&format!("{path}?{key}={message}")).into_response()
}

/// Only members of the owning team, and administrators, may see or change
/// what belongs to a team.
pub async fn require_team(state: &AppState, user: &User, team: i64) -> Result<(), AppError> {
    if user.is_admin || state.db.member_role(team, &user.email).await?.is_some() {
        Ok(())
    } else {
        Err(AppError::Forbidden)
    }
}

/// Agent settings are global and the list of people spans every team, so
/// only administrators reach them. Each of those routes calls this; hiding
/// the links is not the guard.
pub fn require_admin(user: &User) -> Result<(), AppError> {
    if user.is_admin {
        Ok(())
    } else {
        Err(AppError::AdminOnly)
    }
}

const NAVIGATION: &[(&str, &str)] = &[
    ("/", "Home"),
    ("/repositories", "Repositories"),
    ("/pulls", "Pull requests"),
    ("/findings", "Findings"),
    ("/runs", "Review runs"),
    ("/integrations", "Integrations"),
    ("/teams", "Teams"),
];

/// The page frame: navigation, the signed-in account, and the content.
pub fn layout(
    user: &User,
    active: &str,
    title: &str,
    notice: &Notice,
    body: Markup,
) -> Html<String> {
    let page = html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) " · open-pr-agent" }
                link rel="stylesheet" href="/assets/app.css";
                script src="/assets/htmx.min.js" defer {}
            }
            body {
                aside.sidebar {
                    a.brand href="/" { "open-pr-agent" }
                    nav {
                        @for (href, label) in NAVIGATION {
                            a.active[*href == active] href=(href) { (label) }
                        }
                        @if user.is_admin {
                            div.nav-label { "Administration" }
                            a.active[active == "/users"] href="/users" { "Users" }
                            a.active[active == "/settings"] href="/settings" { "Agent settings" }
                        }
                    }
                    div.account {
                        div { (user.name) }
                        div.muted { (user.email) }
                        form method="post" action="/logout" {
                            button.link type="submit" { "Sign out" }
                        }
                    }
                }
                main {
                    h1 { (title) }
                    @if let Some(message) = &notice.notice {
                        p.notice { (message) }
                    }
                    @if let Some(message) = &notice.error {
                        p.alert { (message) }
                    }
                    (body)
                }
            }
        }
    };
    Html(page.into_string())
}

/// A colored label; `tone` is `ok`, `bad`, `warn`, `info` or `quiet`.
pub fn badge(tone: &str, label: &str) -> Markup {
    html! { span class={ "badge " (tone) } { (label) } }
}

pub fn run_status(status: &str) -> Markup {
    let (tone, label) = match status {
        "succeeded" => ("ok", "Succeeded"),
        "failed" => ("bad", "Failed"),
        "timed_out" => ("bad", "Timed out"),
        "running" => ("info", "Running"),
        "queued" => ("quiet", "Queued"),
        "skipped" => ("quiet", "Skipped"),
        _ => ("quiet", "Not reviewed"),
    };
    badge(tone, label)
}

pub fn severity(severity: &str) -> Markup {
    match severity {
        "high" => badge("bad", "High"),
        "medium" => badge("warn", "Medium"),
        "low" => badge("quiet", "Low"),
        _ => badge("quiet", "Unrated"),
    }
}

/// A number with its caption, for the rows of figures at the top of a page.
pub fn stat(value: &str, caption: &str) -> Markup {
    html! {
        div.stat {
            div.value { (value) }
            div.muted { (caption) }
        }
    }
}

/// An address safe to put in a link: hosts and reviews supply these, and
/// only a web address may become a link.
pub fn link(url: &str) -> &str {
    if url.starts_with("https://") || url.starts_with("http://") {
        url
    } else {
        "#"
    }
}
