#!/usr/bin/env bash
# Waits until GitHub exposes the new release at /releases/latest with an APK asset,
# then notifies SideQuest's GitHub release webhook so the listing tracks the new tag.
# Usage: sync-sidequest.sh <tag> [owner/repo]
#
# Environment:
#   CRANVR_SIDEQUEST_WEBHOOK_URL  SideQuest release webhook URL (required)
#   GH_TOKEN                      GitHub token for reading /releases/latest (optional for public repos)
#   CRANVR_SIDEQUEST_WAIT_SECS    Max seconds to wait for /releases/latest (default: 60)
set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 ]]; then
  echo "Usage: sync-sidequest.sh <tag> [owner/repo]" >&2
  exit 2
fi

tag=$1
repo=${2:-${GITHUB_REPOSITORY:-samoylenkodmitry/cranvr}}
wait_secs=${CRANVR_SIDEQUEST_WAIT_SECS:-60}

if [[ ! ${tag} =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Tag \"${tag}\" is not vMAJOR.MINOR.PATCH" >&2
  exit 1
fi

: "${CRANVR_SIDEQUEST_WEBHOOK_URL:?Missing CRANVR_SIDEQUEST_WEBHOOK_URL}"

release_json=""
deadline=$((SECONDS + wait_secs))
while true; do
  if candidate=$(gh api "repos/${repo}/releases/latest" 2>/dev/null); then
    ready=$(printf '%s' "${candidate}" | python3 -c '
import json, sys
tag = sys.argv[1]
rel = json.load(sys.stdin)
assets = rel.get("assets") or []
has_apk = any((a.get("name") or "").endswith(".apk") for a in assets)
print("yes" if rel.get("tag_name") == tag and has_apk else "no")
' "${tag}")
    if [[ ${ready} == "yes" ]]; then
      release_json=${candidate}
      break
    fi
  fi
  if (( SECONDS >= deadline )); then
    echo "Timed out waiting for ${repo} /releases/latest to expose ${tag} with an APK asset" >&2
    exit 1
  fi
  sleep 3
done

owner=${repo%%/*}
name=${repo#*/}
payload=$(printf '%s' "${release_json}" | python3 -c '
import json, sys
owner, name = sys.argv[1], sys.argv[2]
rel = json.load(sys.stdin)
print(json.dumps({
    "action": "released",
    "release": rel,
    "repository": {
        "name": name,
        "full_name": f"{owner}/{name}",
        "owner": {"login": owner},
    },
}))
' "${owner}" "${name}")

# Wait briefly so GitHub CDN edges finish serving the same latest release to SideQuest.
sleep 5

echo "Notifying SideQuest release webhook for ${repo} ${tag}"
curl --fail --silent --show-error --max-time 30 \
  -X POST "${CRANVR_SIDEQUEST_WEBHOOK_URL}" \
  -H "Content-Type: application/json" \
  -H "X-GitHub-Event: release" \
  -H "User-Agent: GitHub-Hookshot/cranvr-release" \
  --data "${payload}" >/dev/null
echo "SideQuest webhook accepted ${tag}"
