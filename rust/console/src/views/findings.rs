//! Findings across the repositories a person can see.

use axum::extract::{Query, State};
use axum::response::Html;
use maud::html;
use serde::Deserialize;

use super::{Notice, badge, layout, link, severity, stat};
use crate::db::{FINDINGS_FROM, FINDINGS_PER_PAGE, FindingFilter, User, findings_where};
use crate::{AppError, AppState, time};

/// The filter as the address carries it. Every field is optional text, so a
/// hand-edited address falls back to the defaults instead of failing.
#[derive(Deserialize, Default)]
pub struct Params {
    days: Option<String>,
    repo: Option<String>,
    state: Option<String>,
    severity: Option<String>,
    page: Option<String>,
}

const PERIODS: &[(i64, &str)] = &[
    (7, "Last 7 days"),
    (30, "Last 30 days"),
    (90, "Last 90 days"),
    (0, "All time"),
];

fn number(value: &Option<String>) -> Option<i64> {
    value.as_deref().and_then(|text| text.parse().ok())
}

/// One of the known words, as a static string safe to put in SQL.
fn word(value: &Option<String>, known: &[&'static str]) -> Option<&'static str> {
    known
        .iter()
        .copied()
        .find(|known| Some(*known) == value.as_deref())
}

pub async fn page(
    State(state): State<AppState>,
    user: User,
    Query(params): Query<Params>,
) -> Result<Html<String>, AppError> {
    let db = &state.db;
    let scope = db.team_ids_for(&user).await?;
    let days = number(&params.days)
        .filter(|days| PERIODS.iter().any(|(known, _)| known == days))
        .unwrap_or(30);
    let page = number(&params.page).unwrap_or(0).max(0);
    let filter = FindingFilter {
        since: if days == 0 {
            0
        } else {
            time::now() - days * 86_400
        },
        repository: number(&params.repo),
        state: word(&params.state, &["open", "resolved"]),
        severity: word(&params.severity, &["high", "medium", "low"]),
    };
    let (findings, total) = db.findings(&scope, &filter, page).await?;
    let repos = db.repos(&scope).await?;

    // The figures follow the period and repository, not the other filters.
    let high = FindingFilter {
        state: None,
        severity: Some("high"),
        ..filter
    };
    let count = |filter: FindingFilter| {
        format!(
            "SELECT COUNT(*) AS n {FINDINGS_FROM} WHERE {}",
            findings_where(&scope, &filter)
        )
    };
    let high_total = db.count(&count(high)).await?;
    let high_resolved = db
        .count(&count(FindingFilter {
            state: Some("resolved"),
            ..high
        }))
        .await?;
    let reviewed = db
        .count(&format!(
            "SELECT COUNT(*) AS n FROM (SELECT DISTINCT f.repository_id, f.pr_number {FINDINGS_FROM} WHERE {}) pulls",
            findings_where(&scope, &FindingFilter { state: None, severity: None, ..filter })
        ))
        .await?;
    let percent = if high_total > 0 {
        format!("{}%", high_resolved * 100 / high_total)
    } else {
        "—".into()
    };
    let average = if reviewed > 0 {
        format!("{:.1}", high_total as f64 / reviewed as f64)
    } else {
        "—".into()
    };

    // The address of another page of the same filter.
    let address = |page: i64| {
        format!(
            "/findings?days={days}&repo={}&state={}&severity={}&page={page}",
            filter
                .repository
                .map(|id| id.to_string())
                .unwrap_or_default(),
            filter.state.unwrap_or_default(),
            filter.severity.unwrap_or_default(),
        )
    };
    let pages = (total + FINDINGS_PER_PAGE - 1) / FINDINGS_PER_PAGE;
    let option = |value: &'static str, label: &'static str, chosen: Option<&str>| {
        html! { option value=(value) selected[chosen == Some(value)] { (label) } }
    };

    let body = html! {
        div.stats {
            (stat(&high_total.to_string(), "High severity findings"))
            (stat(&percent, "High severity findings resolved"))
            (stat(&average, "High severity findings per pull request with findings"))
        }
        h2 { "Findings (" (total) ")" }
        form.filters method="get" action="/findings" {
            label {
                "Period"
                select name="days" {
                    @for (value, label) in PERIODS {
                        option value=(value) selected[*value == days] { (label) }
                    }
                }
            }
            label {
                "Repository"
                select name="repo" {
                    option value="" { "All repositories" }
                    @for repo in &repos {
                        option value=(repo.id) selected[filter.repository == Some(repo.id)] { (repo.full_name) }
                    }
                }
            }
            label {
                "State"
                select name="state" {
                    option value="" { "Any state" }
                    (option("open", "Open", filter.state))
                    (option("resolved", "Resolved", filter.state))
                }
            }
            label {
                "Severity"
                select name="severity" {
                    option value="" { "Any severity" }
                    (option("high", "High", filter.severity))
                    (option("medium", "Medium", filter.severity))
                    (option("low", "Low", filter.severity))
                }
            }
            button type="submit" { "Apply" }
        }
        @if findings.is_empty() {
            p.empty { "No findings match. Findings appear here after a pull request is reviewed." }
        } @else {
            table {
                thead {
                    tr {
                        th { "Finding" } th { "Pull request" } th { "Repository" } th { "State" }
                        th { "Severity" } th { "Category" } th { "Author" } th { "First seen" }
                    }
                }
                tbody {
                    @for finding in &findings {
                        tr {
                            td {
                                details {
                                    summary { (finding.title) }
                                    p { (finding.content) }
                                    p { (finding.file) ":" (finding.start_line) }
                                    @if !finding.resolution.is_empty() {
                                        p { "Resolved: " (finding.resolution) }
                                    }
                                }
                            }
                            td { a href=(link(&finding.pr_url)) rel="noreferrer" { "#" (finding.pr_number) } }
                            td { (finding.repo_name) }
                            td {
                                @if finding.state == "open" { (badge("warn", "Open")) }
                                @else { (badge("ok", "Resolved")) }
                            }
                            td { (severity(&finding.severity)) }
                            td { (finding.category) }
                            td { (finding.pr_author) }
                            td title=(time::format(finding.first_seen_at)) { (time::ago(finding.first_seen_at)) }
                        }
                    }
                }
            }
            @if pages > 1 {
                nav.pages {
                    @if page > 0 { a.button href=(address(page - 1)) { "Previous" } }
                    span.muted { "Page " (page + 1) " of " (pages) }
                    @if page + 1 < pages { a.button href=(address(page + 1)) { "Next" } }
                }
            }
        }
    };
    Ok(layout(
        &user,
        "/findings",
        "Findings",
        &Notice::default(),
        body,
    ))
}
