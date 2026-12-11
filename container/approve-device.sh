#!/usr/bin/env bash
# Test helper: approve an OAuth device-code login on the local tuwunel, the
# way a user would in a browser.
#
#   container/approve-device.sh <user_code> <username> <password>
#
# Only for the throwaway test homeserver (./dev pod up).
set -euo pipefail

CODE="$1" USER="$2" PASS="$3"
HS="${TRUEMATRIX_HS:-http://127.0.0.1:8008}"
JAR="$(mktemp)"
trap 'rm -f "$JAR"' EXIT

# 1. Sign in on the device page; the server redirects (303) to the consent page.
consent_url="$(curl -sS -c "$JAR" -b "$JAR" -o /dev/null -w '%{redirect_url}' \
    "$HS/_tuwunel/oidc/native" \
    --data-urlencode "user_code=$CODE" \
    --data-urlencode "mode=login" \
    --data-urlencode "username=$USER" \
    --data-urlencode "password=$PASS")"
[[ -n "$consent_url" ]] || { echo "sign-in failed" >&2; exit 1; }

# 2. Read the consent form's hidden fields.
page="$(curl -sS -c "$JAR" -b "$JAR" "$consent_url")"
field() { grep -oE "name=\"$1\" value=\"[^\"]*\"" <<<"$page" | head -1 | sed -E 's/.*value="([^"]*)"/\1/'; }
form_code="$(field user_code)" token="$(field loginToken)"
[[ -n "$form_code" && -n "$token" ]] || { echo "unexpected consent page" >&2; exit 1; }

# 3. Approve.
curl -sS -c "$JAR" -b "$JAR" -o /dev/null -w '%{http_code}\n' \
    "$HS/_tuwunel/oidc/device_callback" \
    --data-urlencode "user_code=$form_code" \
    --data-urlencode "loginToken=$token" \
    --data-urlencode "action=approve"
