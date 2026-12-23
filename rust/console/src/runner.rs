//! Review runs. The console starts the `pr_agent` binary as a child process
//! per pull request and gives it that connection's token and the agent
//! settings in its environment, so two connections never share a token and
//! a crashed review cannot take the console down.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::db::{Db, DbResult, OpenFinding, PullUpdate, Repo, RunResult};
use crate::{AppError, AppState, hosts, time};

/// The most log text kept for one run; the oldest part goes first.
const MAX_LOG_BYTES: usize = 256 * 1024;

/// Console secrets and host settings the child must not inherit: the agent
/// reads untrusted code, and each run gets its own host token below.
const SCRUBBED: &[&str] = &[
    "CONSOLE_SECRET_KEY",
    "OIDC_CLIENT_SECRET",
    "DATABASE_URL",
    "GITHUB__USER_TOKEN",
    "GITHUB__BASE_URL",
    "GITLAB__USER_TOKEN",
    "GITLAB__URL",
    "GITLAB_PERSONAL_ACCESS_TOKEN",
];

/// A repository id and a pull request number.
type PullKey = (i64, i64);

pub struct Runner {
    /// Reviews running at once.
    slots: Semaphore,
    enqueue_lock: tokio::sync::Mutex<()>,
    /// One review of a pull request at a time: two would read the same
    /// published state and overwrite each other's summary.
    pulls: Mutex<HashMap<PullKey, Arc<tokio::sync::Mutex<()>>>>,
}

impl Runner {
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            slots: Semaphore::new(max_concurrent),
            enqueue_lock: tokio::sync::Mutex::default(),
            pulls: Mutex::default(),
        }
    }

    fn pull_lock(&self, repository: i64, number: i64) -> Arc<tokio::sync::Mutex<()>> {
        self.pulls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry((repository, number))
            .or_default()
            .clone()
    }
}

/// What the settings page stores for the engine. Empty values leave the
/// process environment in charge (`PR_AGENT_LLM_*` or `OPENCODE_CONFIG`).
#[derive(Default)]
pub struct AgentSettings {
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub extra_instructions: String,
}

impl AgentSettings {
    pub async fn load(state: &AppState) -> Result<Self, AppError> {
        // One read, so the address, the model and the key come from the
        // same save.
        let mut stored = state.db.settings().await?;
        let mut take = |key: &str| stored.remove(key).unwrap_or_default();
        let sealed = take("llm_api_key");
        Ok(Self {
            base_url: take("llm_base_url"),
            model: take("llm_model"),
            api_key: state.vault.open(&sealed).map_err(AppError::Internal)?,
            extra_instructions: take("extra_instructions"),
        })
    }

    /// The engine variables these settings turn into.
    pub fn env(&self) -> Vec<(&'static str, String)> {
        let mut env = Vec::new();
        // The engine takes the three together or not at all.
        if !self.base_url.is_empty() && !self.model.is_empty() && !self.api_key.is_empty() {
            env.push(("PR_AGENT_LLM_BASE_URL", self.base_url.clone()));
            env.push(("PR_AGENT_MODEL", self.model.clone()));
            env.push(("PR_AGENT_LLM_API_KEY", self.api_key.clone()));
        }
        if !self.extra_instructions.trim().is_empty() {
            // Settings from the environment parse as TOML; a JSON string is
            // a TOML string, so the text arrives verbatim.
            let quoted = Value::String(self.extra_instructions.trim().to_string()).to_string();
            env.push(("PR_REVIEWER__EXTRA_INSTRUCTIONS", quoted));
        }
        env
    }
}

/// The host variables for one connection.
pub fn host_env(
    kind: &str,
    web_url: &str,
    api_url: &str,
    token: &str,
) -> Vec<(&'static str, String)> {
    if kind == hosts::GITLAB {
        vec![
            ("GITLAB__URL", web_url.to_string()),
            ("GITLAB__USER_TOKEN", token.to_string()),
        ]
    } else {
        vec![
            ("GITHUB__BASE_URL", api_url.to_string()),
            ("GITHUB__USER_TOKEN", token.to_string()),
        ]
    }
}

