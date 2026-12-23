//! Sign-in through OpenID Connect (authorization code flow with PKCE) and
//! the session that follows it.
//!
//! The ID token is read without checking its signature: it comes straight
//! from the token endpoint over TLS, which OpenID Connect Core 3.1.3.7
//! accepts in place of signature validation for this flow. Its issuer,
//! audience, expiry and nonce are checked.

use std::collections::HashMap;

use axum::Router;
use axum::extract::{FromRequestParts, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;

use crate::config::{AuthMode, OidcConfig};
use crate::crypto::{pkce_challenge, random_token, sha256_hex};
use crate::db::User;
use crate::{AppError, AppState, time};

const SESSION_COOKIE: &str = "console_session";
const SESSION_SECONDS: i64 = 12 * 3600;
/// How long a started sign-in stays valid.
const LOGIN_SECONDS: i64 = 600;

/// The endpoints the identity provider publishes.
pub struct Provider {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
}

/// Who an ID token says signed in.
#[derive(Debug, PartialEq)]
pub struct Identity {
    pub subject: String,
    pub email: String,
    pub name: String,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/login", get(login_page))
        .route("/auth/start", get(start))
        .route("/auth/callback", get(callback))
        .route("/logout", post(logout))
}

/// Every page and action takes the signed-in user; without a session the
/// request goes to the sign-in page.
impl FromRequestParts<AppState> for User {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Response> {
        let failed = |error: sqlx::Error| AppError::from(error).into_response();
        if let AuthMode::Disabled { email } = &state.config.auth {
            return state
                .db
                .upsert_user(email, "Developer", "dev", true, time::now())
                .await
                .map_err(failed);
        }
        if let Some(token) = cookie(&parts.headers, SESSION_COOKIE) {
            let hash = sha256_hex(token.as_bytes());
            if let Some(mut user) = state
                .db
                .user_by_session(&hash, time::now())
                .await
                .map_err(failed)?
            {
                // The stored flag dates from the sign-in. The configuration
                // and the rights given in the console decide on every
                // request, so a person who loses them loses them at once,
                // not when their session ends.
                user.is_admin = state.config.is_admin(&user.email)
                    || state
                        .db
                        .is_granted_admin(&user.email)
                        .await
                        .map_err(failed)?;
                return Ok(user);
            }
        }
        // htmx follows a redirect inside the fragment it asked for, so it is
        // told to navigate the whole page instead.
        Err(if parts.headers.contains_key("hx-request") {
            (StatusCode::UNAUTHORIZED, [("HX-Redirect", "/login")]).into_response()
        } else {
            Redirect::to("/login").into_response()
        })
    }
}

/// Reject a state-changing request that another site sent with the
/// browser's cookies. Webhooks carry their own secret instead.
pub async fn same_origin(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let safe = matches!(*request.method(), Method::GET | Method::HEAD);
    let own = &state.config.public_url;
    if safe || request.uri().path().starts_with("/hooks/") || from_console(request.headers(), own) {
        return next.run(request).await;
    }
    let message = format!(
        "This request did not come from the console at {own}. \
         If that is the address you opened, set CONSOLE_PUBLIC_URL to it."
    );
    (StatusCode::FORBIDDEN, message).into_response()
}

/// Whether the browser says the request was made by a console page.
fn from_console(headers: &HeaderMap, own: &str) -> bool {
    let sender = |name: header::HeaderName| headers.get(name).and_then(|value| value.to_str().ok());
    sender(header::ORIGIN)
        .or_else(|| sender(header::REFERER))
        .is_some_and(|origin| {
            origin == own
                || origin
                    .strip_prefix(own)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
}

fn browser_cookie(state: &AppState, name: &str, token: &str, max_age: i64) -> String {
    let secure = if state.config.secure_cookies() {
        "; Secure"
    } else {
        ""
    };
    format!("{name}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}")
}

fn encode(value: &str) -> String {
    utf8_percent_encode(value, NON_ALPHANUMERIC).to_string()
}

fn login_cookie_name(state: &AppState) -> &'static str {
    if state.config.secure_cookies() {
        "__Host-console_login"
    } else {
        "console_login"
    }
}

fn login_key(login: &str, browser: &str) -> String {
    sha256_hex(format!("{login}:{browser}").as_bytes())
}

/// The sign-in page, with the reason a previous attempt failed.
fn sign_in_page(error: Option<&str>) -> Response {
    let page = maud::html! {
        (maud::DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { "Sign in · open-pr-agent" }
                link rel="stylesheet" href="/assets/app.css";
            }
            body.centered {
                main.card.narrow {
                    h1 { "open-pr-agent console" }
                    p.muted { "Sign in with your organization account." }
                    @if let Some(error) = error {
                        p.alert { (error) }
                    }
                    a.button.primary href="/auth/start" { "Sign in with SSO" }
                }
            }
        }
    };
    axum::response::Html(page.into_string()).into_response()
}

async fn login_page(State(state): State<AppState>) -> Response {
    match state.config.auth {
        AuthMode::Disabled { .. } => Redirect::to("/").into_response(),
        AuthMode::Oidc(_) => sign_in_page(None),
    }
}

/// Read the provider's endpoints once; a failed read is tried again at the
/// next sign-in, so the console starts while the provider is down.
async fn provider<'a>(state: &'a AppState, oidc: &OidcConfig) -> Result<&'a Provider, String> {
    state
        .provider
        .get_or_try_init(|| async {
            let url = format!("{}/.well-known/openid-configuration", oidc.issuer);
            let unreachable = |error: reqwest::Error| {
                format!("Cannot read the identity provider configuration at {url}: {error}. Check OIDC_ISSUER_URL.")
            };
            let document: Value = state
                .http
                .get(&url)
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(unreachable)?
                .json()
                .await
                .map_err(unreachable)?;
            let field = |name: &str| {
                document[name]
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("The identity provider configuration at {url} has no {name}."))
            };
            let issuer = field("issuer")?;
            if issuer.trim_end_matches('/') != oidc.issuer {
                return Err(format!(
                    "The identity provider calls itself {issuer}, not {}. Set OIDC_ISSUER_URL to the issuer it reports.",
                    oidc.issuer
                ));
            }
            let token_endpoint = field("token_endpoint")?;
            // The ID token is trusted because of this channel.
            if !token_endpoint.starts_with("https://") && !oidc.issuer.starts_with("http://") {
                return Err(format!("The token endpoint {token_endpoint} does not use https."));
            }
            Ok(Provider {
                issuer,
                authorization_endpoint: field("authorization_endpoint")?,
                token_endpoint,
            })
        })
        .await
}

