# AGENTS.md — open-pr-agent (Rust)

Guide for agents working in this repository.

## What this is

An AI reviewer for pull requests. Pure Rust, **no Python**. Architecture:
open-pr-agent is the wrapper (GitHub/GitLab transport, publishing, state), while the
whole agent loop (reading files, reasoning, answering) runs in
`opencode run` — the only engine. There are no direct LLM calls in the code,
and none should be added.

## Repository map

```
rust/                  cargo workspace (4 crates)
  app/                 main crate: lib + 2 binaries
    src/pipeline.rs    command routing + review/describe/ask
    src/github.rs      GitHub API adapter (octocrab)
    src/gitlab.rs      GitLab API adapter (gitlab, blocking)
    src/opencode.rs    engine: spawns opencode run, worktrees, sessions,
                       env config (resolve_engine_env)
    src/logging.rs     log format (ANSI, module:function)
    src/settings.rs    configuration.toml + SECTION__KEY env overrides
    src/blobs.rs       usage/errors — user-facing messages
    src/bin/server.rs  pr_agent_server — axum webhook (GH+GL)
    tests/cli.rs       integration: in-process Rust stubs for API and engine
  console/             web console: lib + pr_agent_console binary
    src/db.rs          storage, one SQL subset for SQLite and PostgreSQL (sqlx Any)
    src/auth.rs        OIDC sign-in, sessions, same-origin check
    src/runner.rs      review queue: spawns pr_agent per pull request
    src/hooks.rs       per-connection GitHub/GitLab webhooks
    src/hosts.rs       git host calls the console makes itself
    src/views/         server-rendered pages (maud + htmx)
    tests/             store.rs (database), web.rs (end to end with stubs)
  agent-rs/            command registry (aliases, check-run)
  diff-parsing-rs/     unified diff parser (typed + contract API)
Dockerfile             build the Rust binaries and package the opencode runtime
docker/                entrypoint.sh
action.yaml            GitHub Action (docker)
examples/              ready-made CI workflows (GH, GL CI, GL webhook) and the console compose file
docs/                  docs site sources: index.md, configuration.md, engine.md, console.md, examples.md, building.md
zensical.toml          docs site config (Zensical, GitHub Pages)
.github/workflows/     CI (lint/test/build), Docker (image), Documentation (Pages)
Makefile               build / test / format / lint / docker / docs
```

## Key invariants (do not break)

1. **opencode is the only engine.** No HTTP clients to LLMs, no keys in the
   code. The model comes from: `OPENCODE_CONFIG` (the user's full config) >
   `PR_AGENT_LLM_BASE_URL`/`API_KEY`/`MODEL` (open-pr-agent injects the
   `pr-agent-llm` provider into the config) > opencode discovery.
2. **Fail-closed agent**: `pr-reviewer` is read-only (`edit`/`webfetch` denied),
   never runs with `--auto`, and has a wall-clock timeout with kill. The agent
   is embedded into the binary (`include_str!`, `settings/agents/pr-reviewer.md`).
3. **Sessions are deterministic and scoped to one pull request**: review and
   describe use `ses_pr_<command>-<repo>-<n>-<sha>` (idempotent per command, PR
   and head), ask uses `ses_pr-<repo>-<n>` (dialogue). `<repo>` is the escaped
   `<host>/<owner>/<name>`. A head SHA alone is not a key: one branch can back
   several PRs, and a repository path repeats across hosts. Ids must start
   with `ses_`.
4. **`.open-pr-agent/opencode.jsonc`** at the project root is the user's review
   config (MCP servers, etc.); the `pr-agent-llm` provider in it is overwritten
   from the env. We do not touch the global `~/.config/opencode` or the engine's
   `.opencode/`.
5. Logs and output are plain text: `module:func`, no line numbers, no Python
   tracebacks. Error messages say **what** broke and **how** to fix it (which
   env vars to set).
6. **The console never calls the engine in-process.** It starts the `pr_agent`
   binary per review with that connection's token in the child environment,
   and removes its own secrets from it. Stored tokens are encrypted with
   `CONSOLE_SECRET_KEY`. Without OIDC settings the console does not start,
   unless `CONSOLE_DEV_NO_AUTH=true` is set. Its SQL stays in the subset
   SQLite and PostgreSQL share (see the header of `console/src/db.rs`).

## Build and checks (required before committing)

```sh
make format          # format the workspace
make lint            # fmt check + clippy
make test            # unit + CLI integration tests (self-contained)
make build           # release binaries
```

CI calls the same Makefile targets. Integration tests (`tests/cli.rs`) start a
stub HTTP server on an ephemeral port inside the test process and spawn the
real binary — no external services needed. Unit tests that use env vars use
`ENV_LOCK` + `unsafe set_var` (edition 2024); follow that pattern for new tests.

The Docker workflow builds and scans images and publishes them to GHCR from
main and version tags. Use `ghcr.io/mixaill76/open-pr-agent:latest` for the
published image. See the [build guide](https://mixaill76.github.io/open-pr-agent/building/)
for custom images and mirrors.
The image has three binaries: `pr_agent` (CLI, entrypoint), `pr_agent_server`
(webhook) and `pr_agent_console` (web console).

Console storage tests run on SQLite by default. Set `CONSOLE_TEST_DATABASE_URL`
to a PostgreSQL address to run `tests/store.rs` against it.

Docs: `make docs-build` (Zensical, version pinned in `requirements-docs.txt`)
and `make docs-serve`. The Documentation workflow builds on docs changes and
deploys `main` to GitHub Pages.

## Live smoke test

```sh
env PR_AGENT_LLM_BASE_URL=https://lite.ai.xxxx.com/v1 \
    PR_AGENT_LLM_API_KEY=<key> PR_AGENT_MODEL=gpt-oss \
    SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt \
    pr_agent --pr_url <github PR url> review
```

## Style

- Comments in English, imperative, explaining *why*.
- 120 columns; `cargo fmt` is required. Do not add crates: the workspace is
  `app`, `console` and 2 port crates. Review logic goes into `app`; the web
  UI, its storage and sign-in go into `console`, which does not depend on `app`.
- Conventional Commits (`feat:`, `fix:`, `docs:`, `chore:`).
- Commit only after test/fmt/clippy pass; push with `git push origin HEAD`.

## History

The project was ported from Python (qodo pr-agent) through rust-anything; the
original and the port tooling were removed. Recorded-case contracts were
replaced with behavioral tests. Python/pyo3 must not appear in the code (except
the language name `Python` in `main_language` detection and spawning `.py`
engine stubs).
