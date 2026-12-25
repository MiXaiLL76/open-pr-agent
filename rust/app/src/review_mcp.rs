//! Receive a validated review from OpenCode over a local stdio MCP connection.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rmcp::{
    ServiceExt, handler::server::common::schema_for_input, handler::server::wrapper::Parameters,
    schemars, tool, tool_router, transport::stdio,
};
use serde_json::Value;

use crate::output_models::PrReview;

pub const MODE: &str = "--internal-review-mcp";

#[derive(Clone)]
struct ReviewResultServer {
    destination: PathBuf,
    worktree: Option<PathBuf>,
    budget: Option<(SystemTime, Duration)>,
}

#[tool_router(server_handler)]
impl ReviewResultServer {
    #[tool(description = "Check the review time budget and follow the current deadline reminder")]
    fn check_time(&self) -> String {
        let Some((started, budget)) = self.budget else {
            return "Review time budget is unavailable.".into();
        };
        review_time_message(started.elapsed().unwrap_or_default(), budget)
    }

    #[tool(description = "Show up to 20 commits from the local checkout, optionally for a file")]
    fn git_log(&self, Parameters(input): Parameters<HistoryInput>) -> Result<String, String> {
        let path = input.path.as_deref().map(repository_path).transpose()?;
        let mut args = vec!["log", "-20", "--no-show-signature", "--format=%h %as %s"];
        if let Some(path) = path {
            args.extend(["--", path]);
        }
        self.read_git(&args, false)
    }

    #[tool(description = "Show Git blame for up to 100 lines of a tracked file")]
    fn git_blame(&self, Parameters(input): Parameters<BlameInput>) -> Result<String, String> {
        let path = repository_path(&input.path)?;
        if input.start == 0 || input.end < input.start || input.end - input.start >= 100 {
            return Err("Supply a valid 1-based line range of at most 100 lines".into());
        }
        let range = format!("{},{}", input.start, input.end);
        self.read_git(&["blame", "-L", &range, "HEAD", "--", path], false)
    }

    #[tool(description = "Search tracked files in the checked-out commit for a literal string")]
    fn search_repository(
        &self,
        Parameters(input): Parameters<SearchInput>,
    ) -> Result<String, String> {
        if input.query.is_empty()
            || input.query.len() > 1024
            || input.query.contains(['\n', '\r', '\0'])
        {
            return Err("Supply a single-line literal search term of 1–1024 bytes".into());
        }
        self.read_git(
            &["grep", "-I", "-n", "-F", "-e", &input.query, "HEAD", "--"],
            true,
        )
    }

    #[tool(
        description = "Submit the complete final PR review, with an empty findings list if there are no issues",
        input_schema = schema_for_input::<PrReview>().expect("valid review tool schema")
    )]
    fn save_result(&self, Parameters(arguments): Parameters<Value>) -> Result<String, String> {
        record(
            &self.destination,
            "INFO",
            "MCP tool pr_result_save_result called.",
        );
        let review = serde_json::from_value::<PrReview>(arguments).map_err(|error| {
            record(
                &self.destination,
                "WARN",
                "Rejected pr_result_save_result: arguments failed review schema validation.",
            );
            error.to_string()
        })?;
        self.save(review).inspect_err(|_| {
            record(
                &self.destination,
                "WARN",
                "pr_result_save_result could not save the review.",
            );
        })?;
        record(
            &self.destination,
            "INFO",
            "pr_result_save_result accepted and saved the review.",
        );
        Ok("Review saved.".into())
    }
}