fn redirect_uri(state: &AppState) -> String {
    format!("{}/auth/callback", state.config.public_url)
}

async fn start(State(state): State<AppState>) -> Result<Response, AppError> {
    let AuthMode::Oidc(oidc) = &state.config.auth else {
        return Ok(Redirect::to("/").into_response());
    };
    let provider = match provider(&state, oidc).await {
        Ok(provider) => provider,
        Err(error) => {
            eprintln!("auth:start {error}");
            return Ok(sign_in_page(Some(&error)));
        }
    };
    let (login, nonce, verifier) = (random_token(24), random_token(24), random_token(48));
    let browser = random_token(32);
    state.db.purge_expired(time::now()).await?;
    state
        .db
        .save_login_state(&login_key(&login, &browser), &nonce, &verifier, time::now())
        .await?;
    let separator = if provider.authorization_endpoint.contains('?') {
        '&'
    } else {
        '?'
    };
    let url = format!(
        "{}{separator}response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&nonce={}\
         &code_challenge={}&code_challenge_method=S256",
        provider.authorization_endpoint,
        encode(&oidc.client_id),
        encode(&redirect_uri(&state)),
        encode(&oidc.scopes),
        encode(&login),
        encode(&nonce),
        encode(&pkce_challenge(&verifier)),
    );
    let cookie = browser_cookie(&state, login_cookie_name(&state), &browser, LOGIN_SECONDS);
    Ok(([(header::SET_COOKIE, cookie)], Redirect::to(&url)).into_response())
}

