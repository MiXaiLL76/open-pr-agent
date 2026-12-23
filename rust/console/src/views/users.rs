//! Everyone the console knows, for administrators: who signed in and when,
//! and the teams each person belongs to. From here an administrator makes
//! another person an administrator and puts people into teams.
//!
//! The emails in `CONSOLE_ADMIN_EMAILS` are administrators that the console
//! cannot take the rights from, so a mistake here never locks everyone out.

use axum::Form;
use axum::extract::{Query, State};
use axum::response::{Html, Response};
use maud::html;
use serde::Deserialize;

use super::teams::{MEMBER, NEEDS_OWNER, OWNER, is_last_owner, normalized_email};
use super::{Notice, badge, done, failed, layout, require_admin, stat};
use crate::db::{Person, User};
use crate::{AppError, AppState, time};

const WEEK: i64 = 7 * 86_400;
const BAD_EMAIL: &str = "Enter a full email address.";

#[derive(Deserialize)]
pub struct EmailForm {
    email: String,
}

#[derive(Deserialize)]
pub struct AssignForm {
    email: String,
    team: i64,
    role: String,
}

#[derive(Deserialize)]
pub struct RemoveForm {
    email: String,
    team: i64,
}

pub async fn page(
    State(state): State<AppState>,
    user: User,
    Query(notice): Query<Notice>,
) -> Result<Html<String>, AppError> {
    require_admin(&user)?;
    let now = time::now();
    let db = &state.db;
    let mut people = db.people(now).await?;
    let granted = db.granted_admins().await?;
    let teams = db.teams(&db.team_ids_for(&user).await?).await?;
    // An administrator is listed before their first sign-in, so the list
    // shows everyone who holds the rights.
    let named = state.config.admin_emails.iter();
    for email in named.chain(granted.iter().map(|(email, _)| email)) {
        if !people.iter().any(|person| &person.email == email) {
            people.push(Person {
                email: email.clone(),
                name: String::new(),
                first_login_at: 0,
                last_login_at: 0,
                signed_in: false,
                teams: Vec::new(),
            });
        }
    }
    let configured = |person: &Person| state.config.is_admin(&person.email);
    let granted_by = |person: &Person| {
        granted
            .iter()
            .find(|(email, _)| email == &person.email)
            .map(|(_, by)| by.as_str())
    };
    let known = people
        .iter()
        .filter(|person| person.first_login_at > 0)
        .count();
    let recent = people
        .iter()
        .filter(|person| person.last_login_at > 0 && person.last_login_at >= now - WEEK)
        .count();
    let admins = people
        .iter()
        .filter(|person| configured(person) || granted_by(person).is_some())
        .count();

    let body = html! {
        p.muted {
            "A person appears here at their first sign-in, or when a team adds their email. \
             The emails in " code { "CONSOLE_ADMIN_EMAILS" } " are always administrators; an administrator \
             can give the same rights to others here and take them back."
        }
        div.stats {
            (stat(&people.len().to_string(), "People"))
            (stat(&recent.to_string(), "Signed in, last 7 days"))
            (stat(&admins.to_string(), "Administrators"))
            (stat(&(people.len() - known).to_string(), "Not signed in yet"))
        }
        table {
            thead {
                tr {
                    th { "Person" } th { "Role" } th { "Teams" } th { "First sign-in" }
                    th { "Last sign-in" } th { "Session" }
                }
            }
            tbody {
                @for person in &people {
                    tr {
                        td {
                            @if person.name.is_empty() {
                                (person.email)
                            } @else {
                                strong { (person.name) }
                                div.muted { (person.email) }
                            }
                        }
                        td {
                            @if configured(person) {
                                (badge("info", "Administrator"))
                                div.muted { "from the configuration" }
                            } @else if let Some(by) = granted_by(person) {
                                (badge("info", "Administrator"))
                                div.muted { "made by " (by) }
                                form.inline method="post" action="/users/admin/revoke" {
                                    input type="hidden" name="email" value=(person.email);
                                    button.link type="submit" { "Revoke" }
                                }
                            } @else {
                                div.muted { "User" }
                                form.inline method="post" action="/users/admin/grant" {
                                    input type="hidden" name="email" value=(person.email);
                                    button.link type="submit" { "Make administrator" }
                                }
                            }
                        }
                        td {
                            @if person.teams.is_empty() { span.muted { "—" } }
                            @for membership in &person.teams {
                                div {
                                    (membership.team) " "
                                    @if membership.role == OWNER { span.muted { "owner " } }
                                    form.inline method="post" action="/users/teams/remove" {
                                        input type="hidden" name="email" value=(person.email);
                                        input type="hidden" name="team" value=(membership.team_id);
                                        button.link type="submit" { "Remove" }
                                    }
                                }
                            }
                        }
                        td { (time::format(person.first_login_at)) }
                        td title=(time::format(person.last_login_at)) { (time::ago(person.last_login_at)) }
                        td {
                            @if person.signed_in { (badge("ok", "Signed in")) }
                            @else if person.first_login_at == 0 { (badge("quiet", "Never signed in")) }
                            @else { span.muted { "Signed out" } }
                        }
                    }
                }
            }
        }
        h2 { "Put a person into a team" }
        @if teams.is_empty() {
            p.empty { "There is no team yet. " a href="/teams" { "Create a team" } " first." }
        } @else {
            p.muted {
                "The person needs no account yet: the team is theirs from the first sign-in with that email. \
                 For someone already in the team this changes the role."
            }
            form.row method="post" action="/users/teams" {
                label {
                    "Email"
                    input type="email" name="email" required list="known-people";
                }
                datalist id="known-people" {
                    @for person in &people { option value=(person.email) {} }
                }
                label {
                    "Team"
                    select name="team" required {
                        @for team in &teams { option value=(team.id) { (team.name) } }
                    }
                }
                label {
                    "Role in the team"
                    select name="role" {
                        option value=(MEMBER) { "Member" }
                        option value=(OWNER) { "Owner" }
                    }
                }
                button.primary type="submit" { "Put into the team" }
            }
        }
        h2 { "Make someone an administrator" }
        p.muted {
            "An administrator sees every team, this page and the agent settings. \
             Use this for a person who is not in the list above yet."
        }
        form.row method="post" action="/users/admin/grant" {
            label { "Email" input type="email" name="email" required; }
            button type="submit" { "Make administrator" }
        }
    };
    Ok(layout(&user, "/users", "Users", &notice, body))
}