fn review_time_message(elapsed: Duration, budget: Duration) -> String {
    let remaining = budget.saturating_sub(elapsed).as_secs_f64().ceil();
    let elapsed = elapsed.as_nanos() * 100;
    let budget = budget.as_nanos();
    let instruction = if elapsed >= budget * 95 {
        "95% elapsed. Call pr_result_save_result immediately with the findings already verified."
    } else if elapsed >= budget * 80 {
        "80% elapsed. Finish verifying existing findings and prepare the final review now."
    } else if elapsed >= budget * 60 {
        "60% elapsed. Prioritize verifying the strongest findings and narrow any further investigation."
    } else {
        "Continue the review."
    };
    format!("{remaining:.0} seconds remaining. {instruction}")
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct HistoryInput {
    path: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct BlameInput {
    path: String,
    start: u64,
    end: u64,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SearchInput {
    query: String,
}

fn repository_path(path: &str) -> Result<&str, String> {
    use std::path::Component;

    if path.is_empty()
        || !Path::new(path).components().all(|part| {
            matches!(
                part, Component::Normal(name) if name != ".git"
            )
        })
    {
        return Err("Supply a file path relative to the repository root".into());
    }
    Ok(path)
}

impl ReviewResultServer {
    fn read_git(&self, args: &[&str], empty_on_no_match: bool) -> Result<String, String> {
        const LIMIT: u64 = 24 * 1024;
        let worktree = self
            .worktree
            .as_ref()
            .ok_or("Repository tools require a prepared checkout")?;
        let mut child = Command::new("git")
            .current_dir(worktree)
            .args([
                "--no-pager",
                "--no-optional-locks",
                "--literal-pathspecs",
                "-c",
                "core.fsmonitor=false",
            ])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| error.to_string())?;
        let mut bytes = Vec::new();
        let read = child
            .stdout
            .take()
            .ok_or("Missing Git output")?
            .take(LIMIT + 1)
            .read_to_end(&mut bytes);
        let truncated = bytes.len() as u64 > LIMIT;
        if truncated || read.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().map_err(|error| error.to_string())?;
        read.map_err(|error| error.to_string())?;
        if truncated {
            bytes.truncate(LIMIT as usize);
            return Ok(format!(
                "{}\n[Output truncated]",
                String::from_utf8_lossy(&bytes)
            ));
        }
        if status.success() {
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        } else if empty_on_no_match && status.code() == Some(1) {
            Ok("No matches.".into())
        } else {
            Err(format!(
                "Git {} failed in this checkout ({status})",
                args[0]
            ))
        }
    }

    fn save(&self, review: PrReview) -> Result<(), String> {
        let mut file = tempfile::NamedTempFile::new_in(
            self.destination
                .parent()
                .ok_or("Missing review result directory")?,
        )
        .map_err(|error| error.to_string())?;
        let mut review = serde_json::to_value(review).map_err(|error| error.to_string())?;
        if let Some(fields) = review["review"].as_object_mut() {
            fields.retain(|_, value| !value.is_null());
        }
        serde_json::to_writer(file.as_file_mut(), &review).map_err(|error| error.to_string())?;
        file.persist_noclobber(&self.destination)
            .map_err(|error| error.error.to_string())?;
        Ok(())
    }
}

fn log_path(destination: &Path) -> PathBuf {
    destination.with_extension("mcp.log")
}

// OpenCode owns the child's stdout and stderr. Relay diagnostics separately
// so the caller sees them even when the CLI suppresses failed tool events.
fn record(destination: &Path, level: &str, message: &str) {
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(destination))
    {
        let _ = file.write_all(format!("{level}\t{message}\n").as_bytes());
    }
}

pub(crate) fn relay_diagnostics(destination: &Path, session: &str) {
    use crate::logging::{Loc, info, warning};
    let path = log_path(destination);
    let loc = Loc {
        module: "review_mcp",
        func: "submit",
    };
    match std::fs::read_to_string(&path) {
        Ok(log) => {
            for (level, message) in log.lines().filter_map(|line| line.split_once('\t')) {
                let message = format!("[{session}] {message}");
                if level == "INFO" {
                    info(&loc, &message);
                } else {
                    warning(&loc, &message);
                }
            }
            let _ = std::fs::remove_file(path);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            warning(
                &loc,
                &format!("[{session}] OpenCode did not start the review MCP server."),
            );
        }
        Err(error) => warning(
            &loc,
            &format!("[{session}] Could not read review MCP diagnostics: {error}"),
        ),
    }
}

/// Handle the private subprocess entry point before normal CLI or webhook startup.
pub async fn serve_if_requested() -> Option<std::process::ExitCode> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(MODE)) {
        return None;
    }
    let Some(destination) = args.next() else {
        return Some(std::process::ExitCode::FAILURE);
    };
    let worktree = args.next().map(PathBuf::from);
    let budget = match (args.next(), args.next()) {
        (None, None) => None,
        (Some(started), Some(timeout)) => {
            let Some(started) = started.to_str().and_then(|value| value.parse::<u64>().ok()) else {
                return Some(std::process::ExitCode::FAILURE);
            };
            let Some(timeout) = timeout.to_str().and_then(|value| value.parse::<u64>().ok()) else {
                return Some(std::process::ExitCode::FAILURE);
            };
            UNIX_EPOCH
                .checked_add(Duration::from_millis(started))
                .map(|start| (start, Duration::from_secs(timeout)))
        }
        _ => return Some(std::process::ExitCode::FAILURE),
    };
    if args.next().is_some() {
        return Some(std::process::ExitCode::FAILURE);
    }
    let server = ReviewResultServer {
        destination: PathBuf::from(destination),
        worktree,
        budget,
    };
    let destination = server.destination.clone();
    record(
        &destination,
        "INFO",
        "Starting review MCP server over stdio.",
    );
    Some(match server.serve(stdio()).await {
        Ok(service) => {
            record(
                &destination,
                "INFO",
                "OpenCode connected to the review MCP server.",
            );
            let _ = service.waiting().await;
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            record(
                &destination,
                "WARN",
                "Review MCP session initialization failed.",
            );
            eprintln!("review_mcp:serve {error}");
            std::process::ExitCode::FAILURE
        }
    })
}

pub(crate) fn engine_config(
    destination: &Path,
    worktree: &Path,
    review_started: SystemTime,
    timeout: Duration,
) -> std::io::Result<Value> {
    let started = review_started
        .duration_since(UNIX_EPOCH)
        .map_err(std::io::Error::other)?;
    Ok(serde_json::json!({
        "mcp": {"servers": {"pr_result": {
            "type": "local",
            "codemode": false,
            "command": [std::env::current_exe()?, MODE, destination, worktree,
                started.as_millis().to_string(), timeout.as_secs().to_string()],
        }}},
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_time_reminders_change_at_budget_thresholds() {
        let budget = Duration::from_secs(1200);
        for (elapsed, expected) in [
            (719_999, "Continue the review."),
            (720_000, "60% elapsed."),
            (959_999, "60% elapsed."),
            (960_000, "80% elapsed."),
            (1_139_999, "80% elapsed."),
            (1_140_000, "95% elapsed."),
            (1_201_000, "0 seconds remaining. 95% elapsed."),
        ] {
            let message = review_time_message(Duration::from_millis(elapsed), budget);
            assert!(message.contains(expected), "{message}");
        }
    }
}