async fn callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, AppError> {
    let AuthMode::Oidc(oidc) = &state.config.auth else {
        return Ok(Redirect::to("/").into_response());
    };
    let login_cookie = login_cookie_name(&state);
    match sign_in(&state, oidc, &query, cookie(&headers, login_cookie)).await? {
        Ok(user) => {
            let token = random_token(32);
            let now = time::now();
            state
                .db
                .create_session(
                    &sha256_hex(token.as_bytes()),
                    user.id,
                    now + SESSION_SECONDS,
                    now,
                )
                .await?;
            let cookie = browser_cookie(&state, SESSION_COOKIE, &token, SESSION_SECONDS);
            let expired = browser_cookie(&state, login_cookie, "", 0);
            Ok((
                [(header::SET_COOKIE, cookie), (header::SET_COOKIE, expired)],
                Redirect::to("/"),
            )
                .into_response())
        }
        Err(error) => {
            eprintln!("auth:callback {error}");
            Ok(sign_in_page(Some(&error)))
        }
    }
}

/// Finish a sign-in. The outer error is a storage failure; the inner one is
/// a reason to show on the sign-in page.
async fn sign_in(
    state: &AppState,
    oidc: &OidcConfig,
    query: &HashMap<String, String>,
    browser: Option<&str>,
) -> Result<Result<User, String>, AppError> {
    if let Some(error) = query.get("error") {
        let detail = query.get("error_description").unwrap_or(error);
        return Ok(Err(format!(
            "The identity provider refused the sign-in: {detail}"
        )));
    }
    let (Some(code), Some(login)) = (query.get("code"), query.get("state")) else {
        return Ok(Err(
            "The sign-in response is incomplete. Start again.".into()
        ));
    };
    let Some(browser) = browser.filter(|value| !value.is_empty()) else {
        return Ok(Err("Start sign-in again in this browser.".into()));
    };
    let Some((nonce, verifier)) = state
        .db
        .take_login_state(&login_key(login, browser), time::now() - LOGIN_SECONDS)
        .await?
    else {
        return Ok(Err(
            "This sign-in attempt expired or was already used. Start again.".into(),
        ));
    };
    let identity = match exchange(state, oidc, code, &verifier, &nonce).await {
        Ok(identity) => identity,
        Err(error) => return Ok(Err(error)),
    };
    let is_admin = state.config.admin_emails.contains(&identity.email);
    let user = state
        .db
        .upsert_user(
            &identity.email,
            &identity.name,
            &identity.subject,
            is_admin,
            time::now(),
        )
        .await?;
    Ok(Ok(user))
}

/// Trade the authorization code for an ID token and read who signed in.
async fn exchange(
    state: &AppState,
    oidc: &OidcConfig,
    code: &str,
    verifier: &str,
    nonce: &str,
) -> Result<Identity, String> {
    let provider = provider(state, oidc).await?;
    let redirect = redirect_uri(state);
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect.as_str()),
        ("client_id", oidc.client_id.as_str()),
        ("client_secret", oidc.client_secret.as_str()),
        ("code_verifier", verifier),
    ];
    let response = state
        .http
        .post(&provider.token_endpoint)
        .form(&form)
        .send()
        .await
        .map_err(|error| format!("Cannot reach the token endpoint: {error}"))?;
    let status = response.status();
    let body: Value = response
        .json()
        .await
        .map_err(|error| format!("The token endpoint answered {status} without JSON: {error}"))?;
    if !status.is_success() {
        let reason = body["error_description"]
            .as_str()
            .or(body["error"].as_str())
            .unwrap_or("no reason given");
        return Err(format!(
            "The token endpoint refused the sign-in ({status}): {reason}. Check OIDC_CLIENT_ID and \
             OIDC_CLIENT_SECRET, and register {redirect} as a redirect URI."
        ));
    }
    let token = body["id_token"]
        .as_str()
        .ok_or("The token endpoint returned no id_token. Keep `openid` in OIDC_SCOPES.")?;
    let claims = decode_claims(token)?;
    validate_claims(
        &claims,
        &provider.issuer,
        &oidc.client_id,
        nonce,
        time::now(),
    )
}

/// The payload of a JWT, without checking its signature.
fn decode_claims(token: &str) -> Result<Value, String> {
    let malformed = "The identity provider returned a malformed ID token.";
    let payload = token.split('.').nth(1).ok_or(malformed)?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .map_err(|_| malformed)?;
    serde_json::from_slice(&bytes).map_err(|_| malformed.into())
}

