#!/usr/bin/env bash
# Run the daemon in a container against a real repository.
#
#   ./docker/run.sh                 start it (builds the image first)
#   ./docker/run.sh logs            follow the log
#   ./docker/run.sh stop            stop and remove the container
#
# Configuration comes from docker/run.env (gitignored) or the environment. Only two
# things are required; everything else is derived or has a sane default:
#
#   LAZYMAN_REPO=owner/name
#   LAZYMAN_TOKEN=github_pat_...
#
# This is the deployment script, not the dev environment. For a throwaway Gitea with
# seeded issues and none of your real repositories involved, use ./docker/dev.sh.
set -euo pipefail

cd "$(dirname "$0")/.."

NAME=${LAZYMAN_CONTAINER:-lazyman}
STATE=${LAZYMAN_STATE_DIR:-$HOME/.lazyman}
ENV_FILE=docker/run.env

case "${1:-start}" in
  logs) exec docker logs -f "$NAME" ;;
  # `docker rm -f` exits 0 on a container that does not exist, so ask before removing —
  # otherwise "stopped" is printed for something that was never running.
  stop) if [[ -n $(docker ps -aq -f "name=^${NAME}$") ]]; then
          docker rm -f "$NAME" >/dev/null && echo "stopped $NAME"
        else
          echo "$NAME is not running"
        fi
        exit 0 ;;
  start) ;;
  *) echo "usage: $0 [start|logs|stop]" >&2; exit 2 ;;
esac

# shellcheck disable=SC1090
[[ -f $ENV_FILE ]] && { set -a; . "$ENV_FILE"; set +a; echo "==> config from $ENV_FILE"; }

: "${LAZYMAN_REPO:?set LAZYMAN_REPO=owner/name (in $ENV_FILE or the environment)}"
: "${LAZYMAN_TOKEN:?set LAZYMAN_TOKEN=<fine-grained PAT> (in $ENV_FILE or the environment)}"

FORGE=${LAZYMAN_FORGE:-github}
case "$FORGE" in
  github) API=${LAZYMAN_BASE_URL:-https://api.github.com}
          GIT_HOST=${LAZYMAN_GIT_HOST:-github.com}
          CLONE_AUTH="x-access-token:$LAZYMAN_TOKEN" ;;
  gitea)  : "${LAZYMAN_BASE_URL:?gitea needs LAZYMAN_BASE_URL, e.g. https://git.acme.com/api/v1}"
          API=$LAZYMAN_BASE_URL
          GIT_HOST=${LAZYMAN_GIT_HOST:-$(sed -E 's#^https?://([^/]+).*#\1#' <<<"$API")}
          CLONE_AUTH="oauth2:$LAZYMAN_TOKEN" ;;
  *) echo "LAZYMAN_FORGE must be github or gitea, got '$FORGE'" >&2; exit 1 ;;
esac

# The default branch is ASKED FOR, not assumed. `main` is only a convention: this very
# repository is on `master`, and a PR opened against a branch that does not exist fails
# after the model work is already paid for. One API call removes the whole class of bug.
if [[ -z ${LAZYMAN_BASE_BRANCH:-} ]]; then
  echo "==> default branch"
  case "$FORGE" in
    github) URL="$API/repos/$LAZYMAN_REPO" ;;
    gitea)  URL="$API/repos/$LAZYMAN_REPO" ;;
  esac
  LAZYMAN_BASE_BRANCH=$(curl -fsS -H "Authorization: Bearer $LAZYMAN_TOKEN" "$URL" \
    | sed -n 's/.*"default_branch"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -1) || true
  if [[ -z $LAZYMAN_BASE_BRANCH ]]; then
    echo "    could not read it from $URL" >&2
    echo "    the token may lack Metadata:Read, or the repo name may be wrong." >&2
    echo "    set LAZYMAN_BASE_BRANCH explicitly to skip this check." >&2
    exit 1
  fi
  echo "    $LAZYMAN_BASE_BRANCH"
fi

# Credentials only — never settings.json, hooks or plugins. A triage verdict must not
# depend on what the operator happens to have configured; the machine this was built on
# has a SessionStart hook that rewrites how the model approaches problems.
echo "==> claude credentials"
mkdir -p "$STATE/claude" "$STATE/data"
if [[ -f "$HOME/.claude/.credentials.json" ]]; then
  cp "$HOME/.claude/.credentials.json" "$STATE/claude/"
  chmod 600 "$STATE/claude/.credentials.json"
  echo "    seeded into $STATE/claude"
elif [[ -f "$STATE/claude/.credentials.json" ]]; then
  echo "    keeping the existing one (no ~/.claude/.credentials.json to copy)"
else
  echo "    ERROR: no ~/.claude/.credentials.json and none already seeded." >&2
  echo "    Run 'claude' once to log in, then re-run this script." >&2
  exit 1
fi

# Editing requirements stays OFF unless a token exists, so print the generated one —
# an operator who cannot find the token will reach for the unauthenticated default.
DASH=${LAZYMAN_DASHBOARD_TOKEN:-$(openssl rand -hex 16)}
PORT=${LAZYMAN_PORT:-8080}

if [[ ${LAZYMAN_BUILD:-1} == 1 ]]; then
  echo "==> image (must be able to build and test $LAZYMAN_REPO — see docker/Dockerfile)"
  docker build -q -f docker/Dockerfile -t lazyman . >/dev/null
  echo "    built"
fi

docker rm -f "$NAME" >/dev/null 2>&1 || true

echo "==> $NAME"
docker run -d --name "$NAME" \
  --restart unless-stopped \
  -p "$PORT:8080" \
  -v "$STATE/data:/data" \
  -v "$STATE/claude:/claude" \
  -e LAZYMAN_FORGE="$FORGE" \
  -e LAZYMAN_BASE_URL="$API" \
  -e LAZYMAN_REPO="$LAZYMAN_REPO" \
  -e LAZYMAN_TOKEN="$LAZYMAN_TOKEN" \
  -e LAZYMAN_CLONE_URL="https://$CLONE_AUTH@$GIT_HOST/$LAZYMAN_REPO.git" \
  -e LAZYMAN_BASE_BRANCH="$LAZYMAN_BASE_BRANCH" \
  -e LAZYMAN_POLL_SECS="${LAZYMAN_POLL_SECS:-60}" \
  -e LAZYMAN_DB=/data/lazyman.db \
  -e LAZYMAN_WORKDIR=/data/clone \
  -e LAZYMAN_CLAUDE_CONFIG_DIR=/claude \
  -e LAZYMAN_DASHBOARD_TOKEN="$DASH" \
  -e HOME=/data \
  lazyman >/dev/null

cat <<EOF

watching   $LAZYMAN_REPO  ($FORGE, PRs against $LAZYMAN_BASE_BRANCH)
dashboard  http://localhost:$PORT
edit token $DASH
state      $STATE
logs       ./docker/run.sh logs
stop       ./docker/run.sh stop
EOF
