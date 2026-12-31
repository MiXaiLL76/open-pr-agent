# The opencode engine

Every model call in open-pr-agent goes through one engine: `opencode run --format
json`. There is no direct LLM client and no API key inside open-pr-agent — models,
providers and auth live in the opencode configuration.

## How a run is spawned

```
opencode run --format json --archived \
             --agent pr-reviewer \
             --session ses_pr_review-<host>_2F<owner>_2F<repo>-<n>-<head-sha> \
             <task prompt>
```

The command runs inside the prepared worktree (cwd). It never gets `--auto`
(fail-closed: the agent cannot approve its own tool use), and every run has a
wall-clock timeout (`timeout_seconds`, default 900) that kills the process.

open-pr-agent reads the JSONL event stream, keeps the text of the final assistant
message and reports usage from `step-finish` events. An error event fails the
run. The output format is defined by the task prompt.

While opencode runs, open-pr-agent logs progress every 10 seconds. The log shows
elapsed time, completed steps, and successful `read` calls in the current
OpenCode process. When OpenCode reports usage, the log includes
cumulative token counts, including cache reads (`cache`) and nonzero cache writes
(`cache_write`) when available.

The review summary and job log report how many eligible changed files had a
recorded read. The job log prints up to 20 paths without a recorded read, and the
review lists all of them. A recorded read can cover only part of a file and
does not establish that the agent analyzed it. Reading the combined diff alone
does not count as reading its individual files.

During MCP-backed reviews, the agent checks its remaining time with
`pr_result_check_time` between batches of investigation. At 60% of the review
budget it narrows its investigation, at 80% it prepares the final review, and
at 95% it is instructed to submit the verified findings immediately.
Thresholds use the effective `OPENCODE__TIMEOUT_SECONDS` value. The agent
receives the current reminder at its next check, so a long model response can
delay delivery.

## The pr-reviewer agent

`rust/app/settings/agents/pr-reviewer.md` is embedded into the binary
(`include_str!`) and registered in the generated opencode JSON config as
`agents.pr-reviewer`. Project agent settings may override individual fields.

Policy:

- `edit: deny` — the agent never modifies files
- `webfetch: deny` — no outbound web access
- shell is limited to `git diff`; file reads use the engine tools

Worktrees are throwaway (under the process temp root) or the checkout itself;
either way the agent stays read-only.

The generated config defaults to `update: "disable"`, `share: "disabled"` and
`compaction.auto: true`. The image also sets these defaults in the global
opencode config, where opencode reads its update policy.

### Optional review skill

Set `PR_AGENT_USE_CODE_REVIEW_SKILL=true` to load `code-review-skill` during
reviews (off by default). The Docker image includes a pinned upstream snapshot
with Markdown references. For native runs, `PR_AGENT_CODE_REVIEW_SKILL_DIR`
may point to a directory containing `code-review-skill/SKILL.md`. If you supply
a custom `OPENCODE_CONFIG`, include that directory in `skills` and grant the
reviewer access to it.

## Worktrees

Hosted reviews save the provider diff as `.pr-agent-review.diff` in the scratch
worktree. GitHub returns the unified diff; GitLab supplies per-file patches.
The review reads that file first and uses the fetched head contents for
context.

| Mode | Worktree |
|---|---|
| GitHub/GitLab review, describe, ask | the whole repository at the head commit, fetched with `git fetch --depth 1` into a scratch repo |
| the same, when the fetch fails or `full_repository_checkout=false` | every changed file fetched at head through the API, written into a scratch git repo with one commit |
| plain diff outside a checkout | the patch applied to a scratch git repo |
| plain diff inside a checkout (CI action) | the checkout itself; the patch sits in it as `.pr-agent-review.diff` during the run |
| doctor | a scratch repo for a one-shot ping |

With the whole repository the agent can read the callers, types and tests of
the changed code. Those files are context: the task tells the reviewer not to
review them, and a finding that points at a file the pull request does not
change is dropped before publication.

The fetch uses the API token over HTTPS. The token is passed to that one git
process through its environment, so it is neither in the process list nor in
the worktree's `.git/config`, which the agent can read. A host that refuses a
fetch by commit id is asked for the pull request ref instead, and a ref that
has moved past the reviewed head is rejected. When the fetch fails, the run
logs a warning and continues with the changed files only.

Scratch paths are unique per call (pid + counter), so parallel runs — webhook
requests, parallel contract cases — never share a directory.

## Review history

Hosted reviews find the agent's latest summary by author and review marker.
The summary stores the open findings, each with a stable id (`F1`, `F2`, ...).
The next run lists them for the reviewer, which rechecks every one: a finding
that still applies comes back with `previous_id`, one that no longer applies
goes to `resolved_findings` with a reason. A finding the reviewer does not
mention stays open; it closes only on an explicit verdict or when its file
leaves the pull request. A finding the reviewer both restates and lists as
resolved stays open. After a push the diff covers only the new commits,
but the files of open findings are in the worktree too.

A summary without stored findings is passed as text, with recent GitHub inline
findings. On success the agent updates the same summary.

GitHub skips posting an inline finding when a bot comment with the same file
and headline still sits on the same line of the current diff. A comment that
is outdated or sits on another line does not count: the finding gets a new
comment and the old thread is closed as superseded. Only findings the reviewer
reported in the current run are posted inline, and a finding published inline
stays out of the summary on later runs.

An inline finding is posted only where GitHub accepts a comment: both of its
lines inside one hunk of the file's diff. A finding elsewhere stays in the
summary, and a rejected review is logged with GitHub's reason.

### What people say

The reviewer also gets what people wrote, as data to check against the code:

- comments on the pull request since the last review;
- replies in the thread of an inline finding, attached to that finding.

Only the pull request author and repository owners, members and collaborators
are quoted on GitHub; GitLab quotes every non-system note. A comment that
starts with `/` is a command and is left out.

When a person resolves the thread of an inline finding, the finding closes
without asking the reviewer. When the reviewer closes a finding that has an
inline thread, open-pr-agent replies there with the reason and resolves the
thread. Thread state comes from GitHub's GraphQL API; if that call fails the
review runs without it.

Each stored finding records the id of its inline comment, so two findings with
the same headline in one file keep separate threads. A finding stored without
that id is matched to a comment by headline only when exactly one comment
fits; otherwise its thread is left alone. A reply or a resolution
that GitHub does not accept is kept in the review state and finished by the
next review, without repeating a reply that already went through.

A review answer without the `key_issues_to_review` list rules on nothing: the
previous findings stay open and its `resolved_findings` are ignored. An empty
list is an answer, and resolutions next to it apply.

A run on a head that already has a published review does nothing. Set
`PR_REVIEWER__RECHECK_PUBLISHED_HEAD=true` for reviews a person asks for (the
comment-command workflow does) to review that head again.

## Sessions

| Command | Session id | Effect |
|---|---|---|
| review / improve | `ses_pr_review-<repository>-<n>-<head-sha>` | idempotent: re-running the same push of one PR replays the same session |
| describe | `ses_pr_describe-<repository>-<n>-<head-sha>` | separate from the review of the same push |
| requested recheck | the review id plus `-recheck-<unix-time>` | a second look at a published head starts a clean session |
| ask | `ses_pr-<repository>-<n>` | dialogue history persists across questions on one PR |
| plain diff | `ses_pr_head-<diff-digest>` | idempotent per patch content |

Session ids must start with `ses_` (opencode validates the prefix).
`<repository>` is `<host>/<owner>/<repo>`, where the host is the one in the
configured base URL, in lower case and with its port. Every byte of it outside
letters, digits and `-` is written as `_` plus its two hex digits, so `/` is
`_2F` and `.` is `_2E`: `github.com/owner/repo` becomes
`github_2Ecom_2Fowner_2Frepo`. The escape keeps different repositories apart:
`a-b/c` and `a/b-c` are two sessions.

The id names the host, the repository and the pull request because none of the
rest is unique to one pull request. A branch with pull requests into two base
branches has one head and two reviews, and a mirror on another host repeats
the repository path, the number and the head.

The webhook server runs one pipeline at a time per pull-request URL; events
for different pull requests run in parallel.

## Model selection and engine config

Three ways, in order of precedence:

1. **`OPENCODE_CONFIG` is set** — the user fully drives the engine config;
   open-pr-agent never touches it. Define the reviewer there or select an existing
   agent with `OPENCODE__AGENT`.
2. **LLM env is set** — `PR_AGENT_LLM_BASE_URL`, `PR_AGENT_LLM_API_KEY` and
   `PR_AGENT_MODEL` configure the injected `pr-agent-llm` provider. The engine
   receives a private temporary config file that is removed after the run.
3. **Nothing is set** — OpenCode gets the packaged reviewer and can use
   existing provider authentication stored in its data directory. For a
   custom provider or model selection, set the LLM variables or supply an
   explicit operator-owned `OPENCODE_CONFIG`.

The engine starts in standalone mode with an environment allowlist for paths,
locale, proxy and TLS settings. API tokens and arbitrary CI variables stay in
the wrapper environment. OpenCode gets an isolated `XDG_CONFIG_HOME` and
project discovery is disabled. The bundled reviewer denies reading the
user's OpenCode config directory. Data directories still support sessions.
These controls do not provide operating-system isolation between processes
running as the same user.

`OPENCODE__MODEL=provider/model` still selects the model explicitly when the
config already defines it; `OPENCODE__AGENT` swaps the agent definition
(default `pr-reviewer`).

### `.open-pr-agent/opencode.jsonc`

Set `PR_AGENT_ALLOW_PROJECT_OPENCODE_CONFIG=true` to load
`.open-pr-agent/opencode.jsonc` from the wrapper's working directory. This
emits a CI warning. Only enable it with operator-trusted configuration
because OpenCode config can start MCP processes or load plugins. The
`pr-agent-llm` provider is still injected from the LLM variables when
configured. A template lives at `.open-pr-agent-example.jsonc`.

## Doctor

`pr_agent doctor` checks the deployment without a PR: the binary resolves
(`OPENCODE__BINARY` or PATH) and a one-shot completion answers. Exit code 0
only when both pass.

## OpenCode stream logging

Set `PR_AGENT_LOG_OPENCODE_STREAM=true` to relay OpenCode stdout (JSON events)
and stderr to the application log as they arrive. The GitHub Actions review
example enables this and uploads `pr-agent-review-log` if the review step fails.
The stream can contain repository contents, tool inputs and outputs, and
provider diagnostics. GitHub's log masking does not redact the file uploaded
as an artifact. Turn off stream logging in workflows where that content should
not be retained.

### Review result submission

By default, `/review` uses a local stdio MCP server embedded in both application
binaries. OpenCode starts the server for the run and the agent submits a typed
review through `pr_result_save_result`. If the tool has accepted no result,
the wrapper continues the same session once within the original timeout.
Publication requires a saved result. Each review uses a private temporary
directory for its result, which the wrapper removes at the end.
The wrapper relays MCP startup, tool calls and their outcome to the application
log after each OpenCode attempt. Review content is omitted from these messages.

Set `PR_AGENT_REVIEW_MCP=false` to use the text-based review transport with a
model that cannot call tools. `/ask` and `/describe` continue to use text output.