/// Check that an ID token was issued by the provider, for this console, for
/// this sign-in attempt, and is still valid.
fn validate_claims(
    claims: &Value,
    issuer: &str,
    client_id: &str,
    nonce: &str,
    now: i64,
) -> Result<Identity, String> {
    let text = |name: &str| claims[name].as_str().unwrap_or_default();
    if text("iss").trim_end_matches('/') != issuer.trim_end_matches('/') {
        return Err("The ID token names a different issuer than OIDC_ISSUER_URL.".into());
    }
    let for_console = match &claims["aud"] {
        Value::String(audience) => audience == client_id,
        Value::Array(audiences) => audiences.iter().any(|audience| audience == client_id),
        _ => false,
    };
    if !for_console {
        return Err("The ID token was issued for a different client than OIDC_CLIENT_ID.".into());
    }
    if claims["exp"].as_i64().is_none_or(|expires| expires <= now) {
        return Err("The ID token has expired. Check the clock of the console host.".into());
    }
    if nonce.is_empty() || text("nonce") != nonce {
        return Err("The ID token does not belong to this sign-in attempt. Start again.".into());
    }
    let email = text("email").trim().to_ascii_lowercase();
    if text("sub").is_empty() || !email.contains('@') {
        return Err("The ID token carries no email. Add the `email` scope to OIDC_SCOPES and release the email claim for this client.".into());
    }
    // Team membership is granted by email, so an unverified one is refused.
    if claims["email_verified"].as_bool() != Some(true) {
        return Err("The identity provider did not confirm a verified email. Configure it to send email_verified: true.".into());
    }
    let name = ["name", "preferred_username"]
        .iter()
        .map(|claim| text(claim))
        .find(|value| !value.is_empty())
        .unwrap_or(&email)
        .to_string();
    Ok(Identity {
        subject: text("sub").to_string(),
        email,
        name,
    })
}

async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, AppError> {
    if let Some(token) = cookie(&headers, SESSION_COOKIE) {
        state
            .db
            .delete_session(&sha256_hex(token.as_bytes()))
            .await?;
    }
    let cleared = browser_cookie(&state, SESSION_COOKIE, "", 0);
    Ok(([(header::SET_COOKIE, cleared)], Redirect::to("/login")).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn claims() -> Value {
        json!({
            "iss": "https://idp.example.com/",
            "aud": ["console", "other"],
            "exp": 2000,
            "nonce": "n-1",
            "sub": "user-7",
            "email": "Ann@Example.com",
            "email_verified": true,
            "name": "Ann",
        })
    }

    fn check(claims: &Value) -> Result<Identity, String> {
        validate_claims(claims, "https://idp.example.com", "console", "n-1", 1000)
    }

    #[test]
    fn a_valid_id_token_names_the_person() {
        let identity = check(&claims()).unwrap();
        assert_eq!(identity.email, "ann@example.com");
        assert_eq!(identity.name, "Ann");
        assert_eq!(identity.subject, "user-7");
    }

    #[test]
    fn a_token_for_someone_else_is_refused() {
        let altered = |field: &str, value: Value| {
            let mut claims = claims();
            claims[field] = value;
            check(&claims).err().unwrap_or_default()
        };
        assert!(altered("iss", json!("https://evil.example.com")).contains("issuer"));
        assert!(altered("aud", json!("other")).contains("different client"));
        assert!(altered("exp", json!(1000)).contains("expired"));
        assert!(altered("nonce", json!("n-2")).contains("sign-in attempt"));
        assert!(altered("email", json!("")).contains("email"));
        assert!(altered("email_verified", json!(false)).contains("verified email"));
        assert!(altered("email_verified", json!("true")).contains("verified email"));
        let mut missing = claims();
        missing.as_object_mut().unwrap().remove("email_verified");
        assert!(check(&missing).is_err());
    }

    #[test]
    fn claims_are_read_from_the_token_payload() {
        let payload = URL_SAFE_NO_PAD.encode(claims().to_string());
        let decoded = decode_claims(&format!("header.{payload}.signature")).unwrap();
        assert_eq!(decoded["sub"], "user-7");
        assert!(decode_claims("not-a-token").is_err());
    }

    #[test]
    fn the_session_cookie_is_found_among_others() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "theme=dark; console_session=abc; x=1".parse().unwrap(),
        );
        assert_eq!(cookie(&headers, SESSION_COOKIE), Some("abc"));
        assert_eq!(cookie(&headers, "missing"), None);
    }
}