/// The agent command with the console's own secrets removed.
fn agent_command(binary: &str) -> Command {
    let mut command = Command::new(binary);
    for name in SCRUBBED {
        command.env_remove(name);
    }
    command.stdin(Stdio::null()).kill_on_drop(true);
    command
}

/// Output of a running child, shared between its readers and the run.
#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<String>>);

impl LogBuffer {
    fn push(&self, line: &str) {
        let mut log = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        log.push_str(line);
        log.push('\n');
        if log.len() > MAX_LOG_BYTES {
            let mut cut = log.len() - MAX_LOG_BYTES * 3 / 4;
            while !log.is_char_boundary(cut) {
                cut += 1;
            }
            log.replace_range(..cut, "[earlier output dropped]\n");
        }
    }

    fn text(&self) -> String {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// Read a pipe to its end. Bytes that are not UTF-8 are replaced: stopping
/// at them would leave the pipe full and the child blocked.
async fn drain(pipe: impl AsyncRead + Unpin, log: LogBuffer) {
    let mut reader = BufReader::new(pipe);
    let mut line = Vec::new();
    while matches!(reader.read_until(b'\n', &mut line).await, Ok(read) if read > 0) {
        log.push(strip_ansi(String::from_utf8_lossy(&line).trim_end()).as_str());
        line.clear();
    }
}

/// Remove terminal color sequences (`ESC [ ... letter`).
fn strip_ansi(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(character) = chars.next() {
        if character != '\u{1b}' {
            plain.push(character);
            continue;
        }
        if chars.next() == Some('[') {
            for code in chars.by_ref() {
                if code.is_ascii_alphabetic() {
                    break;
                }
            }
        }
    }
    plain
}

/// Replace secrets a tool might have echoed into its output.
fn redact(log: &str, secrets: &[&str]) -> String {
    secrets
        .iter()
        .filter(|secret| secret.len() >= 6)
        .fold(log.to_string(), |log, secret| log.replace(secret, "***"))
}

/// Check the engine and the configured model with `pr_agent doctor`.
pub async fn doctor(state: &AppState) -> Result<(bool, String), AppError> {
    let agent = AgentSettings::load(state).await?;
    let mut command = agent_command(&state.config.agent_binary);
    command.arg("doctor").envs(agent.env());
    let output = match tokio::time::timeout(Duration::from_secs(180), command.output()).await {
        Err(_) => return Ok((false, "The check did not finish in 3 minutes.".into())),
        Ok(Err(error)) => {
            let binary = &state.config.agent_binary;
            return Ok((
                false,
                format!(
                    "Cannot start `{binary}`: {error}. Set CONSOLE_PR_AGENT_BINARY to the pr_agent binary."
                ),
            ));
        }
        Ok(Ok(output)) => output,
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = redact(&strip_ansi(&text), &[&agent.api_key]);
    Ok((output.status.success(), text))
}

pub struct ReviewRequest {
    pub repo: Repo,
    pub pr_number: i64,
    pub pr_url: String,
    /// `webhook` or `manual`.
    pub origin: &'static str,
    pub requested_by: String,
}

struct Outcome {
    status: &'static str,
    exit_code: i64,
    log: String,
    tokens: (i64, i64),
}

/// Queue a review and return its run id. An event for a pull request that
/// already waits in the queue joins that run.
pub async fn enqueue(state: &AppState, request: ReviewRequest) -> Result<i64, AppError> {
    let (repository, number) = (request.repo.id, request.pr_number);
    let _enqueue = state.runner.enqueue_lock.lock().await;
    let queued = if request.origin == "manual" {
        state
            .db
            .promote_queued_run(repository, number, &request.requested_by)
            .await?
    } else {
        state.db.queued_run(repository, number).await?
    };
    if let Some(run) = queued {
        return Ok(run);
    }
    let run = state
        .db
        .insert_run(
            repository,
            number,
            &request.pr_url,
            request.origin,
            &request.requested_by,
            time::now(),
        )
        .await?;
    let state = state.clone();
    tokio::spawn(async move {
        let lock = state.runner.pull_lock(repository, number);
        let _pull = lock.lock().await;
        let _slot = state.runner.slots.acquire().await;
        let outcome = review(&state, run, &request)
            .await
            .unwrap_or_else(|error| Outcome {
                status: "failed",
                exit_code: -1,
                log: error,
                tokens: (0, 0),
            });
        let result = RunResult {
            status: outcome.status,
            exit_code: outcome.exit_code,
            log: &outcome.log,
            tokens_in: outcome.tokens.0,
            tokens_out: outcome.tokens.1,
        };
        if let Err(error) = state.db.finish_run(run, &result, time::now()).await {
            eprintln!("runner:finish cannot record run {run}: {error}");
        }
    });
    Ok(run)
}

/// Stop a timed-out review with the engine it started: the child leads its
/// own process group, so one signal reaches both.
async fn stop(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .status()
            .await;
    }
    let _ = child.kill().await;
}

async fn review(state: &AppState, run: i64, request: &ReviewRequest) -> Result<Outcome, String> {
    let db = &state.db;
    let storage = |error: sqlx::Error| format!("The console database failed: {error}");
    let origin = db.start_run(run, time::now()).await.map_err(storage)?;
    let repo = db
        .repo(request.repo.id)
        .await
        .map_err(storage)?
        .ok_or("The repository was removed.")?;
    if !repo.enabled {
        return Ok(Outcome {
            status: "skipped",
            exit_code: 0,
            log: "Reviews were turned off for this repository.".into(),
            tokens: (0, 0),
        });
    }
    let connection = db
        .connection(repo.connection_id)
        .await
        .map_err(storage)?
        .ok_or("The connection of this repository was removed.")?;
    let token = state.vault.open(&connection.token_enc)?;
    let agent = AgentSettings::load(state)
        .await
        .map_err(|error| error.to_string())?;

    let dir = tempfile::tempdir()
        .map_err(|error| format!("Cannot create a working directory: {error}"))?;
    let artifact = dir.path().join("review.json");
    let binary = &state.config.agent_binary;
    let mut command = agent_command(binary);
    command
        .arg("--pr_url")
        .arg(&request.pr_url)
        .arg("--json-output")
        .arg(&artifact)
        .arg("review")
        .current_dir(dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .envs(host_env(
            &connection.kind,
            &connection.web_url,
            &connection.api_url,
            &token,
        ))
        .envs(agent.env())
        // The console asks for a result file on every run. With this the
        // agent still skips a head it has reviewed, so a webhook delivered
        // twice costs no second review, and says so in the file.
        .env("PR_REVIEWER__SKIP_WITH_JSON_OUTPUT", "true");
    // Only a person's request reviews an already reviewed head again. Set
    // for webhooks too: a value inherited from the console's environment
    // would make every redelivered event a paid review.
    let recheck = if origin == "manual" { "true" } else { "false" };
    command.env("PR_REVIEWER__RECHECK_PUBLISHED_HEAD", recheck);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|error| {
        format!(
            "Cannot start `{binary}`: {error}. Set CONSOLE_PR_AGENT_BINARY to the pr_agent binary."
        )
    })?;

    let log = LogBuffer::default();
    let readers = [
        tokio::spawn(drain(
            child.stdout.take().expect("stdout is piped"),
            log.clone(),
        )),
        tokio::spawn(drain(
            child.stderr.take().expect("stderr is piped"),
            log.clone(),
        )),
    ];
    let secrets = [token.as_str(), agent.api_key.as_str()];
    let deadline = tokio::time::sleep(state.config.run_timeout);
    tokio::pin!(deadline);
    let mut progress = tokio::time::interval(Duration::from_secs(3));
    let exit = loop {
        tokio::select! {
            status = child.wait() => break status.ok(),
            _ = &mut deadline => {
                stop(&mut child).await;
                break None;
            }
            // The run page shows the log while the review is going.
            _ = progress.tick() => {
                let _ = db.save_run_log(run, &redact(&log.text(), &secrets)).await;
            }
        }
    };
    for reader in readers {
        let _ = reader.await;
    }
    let mut text = redact(&log.text(), &secrets);
    let Some(exit) = exit else {
        text.push_str(&format!(
            "\nStopped after {} seconds. Raise CONSOLE_RUN_TIMEOUT_SECONDS if reviews need longer.",
            state.config.run_timeout.as_secs()
        ));
        return Ok(Outcome {
            status: "timed_out",
            exit_code: -1,
            log: text,
            tokens: (0, 0),
        });
    };
    let exit_code = i64::from(exit.code().unwrap_or(-1));
    if exit_code != 0 {
        return Ok(Outcome {
            status: "failed",
            exit_code,
            log: text,
            tokens: (0, 0),
        });
    }
    // A clean exit always leaves a result file: the review, or a note that
    // there was nothing to review. Without one the findings here would
    // silently fall behind what the pull request shows, so it is a failure.
    let lost = |mut log: String, problem: String| Outcome {
        status: "failed",
        exit_code,
        log: {
            log.push_str(&format!(
                "\n{problem} The findings in the console were not updated; start the review again. \
                 If it repeats, check that the console can write to its temporary directory and that \
                 CONSOLE_PR_AGENT_BINARY is the pr_agent shipped with this console."
            ));
            log
        },
        tokens: (0, 0),
    };
    let json = match std::fs::read_to_string(&artifact) {
        Ok(json) => json,
        Err(error) => {
            let problem = format!("The review ended without a readable result file: {error}.");
            return Ok(lost(text, problem));
        }
    };
    let artifact: Value = match serde_json::from_str(&json) {
        Ok(artifact) => artifact,
        Err(error) => {
            let problem = format!("The review's result file is not JSON: {error}.");
            return Ok(lost(text, problem));
        }
    };
    if artifact["skipped"].is_string() {
        return Ok(Outcome {
            status: "skipped",
            exit_code,
            log: text,
            tokens: (0, 0),
        });
    }
    let tokens = apply_artifact(
        db,
        request.repo.id,
        request.pr_number,
        &request.pr_url,
        &artifact,
        time::now(),
    )
    .await
    .map_err(storage)?;
    Ok(Outcome {
        status: "succeeded",
        exit_code,
        log: text,
        tokens,
    })
}

/// `high`, `medium` or `low`; anything else is unrated.
fn severity(value: &Value) -> &'static str {
    match value
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "high" | "critical" => "high",
        "medium" | "moderate" => "medium",
        "low" | "minor" => "low",
        _ => "",
    }
}

