#!/usr/bin/env bash
# Bring up the dev environment: Gitea, a token, a repo seeded from your working copy,
# and a few issues for lazyman to chew on.
#
# Idempotent — re-running only adds issues. `./dev.sh reset` wipes the volumes.
set -euo pipefail

cd "$(dirname "$0")"

GITEA=http://localhost:3000
API=$GITEA/api/v1
USER=lazy
PASS=lazypass123
REPO=target
# The repo lazyman will watch. Defaults to this working copy — lazyman's first target
# is lazyman, because at phase 0 it is the only backlog available.
SEED_REPO=${SEED_REPO:-$(cd .. && pwd)}

if [[ "${1:-}" == "reset" ]]; then
  docker compose down -v
  rm -f .env
  echo "wiped."
  exit 0
fi

echo "==> gitea"
docker compose up -d gitea
until curl -fsS "$GITEA/api/healthz" >/dev/null 2>&1; do sleep 1; done

echo "==> user"
# Do not blanket-swallow failures here: "user exists" is benign, anything else is a
# real error that otherwise resurfaces three steps later as an unexplained 401.
if out=$(docker compose exec -T -u git gitea gitea admin user create \
      --username "$USER" --password "$PASS" --email lazy@example.invalid \
      --admin --must-change-password=false 2>&1); then
  echo "    created"
elif grep -qi 'already exist' <<<"$out"; then
  echo "    (exists)"
else
  echo "$out"; exit 1
fi

echo "==> token"
if [[ -f .env ]]; then
  # shellcheck disable=SC1091
  source .env
fi
if [[ -z "${LAZYMAN_TOKEN:-}" ]]; then
  LAZYMAN_TOKEN=$(curl -fsS -u "$USER:$PASS" -X POST "$API/users/$USER/tokens" \
    -H 'Content-Type: application/json' \
    -d '{"name":"lazyman","scopes":["write:repository","write:issue","write:user"]}' \
    | sed -n 's/.*"sha1":"\([^"]*\)".*/\1/p')
  [[ -n "$LAZYMAN_TOKEN" ]] || { echo "could not mint a token"; exit 1; }
  printf 'LAZYMAN_TOKEN=%s\nLAZYMAN_REPO=%s/%s\n' "$LAZYMAN_TOKEN" "$USER" "$REPO" > .env
fi
echo "    $(cut -c1-8 <<<"$LAZYMAN_TOKEN")…"

echo "==> repo $USER/$REPO"
curl -fsS -X POST "$API/user/repos" \
  -H "Authorization: token $LAZYMAN_TOKEN" -H 'Content-Type: application/json' \
  -d "{\"name\":\"$REPO\",\"auto_init\":true,\"default_branch\":\"main\"}" >/dev/null 2>&1 \
  || echo "    (exists)"

echo "==> pushing $SEED_REPO"
# Snapshot the working tree into a throwaway repo rather than pushing HEAD. Two reasons:
# the seed repo may legitimately have no commits yet, and dev should reflect what is on
# disk right now, not what was last committed. Never touches the source repo's state.
SNAP=$(mktemp -d)
trap 'rm -rf "$SNAP"' EXIT
git -C "$SEED_REPO" ls-files -co --exclude-standard -z \
  | tar -C "$SEED_REPO" --null -T - -cf - \
  | tar -C "$SNAP" -xf -
git -C "$SNAP" init -q -b main
git -C "$SNAP" add -A
git -C "$SNAP" -c user.email=lazy@example.invalid -c user.name=lazyman commit -qm "snapshot of $SEED_REPO"
git -C "$SNAP" push -q --force "http://$USER:$PASS@localhost:3000/$USER/$REPO.git" main:refs/heads/main
echo "    $(git -C "$SNAP" ls-files | wc -l) files"

echo "==> issues"
mkissue() {
  curl -fsS -X POST "$API/repos/$USER/$REPO/issues" \
    -H "Authorization: token $LAZYMAN_TOKEN" -H 'Content-Type: application/json' \
    -d "{\"title\":$1,\"body\":$2}" >/dev/null
  echo "    $1"
}
mkissue '"Add CSV export to the invoice list"' \
        '"Client asked for an export button. They reconcile against SAP monthly."'
mkissue '"Fix the crash on empty search"' \
        '"Reproduces on staging. No stack trace attached."'
mkissue '"Make it faster"' \
        '"Users say it feels slow."'

echo "==> claude credentials"
# The CLI needs auth inside the container. Only the credentials file is copied — not
# settings.json, not hooks, not plugins: triage must not inherit this machine's config.
mkdir -p claude-config
if [[ -f "$HOME/.claude/.credentials.json" ]]; then
  cp "$HOME/.claude/.credentials.json" claude-config/
  chmod 600 claude-config/.credentials.json
  echo "    copied"
else
  echo "    WARNING: no ~/.claude/.credentials.json — run 'claude' once to log in,"
  echo "             or triage will fail inside the container."
fi

echo "==> lazyman"
docker compose up -d --build lazyman
echo
echo "dashboard  http://localhost:8080   (edit token: devtoken)"
echo "gitea      $GITEA  ($USER / $PASS)"
echo "logs       docker compose -f docker/compose.yml logs -f lazyman"
