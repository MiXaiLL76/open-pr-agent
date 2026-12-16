#!/bin/sh
# The container entrypoint: resolve the PR URL and run one command through
# the CLI pipeline. The GitHub Action sets GITHUB_* context; other CI systems
# set PR_URL directly.
#
# Behavior:
#   PR_URL      explicit pull/merge request URL (overrides detection)
#   COMMAND     the open-pr-agent command to run (default: review)
#   extra args  appended after the command (e.g. ask <question>)
set -eu

PR_URL="${PR_URL:-}"
if [ -z "$PR_URL" ] && [ -n "${GITHUB_REPOSITORY:-}" ]; then
    # In pull_request events GITHUB_REF is refs/pull/<n>/merge.
    case "${GITHUB_REF:-}" in
        refs/pull/*/merge)
            number=${GITHUB_REF#refs/pull/}
            number=${number%/merge}
            PR_URL="https://github.com/${GITHUB_REPOSITORY}/pull/${number}"
            ;;
    esac
fi

if [ -z "$PR_URL" ]; then
    echo "open-pr-agent: no pull request URL found. Set the pr_url input or the PR_URL environment variable." >&2
    exit 1
fi

COMMAND="${COMMAND:-review}"
if [ "${OPENCODE__MODEL+x}" != x ] && [ -n "${PR_AGENT_ACTION_MODEL:-}" ]; then
    export OPENCODE__MODEL="$PR_AGENT_ACTION_MODEL"
fi

# Drop empty positional arguments without splitting the remaining ones.
for arg do
    shift
    if [ -n "$arg" ]; then
        set -- "$@" "$arg"
    fi
done

# Preserve spaces and glob characters in the question passed by the Action.
if [ -n "${PR_AGENT_ACTION_EXTRA_ARGS:-}" ]; then
    set -- "$@" "$PR_AGENT_ACTION_EXTRA_ARGS"
fi
exec pr_agent --pr_url "$PR_URL" "$COMMAND" "$@"