const CATEGORIES: &[&str] = &[
    "correctness",
    "security",
    "reliability",
    "performance",
    "maintainability",
    "observability",
    "documentation",
    "testability",
];

fn category(value: &Value) -> &'static str {
    let given = value
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match CATEGORIES.iter().find(|known| **known == given) {
        Some(known) => known,
        None if given.is_empty() => "",
        None => "other",
    }
}

/// Record what a finished review reported: the findings that are open after
/// it and the ones it closed. Returns the token usage.
///
/// The pull request itself is only recorded when the console has never heard
/// of it. Its state and head come from the host: a webhook may have closed
/// it or moved its head while the review ran, and the review's older view
/// must not undo that.
pub async fn apply_artifact(
    db: &Db,
    repository: i64,
    pr_number: i64,
    pr_url: &str,
    artifact: &Value,
    now: i64,
) -> DbResult<(i64, i64)> {
    let field = |value: &Value, limit: usize| -> String {
        value
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(limit)
            .collect()
    };
    let pull = &artifact["pull_request"];
    let author = field(&pull["author"], 200);
    if pull.is_object() {
        let title = field(&pull["title"], 500);
        let url = field(&pull["html_url"], 2000);
        let head_sha = field(&pull["head_sha"], 64);
        let update = PullUpdate {
            repository,
            number: pr_number,
            title: &title,
            author: &author,
            url: if url.is_empty() { pr_url } else { &url },
            state: "open",
            head_sha: &head_sha,
        };
        db.insert_pull_if_missing(&update, now).await?;
    }
    let state = &artifact["finding_state"];
    for finding in state["open"].as_array().into_iter().flatten() {
        let key = field(&finding["id"], 40);
        if key.is_empty() {
            continue;
        }
        let title = field(&finding["issue_header"], 300);
        let content = field(&finding["issue_content"], 4000);
        let file = field(&finding["relevant_file"], 1000);
        let open = OpenFinding {
            repository,
            pr_number,
            key: &key,
            title: &title,
            content: &content,
            file: &file,
            start_line: finding["start_line"].as_i64().unwrap_or(0),
            end_line: finding["end_line"].as_i64().unwrap_or(0),
            severity: severity(&finding["severity"]),
            category: category(&finding["category"]),
            pr_author: &author,
        };
        db.upsert_open_finding(&open, now).await?;
    }
    for resolved in state["resolved"].as_array().into_iter().flatten() {
        let key = field(&resolved["id"], 40);
        let reason = field(&resolved["reason"], 1000);
        db.resolve_finding(repository, pr_number, &key, &reason, now)
            .await?;
    }
    let usage = &artifact["usage"];
    Ok((
        usage["prompt_tokens"].as_i64().unwrap_or(0),
        usage["completion_tokens"].as_i64().unwrap_or(0),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn output_is_plain_and_free_of_secrets() {
        assert_eq!(strip_ansi("\u{1b}[32mINFO\u{1b}[0m ready"), "INFO ready");
        let secrets = ["glpat-123456", "sk-abcdef", "ab"];
        let log = redact("token glpat-123456 and key sk-abcdef; short ab", &secrets);
        assert_eq!(log, "token *** and key ***; short ab");
    }

    #[test]
    fn a_long_log_keeps_its_end() {
        let log = LogBuffer::default();
        for index in 0..40_000 {
            log.push(&format!("line {index} é"));
        }
        let text = log.text();
        assert!(text.len() <= MAX_LOG_BYTES + 64);
        assert!(text.starts_with("[earlier output dropped]"));
        assert!(text.ends_with("line 39999 é\n"));
    }

    #[test]
    fn the_model_is_configured_only_when_complete() {
        let mut agent = AgentSettings {
            base_url: "https://llm.example.com/v1".into(),
            model: "gpt-oss".into(),
            ..Default::default()
        };
        assert!(agent.env().is_empty());
        agent.api_key = "sk-abcdef".into();
        agent.extra_instructions = "Say \"why\".\nBe brief.".into();
        let env = agent.env();
        assert_eq!(env.len(), 4);
        let (name, instructions) = &env[3];
        assert_eq!(*name, "PR_REVIEWER__EXTRA_INSTRUCTIONS");
        assert_eq!(instructions, r#""Say \"why\".\nBe brief.""#);
    }

    #[test]
    fn each_host_gets_its_own_variables() {
        let gitlab = host_env(
            "gitlab",
            "https://gl.example.com",
            "https://gl.example.com/api/v4",
            "t",
        );
        assert_eq!(
            gitlab[0],
            ("GITLAB__URL", "https://gl.example.com".to_string())
        );
        let github = host_env(
            "github",
            "https://github.com",
            "https://api.github.com",
            "t",
        );
        assert_eq!(
            github[0],
            ("GITHUB__BASE_URL", "https://api.github.com".to_string())
        );
    }

    #[test]
    fn severity_and_category_are_normalized() {
        assert_eq!(severity(&json!(" High ")), "high");
        assert_eq!(severity(&json!("blocker")), "");
        assert_eq!(severity(&Value::Null), "");
        assert_eq!(category(&json!("Security")), "security");
        assert_eq!(category(&json!("style")), "other");
        assert_eq!(category(&Value::Null), "");
    }
}