pub async fn grant_admin(
    State(state): State<AppState>,
    user: User,
    Form(form): Form<EmailForm>,
) -> Result<Response, AppError> {
    require_admin(&user)?;
    let Some(email) = normalized_email(&form.email) else {
        return Ok(failed("/users", BAD_EMAIL));
    };
    if state.config.is_admin(&email) {
        return Ok(done(
            "/users",
            &format!("{email} is an administrator through the configuration already."),
        ));
    }
    state
        .db
        .grant_admin(&email, &user.email, time::now())
        .await?;
    eprintln!(
        "users:grant_admin {} made {email} an administrator",
        user.email
    );
    Ok(done("/users", &format!("{email} is an administrator now.")))
}

pub async fn revoke_admin(
    State(state): State<AppState>,
    user: User,
    Form(form): Form<EmailForm>,
) -> Result<Response, AppError> {
    require_admin(&user)?;
    let email = form.email.trim().to_ascii_lowercase();
    if state.config.is_admin(&email) {
        return Ok(failed(
            "/users",
            &format!(
                "{email} is an administrator through CONSOLE_ADMIN_EMAILS. Remove the email there and restart the console."
            ),
        ));
    }
    state.db.revoke_admin(&email).await?;
    eprintln!(
        "users:revoke_admin {} took the administrator rights from {email}",
        user.email
    );
    Ok(done(
        "/users",
        &format!("{email} is no longer an administrator."),
    ))
}

/// Put a person into a team with a role, or change the role they have.
pub async fn assign_team(
    State(state): State<AppState>,
    user: User,
    Form(form): Form<AssignForm>,
) -> Result<Response, AppError> {
    require_admin(&user)?;
    let Some(email) = normalized_email(&form.email) else {
        return Ok(failed("/users", BAD_EMAIL));
    };
    let role = match form.role.as_str() {
        OWNER => OWNER,
        MEMBER => MEMBER,
        _ => return Err(AppError::Invalid("The role is owner or member.".into())),
    };
    let db = &state.db;
    let Some(team) = db.teams(&[form.team]).await?.into_iter().next() else {
        return Err(AppError::NotFound);
    };
    match db.member_role(team.id, &email).await? {
        None => {
            db.add_member(team.id, &email, role, &user.email, time::now())
                .await?
        }
        Some(current) if current != role => {
            if role == MEMBER && is_last_owner(&state, team.id, &email).await? {
                return Ok(failed("/users", NEEDS_OWNER));
            }
            db.set_member_role(team.id, &email, role).await?;
        }
        Some(_) => {}
    }
    Ok(done(
        "/users",
        &format!("{email} is {role} of {}.", team.name),
    ))
}

pub async fn remove_from_team(
    State(state): State<AppState>,
    user: User,
    Form(form): Form<RemoveForm>,
) -> Result<Response, AppError> {
    require_admin(&user)?;
    if is_last_owner(&state, form.team, &form.email).await? {
        return Ok(failed("/users", NEEDS_OWNER));
    }
    state.db.remove_member(form.team, &form.email).await?;
    Ok(done(
        "/users",
        &format!("{} was removed from the team.", form.email),
    ))
}
