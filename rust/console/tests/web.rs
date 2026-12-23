//! The console end to end, self-contained: an in-process stub stands in for
//! the GitLab API and a shell script for the `pr_agent` binary.

#![cfg(unix)]

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use console::config::Config;
use console::{AppState, crypto};
use serde_json::{Value, json};
use tower::ServiceExt;

const PUBLIC_URL: &str = "https://console.example.com";
const TOKEN: &str = "glpat-test-token";

/// What the stub GitLab remembers: the webhook the console registered.
type Hook = Arc<Mutex<Option<Value>>>;

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get("private-token")
        .is_some_and(|token| token == TOKEN)
}

/// Answer a GitLab API call, or refuse a wrong token.
fn reply(headers: &HeaderMap, body: Value) -> (StatusCode, Json<Value>) {
    if authorized(headers) {
        (StatusCode::OK, Json(body))
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"message": "401 Unauthorized"})),
        )
    }
}

/// Start the stub GitLab on an ephemeral port; returns its address.
async fn gitlab_stub(hook: Hook) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let web = base.clone();
    let app = Router::new()
        .route("/api/v4/user", get(|headers: HeaderMap| async move {
            reply(&headers, json!({"username": "review-bot"}))
        }))
        .route("/api/v4/projects", get({
            let web = web.clone();
            move |headers: HeaderMap| async move {
                let project = json!({"id": 42, "path_with_namespace": "group/app", "web_url": format!("{web}/group/app")});
                reply(&headers, json!([project]))
            }
        }))
        .route(
            "/api/v4/projects/42/hooks",
            get(|headers: HeaderMap| async move { reply(&headers, json!([])) }).post(
                |State(hook): State<Hook>, headers: HeaderMap, Json(body): Json<Value>| async move {
                    *hook.lock().unwrap() = Some(body);
                    reply(&headers, json!({"id": 7}))
                },
            ),
        )
        .route("/api/v4/projects/42/merge_requests", get({
            let web = web.clone();
            move |headers: HeaderMap| async move {
                let request = json!({
                    "iid": 5,
                    "title": "Add cache",
                    "author": {"username": "ann"},
                    "web_url": format!("{web}/group/app/-/merge_requests/5"),
                    "sha": "abc",
                });
                reply(&headers, json!([request]))
            }
        }))
        .with_state(hook);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// A stand-in for `pr_agent`: it prints the token it was given (the console
/// must hide it) and writes the artifact a review produces.
fn agent_stub(dir: &std::path::Path) -> String {
    let path = dir.join("pr_agent");
    let script = r#"#!/bin/sh
echo "reviewing $2 with $GITLAB__USER_TOKEN on $GITLAB__URL"
echo "console secret: [${CONSOLE_SECRET_KEY:-unset}]"
echo "engine: [${PR_AGENT_MODEL:-unset}] [${PR_AGENT_LLM_BASE_URL:-unset}] [${PR_AGENT_LLM_API_KEY:-unset}]"
echo "instructions: [${PR_REVIEWER__EXTRA_INSTRUCTIONS:-unset}]"
echo "flags: recheck=[${PR_REVIEWER__RECHECK_PUBLISHED_HEAD:-unset}] skip=[${PR_REVIEWER__SKIP_WITH_JSON_OUTPUT:-unset}]"
here=$(dirname "$0")
if [ -f "$here/hold-review" ]; then
  touch "$here/review-started"
  while [ -f "$here/hold-review" ]; do sleep 0.02; done
fi
if [ -f "$here/lose-result" ]; then
  exit 0
fi
if [ -f "$here/nothing-to-review" ]; then
  echo '{"skipped": "head_already_reviewed"}' > "$4"
  exit 0
fi
cat > "$4" <<JSON
{"review": {},
 "usage": {"prompt_tokens": 120, "completion_tokens": 30},
 "pull_request": {"number": 5, "title": "Add cache", "author": "ann", "html_url": "$2", "head_sha": "abc"},
 "finding_state": {"head": "abc",
   "open": [{"id": "F1", "relevant_file": "src/cache.rs", "issue_header": "Cache is never invalidated",
             "issue_content": "Stale entries are served forever.", "start_line": 10, "end_line": 12,
             "severity": "high", "category": "correctness"}],
   "resolved": []}}
JSON
"#;
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

/// A console over a fresh SQLite file, with the given extra settings.
async fn console(dir: &std::path::Path, extra: &[(&str, &str)]) -> AppState {
    let mut vars: HashMap<String, String> = HashMap::from([
        ("CONSOLE_PUBLIC_URL".into(), PUBLIC_URL.into()),
        (
            "CONSOLE_SECRET_KEY".into(),
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
        ),
        (
            "DATABASE_URL".into(),
            format!("sqlite://{}?mode=rwc", dir.join("console.db").display()),
        ),
        ("CONSOLE_PR_AGENT_BINARY".into(), agent_stub(dir)),
    ]);
    for (name, value) in extra {
        vars.insert(name.to_string(), value.to_string());
    }
    let config = Config::from_lookup(|name| vars.get(name).cloned()).expect("configuration");
    AppState::new(config).await.expect("console state")
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

/// Send one request to the console. A body makes it a form POST from the
/// console's own pages unless the headers say otherwise.
async fn send(state: &AppState, uri: &str, body: Option<&str>, headers: &[(&str, &str)]) -> Reply {
    let mut request = Request::builder().uri(uri);
    if body.is_some() {
        request = request
            .method("POST")
            .header("content-type", "application/x-www-form-urlencoded");
        if !headers.iter().any(|(name, _)| *name == "origin") {
            request = request.header("origin", PUBLIC_URL);
        }
    }
    for (name, value) in headers {
        if !value.is_empty() {
            request = request.header(*name, *value);
        }
    }
    let request = request
        .body(Body::from(body.unwrap_or_default().to_string()))
        .unwrap();
    let response = console::router(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

fn location(reply: &Reply) -> &str {
    reply
        .headers
        .get("location")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

async fn finished_run(state: &AppState, id: i64) -> console::db::Run {
    for _ in 0..400 {
        if let Some(run) = state.db.run(id).await.unwrap()
            && !matches!(run.status.as_str(), "queued" | "running")
        {
            return run;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("run {id} did not finish");
}

#[tokio::test]
async fn oidc_callback_requires_the_browser_that_started_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let state = console(
        dir.path(),
        &[
            ("OIDC_ISSUER_URL", "https://idp.example.com"),
            ("OIDC_CLIENT_ID", "console"),
            ("OIDC_CLIENT_SECRET", "test-secret"),
            ("CONSOLE_ADMIN_EMAILS", "admin@example.com"),
        ],
    )
    .await;
    let key = crypto::sha256_hex(b"login:original-browser");
    state
        .db
        .save_login_state(&key, "nonce", "verifier", console::time::now())
        .await
        .unwrap();
    let callback = "/auth/callback?code=code&state=login";
    let missing = send(&state, callback, None, &[]).await;
    assert!(missing.body.contains("Start sign-in again in this browser"));
    let other = send(
        &state,
        callback,
        None,
        &[("cookie", "__Host-console_login=other-browser")],
    )
    .await;
    assert!(other.body.contains("expired or was already used"));
    assert!(!other.headers.contains_key("set-cookie"));
    assert!(
        state
            .db
            .take_login_state(&key, console::time::now() - 600)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn a_webhook_runs_a_review_and_records_its_findings() {
    let dir = tempfile::tempdir().unwrap();
    let hook: Hook = Arc::default();
    let gitlab = gitlab_stub(hook.clone()).await;
    let state = console(dir.path(), &[("CONSOLE_DEV_NO_AUTH", "true")]).await;

    let home = send(&state, "/", None, &[]).await;
    assert_eq!(home.status, StatusCode::OK);
    assert!(home.body.contains("Create a team"));
    assert_eq!(
        send(&state, "/teams", Some("name=Core"), &[]).await.status,
        StatusCode::SEE_OTHER
    );

    // A token the host refuses is reported and not stored.
    let form = |token: &str| format!("team=1&kind=gitlab&name=GitLab&url={gitlab}&token={token}");
    let refused = send(&state, "/integrations", Some(&form("wrong")), &[]).await;
    assert!(
        location(&refused).starts_with("/integrations?error="),
        "{}",
        location(&refused)
    );
    assert!(location(&refused).contains("401"));
    let added = send(&state, "/integrations", Some(&form(TOKEN)), &[]).await;
    assert!(
        location(&added).starts_with("/repositories?notice="),
        "{}",
        location(&added)
    );

    // Turning reviews on registers the webhook with a secret of its own.
    let row = send(&state, "/repositories/1/toggle", Some(""), &[]).await;
    assert_eq!(row.status, StatusCode::OK);
    assert!(row.body.contains("Healthy"), "{}", row.body);
    let registered = hook
        .lock()
        .unwrap()
        .clone()
        .expect("the webhook was registered");
    assert_eq!(registered["url"], format!("{PUBLIC_URL}/hooks/gitlab/1"));
    assert_eq!(registered["merge_requests_events"], true);
    let secret = registered["token"].as_str().unwrap().to_string();
    // The pull request that was open before the webhook existed is listed.
    assert!(
        send(&state, "/pulls", None, &[])
            .await
            .body
            .contains("Add cache")
    );

    let event = json!({
        "object_kind": "merge_request",
        "project": {"id": 42},
        "user": {"username": "ann"},
        "object_attributes": {
            "iid": 5, "action": "update", "oldrev": "000", "state": "opened", "title": "Add cache",
            "url": format!("{gitlab}/group/app/-/merge_requests/5"), "last_commit": {"id": "abc"},
        },
    })
    .to_string();
    let forged = [("x-gitlab-token", "guess"), ("origin", "")];
    let forged = send(&state, "/hooks/gitlab/1", Some(&event), &forged).await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
    let genuine = [("x-gitlab-token", secret.as_str()), ("origin", "")];
    let accepted = send(&state, "/hooks/gitlab/1", Some(&event), &genuine).await;
    assert_eq!(accepted.body, "review queued");

    let run = finished_run(&state, 1).await;
    assert_eq!(run.status, "succeeded", "{}", run.log);
    assert_eq!((run.tokens_in, run.tokens_out), (120, 30));
    // The agent printed its token; the stored log does not have it.
    assert!(
        run.log.contains("reviewing") && run.log.contains("***"),
        "{}",
        run.log
    );
    assert!(!run.log.contains(TOKEN));

    let high = send(&state, "/findings?severity=high", None, &[]).await;
    assert!(
        high.body.contains("Cache is never invalidated"),
        "{}",
        high.body
    );
    let low = send(&state, "/findings?severity=low", None, &[]).await;
    assert!(low.body.contains("No findings match"));
    assert!(
        send(&state, "/runs/1", None, &[])
            .await
            .body
            .contains("Succeeded")
    );
    assert!(
        send(&state, "/", None, &[])
            .await
            .body
            .contains("Findings raised")
    );

    // A person asks for another review of the same pull request.
    let manual = send(&state, "/pulls/1/review", Some(""), &[]).await;
    assert_eq!(location(&manual), "/runs/2");
    let again = finished_run(&state, 2).await;
    assert_eq!(again.origin, "manual");
    // Only a person's request reviews a published head again; every run lets
    // the agent skip one it has reviewed.
    assert!(
        run.log.contains("flags: recheck=[false] skip=[true]"),
        "{}",
        run.log
    );
    assert!(
        again.log.contains("flags: recheck=[true] skip=[true]"),
        "{}",
        again.log
    );

    // The host delivers the same event again: the agent reports a skip, and
    // the run is neither a review nor a failure.
    std::fs::write(dir.path().join("nothing-to-review"), "").unwrap();
    let repeated = send(&state, "/hooks/gitlab/1", Some(&event), &genuine).await;
    assert_eq!(repeated.body, "review queued");
    let skipped = finished_run(&state, 3).await;
    assert_eq!(skipped.status, "skipped", "{}", skipped.log);
    assert!(
        send(&state, "/runs/3", None, &[])
            .await
            .body
            .contains("Skipped")
    );
    std::fs::remove_file(dir.path().join("nothing-to-review")).unwrap();

    // A run that exits cleanly without its result is not a success.
    std::fs::write(dir.path().join("lose-result"), "").unwrap();
    let lost = send(&state, "/pulls/1/review", Some(""), &[]).await;
    assert_eq!(location(&lost), "/runs/4");
    let lost = finished_run(&state, 4).await;
    assert_eq!(lost.status, "failed", "{}", lost.log);
    assert!(
        lost.log.contains("without a readable result file"),
        "{}",
        lost.log
    );
    std::fs::remove_file(dir.path().join("lose-result")).unwrap();
    // Neither run changed the findings.
    let still = send(&state, "/findings?severity=high", None, &[]).await;
    assert!(still.body.contains("Cache is never invalidated"));

    // Another site cannot act with the visitor's session.
    let foreign = [("origin", "https://evil.example.com")];
    let foreign = send(&state, "/teams", Some("name=X"), &foreign).await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);

    // Keep one review running so the next webhook stays queued.
    let hold = dir.path().join("hold-review");
    std::fs::write(&hold, "").unwrap();
    assert_eq!(
        location(&send(&state, "/pulls/1/review", Some(""), &[]).await),
        "/runs/5"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.path().join("review-started").exists() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    send(&state, "/hooks/gitlab/1", Some(&event), &genuine).await;
    let promoted = send(&state, "/pulls/1/review", Some(""), &[]).await;
    assert_eq!(location(&promoted), "/runs/6");
    std::fs::remove_file(&hold).unwrap();
    let promoted = finished_run(&state, 6).await;
    assert_eq!(promoted.origin, "manual");
    assert!(promoted.log.contains("flags: recheck=[true] skip=[true]"));

    // Disable the repository before its queued review can start.
    std::fs::remove_file(dir.path().join("review-started")).unwrap();
    std::fs::write(&hold, "").unwrap();
    assert_eq!(
        location(&send(&state, "/pulls/1/review", Some(""), &[]).await),
        "/runs/7"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.path().join("review-started").exists() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    send(&state, "/hooks/gitlab/1", Some(&event), &genuine).await;
    let disabled = send(&state, "/repositories/1/toggle", Some(""), &[]).await;
    std::fs::remove_file(&hold).unwrap();
    assert_eq!(disabled.status, StatusCode::OK);
    let stopped = finished_run(&state, 8).await;
    assert_eq!(stopped.status, "skipped");
    assert_eq!(stopped.log, "Reviews were turned off for this repository.");
}

/// Sign a person in by writing a session, and return the cookie header.
async fn session(state: &AppState, email: &str, admin: bool) -> String {
    let user = state
        .db
        .upsert_user(email, email, "sub", admin, 1)
        .await
        .unwrap();
    let token = crypto::random_token(32);
    let hash = crypto::sha256_hex(token.as_bytes());
    state
        .db
        .create_session(&hash, user.id, i64::MAX, 1)
        .await
        .unwrap();
    format!("console_session={token}")
}

#[tokio::test]
async fn people_see_only_what_their_teams_own() {
    let dir = tempfile::tempdir().unwrap();
    let oidc = [
        ("OIDC_ISSUER_URL", "https://idp.example.com"),
        ("OIDC_CLIENT_ID", "console"),
        ("OIDC_CLIENT_SECRET", "secret"),
        ("CONSOLE_ADMIN_EMAILS", "root@example.com"),
    ];
    let state = console(dir.path(), &oidc).await;

    // Without a session every page leads to the sign-in.
    let anonymous = send(&state, "/findings", None, &[]).await;
    assert_eq!(
        (anonymous.status, location(&anonymous)),
        (StatusCode::SEE_OTHER, "/login")
    );
    let fragment = send(
        &state,
        "/partials/activity",
        None,
        &[("hx-request", "true")],
    )
    .await;
    assert_eq!(fragment.status, StatusCode::UNAUTHORIZED);
    assert_eq!(fragment.headers["hx-redirect"], "/login");
    assert!(
        send(&state, "/login", None, &[])
            .await
            .body
            .contains("Sign in with SSO")
    );

    let ann = session(&state, "ann@example.com", false).await;
    let bob = session(&state, "bob@example.com", false).await;
    let root = session(&state, "root@example.com", true).await;
    let get = |uri: &'static str, cookie: &str| {
        let (state, cookie) = (state.clone(), cookie.to_string());
        async move { send(&state, uri, None, &[("cookie", cookie.as_str())]).await }
    };
    let post = |uri: &'static str, body: &'static str, cookie: &str| {
        let (state, cookie) = (state.clone(), cookie.to_string());
        async move { send(&state, uri, Some(body), &[("cookie", cookie.as_str())]).await }
    };

    assert_eq!(
        post("/teams", "name=Payments", &ann).await.status,
        StatusCode::SEE_OTHER
    );
    let connection = console::db::NewConnection {
        team_id: 1,
        kind: "gitlab",
        name: "GitLab",
        web_url: "https://gitlab.example.com",
        api_url: "https://gitlab.example.com/api/v4",
        token_enc: "",
        hook_secret_enc: "",
        account: "bot",
        created_by: "ann@example.com",
    };
    let connection = state.db.insert_connection(&connection, 1).await.unwrap();
    let web = "https://gitlab.example.com/group/app";
    state
        .db
        .upsert_repo(connection, "42", "group/app", web, 1)
        .await
        .unwrap();
    let pull = "https://gitlab.example.com/group/app/-/merge_requests/5";
    state
        .db
        .insert_run(1, 5, pull, "webhook", "", 1)
        .await
        .unwrap();

    assert_eq!(get("/runs/1", &ann).await.status, StatusCode::OK);
    assert_eq!(get("/runs/1", &bob).await.status, StatusCode::FORBIDDEN);
    assert_eq!(get("/runs/1", &root).await.status, StatusCode::OK);
    assert!(!get("/repositories", &bob).await.body.contains("group/app"));
    // Agent settings are for administrators.
    assert_eq!(get("/settings", &ann).await.status, StatusCode::FORBIDDEN);
    assert_eq!(get("/settings", &root).await.status, StatusCode::OK);

    // Ann adds Bob by email, and Bob sees the team's work.
    let invite = post("/teams/1/members", "email=Bob%40Example.com", &ann).await;
    assert_eq!(invite.status, StatusCode::SEE_OTHER);
    assert_eq!(get("/runs/1", &bob).await.status, StatusCode::OK);
    assert!(get("/repositories", &bob).await.body.contains("group/app"));
    // A member cannot remove the owner.
    let removal = post("/teams/1/members/remove", "email=ann%40example.com", &bob).await;
    assert_eq!(removal.status, StatusCode::FORBIDDEN);
    assert_eq!(get("/runs/1", &ann).await.status, StatusCode::OK);
}

#[tokio::test]
async fn agent_settings_are_global_and_for_administrators() {
    let dir = tempfile::tempdir().unwrap();
    let oidc = [
        ("OIDC_ISSUER_URL", "https://idp.example.com"),
        ("OIDC_CLIENT_ID", "console"),
        ("OIDC_CLIENT_SECRET", "secret"),
        ("CONSOLE_ADMIN_EMAILS", "root@example.com"),
    ];
    let state = console(dir.path(), &oidc).await;
    let ann = session(&state, "ann@example.com", false).await;
    let root = session(&state, "root@example.com", true).await;
    let get = |uri: &'static str, cookie: &str| {
        let (state, cookie) = (state.clone(), cookie.to_string());
        async move { send(&state, uri, None, &[("cookie", cookie.as_str())]).await }
    };
    let post = |uri: &'static str, body: &'static str, cookie: &str| {
        let (state, cookie) = (state.clone(), cookie.to_string());
        async move { send(&state, uri, Some(body), &[("cookie", cookie.as_str())]).await }
    };

    // Only an administrator is shown the way to the page.
    assert!(!get("/teams", &ann).await.body.contains("/settings"));
    assert!(!get("/teams", &ann).await.body.contains("/users"));
    assert!(
        get("/teams", &root)
            .await
            .body
            .contains(r#"href="/settings""#)
    );

    // Each route of the page refuses everyone else, and nothing is stored.
    let form = "base_url=https%3A%2F%2Fllm.example.com%2Fv1%2F&model=gpt-test&api_key=sk-test-key-1\
                &extra_instructions=Flag+missing+tests.";
    let refused = get("/settings", &ann).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert!(refused.body.contains("CONSOLE_ADMIN_EMAILS"));
    assert_eq!(
        post("/settings", form, &ann).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post("/settings/check", "", &ann).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(state.db.setting("llm_model").await.unwrap(), "");
    // A flag stored at an earlier sign-in does not outlive the list.
    let former = session(&state, "former@example.com", true).await;
    assert_eq!(
        get("/settings", &former).await.status,
        StatusCode::FORBIDDEN
    );
    assert!(!get("/teams", &former).await.body.contains("/settings"));

    let saved = post("/settings", form, &root).await;
    assert!(
        location(&saved).starts_with("/settings?notice="),
        "{}",
        location(&saved)
    );
    let page = get("/settings", &root).await.body;
    assert!(page.contains("gpt-test") && page.contains("Flag missing tests."));
    assert!(!page.contains("sk-test-key-1"));

    // A review that someone else starts in their own team runs with them.
    assert_eq!(
        post("/teams", "name=Payments", &ann).await.status,
        StatusCode::SEE_OTHER
    );
    let connection = console::db::NewConnection {
        team_id: 1,
        kind: "gitlab",
        name: "GitLab",
        web_url: "https://gitlab.example.com",
        api_url: "https://gitlab.example.com/api/v4",
        token_enc: "",
        hook_secret_enc: "",
        account: "bot",
        created_by: "ann@example.com",
    };
    let connection = state.db.insert_connection(&connection, 1).await.unwrap();
    let web = "https://gitlab.example.com/group/app";
    state
        .db
        .upsert_repo(connection, "42", "group/app", web, 1)
        .await
        .unwrap();
    state
        .db
        .set_repo_state(1, true, "", "healthy", "")
        .await
        .unwrap();
    let pull = console::db::PullUpdate {
        repository: 1,
        number: 5,
        title: "Add cache",
        author: "ann",
        url: "https://gitlab.example.com/group/app/-/merge_requests/5",
        state: "open",
        head_sha: "abc",
    };
    state.db.upsert_pull(&pull, 1).await.unwrap();

    let started = post("/pulls/1/review", "", &ann).await;
    assert_eq!(location(&started), "/runs/1");
    let run = finished_run(&state, 1).await;
    assert_eq!(run.status, "succeeded", "{}", run.log);
    assert_eq!(run.requested_by, "ann@example.com");
    // The stored key reaches the engine and stays out of the log.
    assert!(
        run.log
            .contains("engine: [gpt-test] [https://llm.example.com/v1] [***]"),
        "{}",
        run.log
    );
    assert!(
        run.log.contains(r#"instructions: ["Flag missing tests."]"#),
        "{}",
        run.log
    );

    // The list of people is for administrators as well.
    assert_eq!(get("/users", &ann).await.status, StatusCode::FORBIDDEN);
    let users = get("/users", &root).await;
    assert_eq!(users.status, StatusCode::OK);
    for expected in [
        "ann@example.com",
        "root@example.com",
        "former@example.com",
        "Payments",
        "Administrator",
        "Signed in",
    ] {
        assert!(users.body.contains(expected), "{expected}: {}", users.body);
    }
}

#[tokio::test]
async fn administrators_give_rights_and_owners_manage_their_team() {
    let dir = tempfile::tempdir().unwrap();
    let oidc = [
        ("OIDC_ISSUER_URL", "https://idp.example.com"),
        ("OIDC_CLIENT_ID", "console"),
        ("OIDC_CLIENT_SECRET", "secret"),
        ("CONSOLE_ADMIN_EMAILS", "root@example.com"),
    ];
    let state = console(dir.path(), &oidc).await;
    let ann = session(&state, "ann@example.com", false).await;
    let root = session(&state, "root@example.com", true).await;
    let get = |uri: &'static str, cookie: &str| {
        let (state, cookie) = (state.clone(), cookie.to_string());
        async move { send(&state, uri, None, &[("cookie", cookie.as_str())]).await }
    };
    let post = |uri: &'static str, body: &'static str, cookie: &str| {
        let (state, cookie) = (state.clone(), cookie.to_string());
        async move { send(&state, uri, Some(body), &[("cookie", cookie.as_str())]).await }
    };
    let role = |email: &'static str| {
        let state = state.clone();
        async move { state.db.member_role(1, email).await.unwrap() }
    };
    assert_eq!(
        post("/teams", "name=Payments", &ann).await.status,
        StatusCode::SEE_OTHER
    );

    // Only an administrator gives the rights or puts people into teams here.
    for (uri, body) in [
        ("/users/admin/grant", "email=ann%40example.com"),
        ("/users/admin/revoke", "email=root%40example.com"),
        ("/users/teams", "email=bob%40example.com&team=1&role=owner"),
        ("/users/teams/remove", "email=ann%40example.com&team=1"),
    ] {
        assert_eq!(
            post(uri, body, &ann).await.status,
            StatusCode::FORBIDDEN,
            "{uri}"
        );
    }

    // An administrator makes Ann one, and it applies to her open session.
    let granted = post("/users/admin/grant", "email=Ann%40Example.com", &root).await;
    assert!(
        location(&granted).starts_with("/users?notice="),
        "{}",
        location(&granted)
    );
    let users = get("/users", &ann).await;
    assert_eq!(users.status, StatusCode::OK);
    assert!(users.body.contains("made by root@example.com"));
    assert_eq!(get("/settings", &ann).await.status, StatusCode::OK);
    // The configuration's administrators keep the rights whatever happens here.
    let kept = post("/users/admin/revoke", "email=root%40example.com", &ann).await;
    assert!(
        location(&kept).starts_with("/users?error="),
        "{}",
        location(&kept)
    );
    assert_eq!(get("/users", &root).await.status, StatusCode::OK);
    // Taking the rights back applies at once as well.
    post("/users/admin/revoke", "email=ann%40example.com", &root).await;
    assert_eq!(get("/users", &ann).await.status, StatusCode::FORBIDDEN);

    // A person is put into a team before they ever sign in.
    let assigned = post(
        "/users/teams",
        "email=Bob%40Example.com&team=1&role=member",
        &root,
    )
    .await;
    assert!(
        location(&assigned).starts_with("/users?notice="),
        "{}",
        location(&assigned)
    );
    assert_eq!(role("bob@example.com").await.as_deref(), Some("member"));
    let bob = session(&state, "bob@example.com", false).await;
    assert!(get("/teams", &bob).await.body.contains("Payments"));
    assert_eq!(
        post(
            "/users/teams",
            "email=x%40example.com&team=99&role=member",
            &root
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );

    // The only owner keeps the role and the place.
    for (uri, body) in [
        ("/users/teams/remove", "email=ann%40example.com&team=1"),
        ("/users/teams", "email=ann%40example.com&team=1&role=member"),
    ] {
        let refused = post(uri, body, &root).await;
        assert!(
            location(&refused).starts_with("/users?error="),
            "{uri}: {}",
            location(&refused)
        );
    }
    let refused = post(
        "/teams/1/members/role",
        "email=ann%40example.com&role=member",
        &ann,
    )
    .await;
    assert!(location(&refused).starts_with("/teams?error="));
    assert_eq!(role("ann@example.com").await.as_deref(), Some("owner"));

    // A member cannot hand out roles; the owner makes Bob an owner too.
    let denied = post(
        "/teams/1/members/role",
        "email=bob%40example.com&role=owner",
        &bob,
    )
    .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    post(
        "/teams/1/members/role",
        "email=bob%40example.com&role=owner",
        &ann,
    )
    .await;
    assert_eq!(role("bob@example.com").await.as_deref(), Some("owner"));
    // With two owners, one of them can step down or be removed.
    post(
        "/teams/1/members/role",
        "email=ann%40example.com&role=member",
        &bob,
    )
    .await;
    assert_eq!(role("ann@example.com").await.as_deref(), Some("member"));
    post(
        "/users/teams/remove",
        "email=ann%40example.com&team=1",
        &root,
    )
    .await;
    assert_eq!(role("ann@example.com").await, None);
    // Putting her back as an owner through the Users page works for a member too.
    post(
        "/users/teams",
        "email=ann%40example.com&team=1&role=member",
        &root,
    )
    .await;
    post(
        "/users/teams",
        "email=ann%40example.com&team=1&role=owner",
        &root,
    )
    .await;
    assert_eq!(role("ann@example.com").await.as_deref(), Some("owner"));
}
