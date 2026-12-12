#!/usr/bin/env bash
# End-to-end tests: the real binary against a real (throwaway) tuwunel.
#
# Run with `./dev e2e [test...]`, which starts a fresh server and runs this
# inside the dev container. Tests run in order and build on each other
# (accounts, rooms, messages); naming some runs those and what they need.
# E2E_KEEP=1 keeps the data directories afterwards (under target/e2e).
# E2E_PAUSE=1 keeps everything running after a failure, for a look inside:
#   podman exec -it truematrix-e2e-tests bash   (then tmux attach)
set -uo pipefail

BIN="${TRUEMATRIX_BIN:?run through ./dev e2e}"
HS="http://127.0.0.1:8008"
REG_TOKEN="truematrix-test"
WORK="/work/target/e2e"
rm -rf "$WORK"
mkdir -p "$WORK"
export TRUEMATRIX_IMAGES=off TERM=xterm-256color

# ---------------------------------------------------------------- helpers

RED=$'\e[31m' GREEN=$'\e[32m' DIM=$'\e[2m' BOLD=$'\e[1m' RESET=$'\e[0m'
CURRENT=""
fail() {
    echo "${RED}FAIL${RESET} $CURRENT: $*" >&2
    for s in $(tmux ls -F '#S' 2>/dev/null); do
        echo "${DIM}--- screen of $s${RESET}" >&2
        screen "$s" | grep -v '^\s*$' >&2
    done
    for f in "$WORK"/*/truematrix.log; do
        [[ -f $f ]] || continue
        echo "${DIM}--- last lines of $f${RESET}" >&2
        tail -n 15 "$f" >&2
    done
    if [[ -n ${E2E_PAUSE:-} ]]; then
        echo "paused for inspection (E2E_PAUSE); Ctrl-C to end" >&2
        sleep 3600
    fi
    exit 1
}
note() { echo "${DIM}  $*${RESET}"; }

# tm ACCOUNT ARGS...: run truematrix as ACCOUNT (its own data directory).
# Passphrase and password are derived from the account name.
tm() {
    local who=$1
    shift
    TRUEMATRIX_INSECURE_PASSPHRASE="pp-$who" TRUEMATRIX_INSECURE_PASSWORD="pw-${who%%-*}" \
        "$BIN" --data-dir "$WORK/$who" "$@"
}

# history ACCOUNT ROOM [N]: the room's last N messages.
history() {
    TRUEMATRIX_INSECURE_PASSPHRASE="pp-$1" timeout 60 \
        "$BIN" --data-dir "$WORK/$1" tail "$2" -n "${3:-5}" --no-follow 2>&1
}

# expect TEXT OUTPUT: OUTPUT contains TEXT.
expect() {
    grep -qF -- "$1" <<<"$2" || fail "expected \"$1\" in:"$'\n'"$2"
}
refute() {
    if grep -qF -- "$1" <<<"$2"; then fail "did not expect \"$1\" in:"$'\n'"$2"; fi
}

# api TOKEN METHOD PATH [JSON]: client-server API call, prints the body.
api() {
    curl -fsS -X "$2" -H "Authorization: Bearer $1" -H 'Content-Type: application/json' \
        "$HS/_matrix/client/v3$3" ${4:+-d "$4"}
}

# register NAME: account NAME with password pw-NAME; prints an access token
# (for setting up rooms; truematrix logs in with its own device).
register() {
    local body session
    body="{\"username\":\"$1\",\"password\":\"pw-$1\",\"inhibit_login\":false}"
    session=$(curl -sS -X POST "$HS/_matrix/client/v3/register" -d "$body" | jq -r .session)
    curl -fsS -X POST "$HS/_matrix/client/v3/register" \
        -d "$(jq -c --arg s "$session" --arg t "$REG_TOKEN" \
            '. + {auth: {type: "m.login.registration_token", token: $t, session: $s}}' <<<"$body")" |
        jq -r .access_token
}

# Terminal sessions (tmux), for the full-screen interface and for commands
# that ask questions.
screen() { tmux capture-pane -p -t "$1"; }
# wait_screen SESSION TEXT [SECONDS]
wait_screen() {
    local deadline=$((SECONDS + ${3:-30}))
    until screen "$1" | grep -qF -- "$2"; do
        if ((SECONDS > deadline)); then
            fail "\"$2\" never showed in $1:"$'\n'"$(screen "$1")"
        fi
        sleep 0.3
    done
}
# start SESSION ACCOUNT ARGS...: run truematrix in a 120x35 terminal; the
# window stays open after it exits, with its exit code.
start() {
    local s=$1 who=$2
    shift 2
    local cmd
    cmd=$(printf '%q ' env TRUEMATRIX_INSECURE_PASSPHRASE="pp-$who" \
        TRUEMATRIX_INSECURE_PASSWORD="pw-${who%%-*}" "$BIN" --data-dir "$WORK/$who" "$@")
    tmux new-session -d -s "$s" -x 120 -y 35 "$cmd; echo \"[exit \$?]\"; sleep 3600"
}
# Closes the terminal and waits (up to 15 s) for what ran in it to exit, so
# its account is free again.
stop() {
    local shell pids p
    shell=$(tmux display -p -t "$1" '#{pane_pid}' 2>/dev/null) || return 0
    pids="$shell $(pgrep -P "$shell" | tr '\n' ' ')"
    tmux kill-session -t "$1" 2>/dev/null || true
    for _ in $(seq 75); do
        local alive=""
        for p in $pids; do kill -0 "$p" 2>/dev/null && alive=1; done
        [ -z "$alive" ] && return 0
        sleep 0.2
    done
}
type_text() { tmux send-keys -t "$1" -l -- "$2"; }
keys() {
    local s=$1
    shift
    tmux send-keys -t "$s" "$@"
}

# ------------------------------------------------------------------ tests
# Shared state between tests.
ROOM="" RECOVERY_KEY="" ALICE_TOKEN="" BOB_TOKEN=""

t_server() {
    local out
    out=$(tm alice server-info "$HS" 2>&1) || fail "$out"
    expect "sliding" "$out"
    ALICE_TOKEN=$(register alice) && [[ $ALICE_TOKEN != null ]] || fail "registering alice"
    BOB_TOKEN=$(register bob) && [[ $BOB_TOKEN != null ]] || fail "registering bob"
}

t_login() {
    local out
    for who in alice bob; do
        out=$(tm "$who" login "$HS" --method password --user "$who" --no-open 2>&1) ||
            fail "login $who: $out"
        out=$(tm "$who" whoami 2>&1) || fail "$out"
        expect "@$who:localhost" "$out"
    done
}

t_lock() {
    # One process per account: a second one must refuse, not share the store.
    start lock alice
    wait_screen lock "alice"
    local out
    out=$(tm alice whoami 2>&1) && fail "a second process ran while the first was open: $out"
    expect "another truematrix process" "$out"
    keys lock C-x C-c
    wait_screen lock "[exit 0]"
    stop lock
}

t_setup() {
    local out
    out=$(tm alice encryption setup 2>&1) || fail "$out"
    RECOVERY_KEY=$(grep -A2 "Your recovery key:" <<<"$out" | tail -n1 | xargs)
    [[ -n $RECOVERY_KEY ]] || fail "no recovery key in: $out"
    note "recovery key: ${RECOVERY_KEY:0:9}…"
    out=$(tm alice encryption status 2>&1) || fail "$out"
    expect "verified" "$out"
    tm bob encryption setup >/dev/null 2>&1 || fail "bob's encryption setup"
}

t_room() {
    ROOM=$(api "$ALICE_TOKEN" POST /createRoom '{"name":"E2E room","preset":"private_chat",
        "initial_state":[{"type":"m.room.encryption","state_key":"",
        "content":{"algorithm":"m.megolm.v1.aes-sha2"}}]}' | jq -r .room_id)
    [[ $ROOM == '!'* ]] || fail "creating the room"
    api "$ALICE_TOKEN" POST "/rooms/$ROOM/invite" '{"user_id":"@bob:localhost"}' >/dev/null ||
        fail "inviting bob"
    local out
    out=$(tm bob rooms 2>&1) || fail "$out"
    expect "invited" "$out"
    out=$(tm bob join "$ROOM" 2>&1) || fail "$out"
    out=$(tm bob rooms 2>&1) || fail "$out"
    expect "joined" "$out"
    expect "E2E room" "$out"
}

t_message() {
    local out
    out=$(tm alice send "E2E room" 'hello **bob**' 2>&1) || fail "$out"
    # The server only ever sees ciphertext.
    out=$(api "$ALICE_TOKEN" GET "/rooms/$ROOM/messages?dir=b&limit=5")
    expect '"m.room.encrypted"' "$out"
    refute 'hello' "$out"
    out=$(history bob "E2E room" 5)
    expect "hello **bob**" "$out"
    refute "Unable to decrypt" "$out"
    # Export: decrypted, one "(HH:MM) sender: message" line each.
    out=$(tm bob export "E2E room" 2>&1) || fail "$out"
    expect "# E2E room" "$out"
    grep -qE '^\([0-9]{2}:[0-9]{2}\) alice[^:]*: hello \*\*bob\*\*  $' <<<"$out" ||
        fail "export line not as expected:"$'\n'"$out"
    tm bob send "E2E room" 'hi alice' >/dev/null 2>&1 || fail "bob's reply"
    out=$(history alice "E2E room" 5)
    expect "hi alice" "$out"
}

t_names() {
    # A bridged user (like Instagram's) with no name of its own, only a
    # per-room one, whose messages have scrolled out of the first sync.
    local ghost gid="@instagram_42:localhost" room out
    ghost=$(register instagram_42)
    api "$ghost" PUT "/profile/$gid/displayname" '{"displayname":""}' >/dev/null
    room=$(api "$ALICE_TOKEN" POST /createRoom '{"name":"Bridged","preset":"private_chat",
        "invite":["@bob:localhost","'"$gid"'"]}' | jq -r .room_id)
    api "$ghost" POST "/rooms/$room/join" '{}' >/dev/null
    api "$ghost" PUT "/rooms/$room/state/m.room.member/$gid" \
        '{"membership":"join","displayname":"Jane (IG)"}' >/dev/null
    api "$ghost" PUT "/rooms/$room/send/m.room.message/g1" \
        '{"msgtype":"m.text","body":"hello from instagram"}' >/dev/null
    for i in $(seq 1 30); do
        api "$ALICE_TOKEN" PUT "/rooms/$room/send/m.room.message/f$i" \
            "{\"msgtype\":\"m.text\",\"body\":\"filler $i\"}" >/dev/null
    done
    tm bob join "$room" >/dev/null 2>&1 || fail "bob joining Bridged"
    out=$(history bob Bridged 40)
    expect "<Jane (IG)> hello from instagram" "$out"
    expect "Jane (IG) accepted the invite" "$out"
}

t_refresh() {
    # The test server's access tokens last 20 s: an old session must refresh.
    note "waiting 25 s for the access tokens to expire"
    sleep 25
    local out
    out=$(tm alice send "E2E room" 'after the token expired' 2>&1) || fail "$out"
    out=$(tm alice whoami 2>&1) || fail "$out"
}

t_tui() {
    start bob bob
    wait_screen bob "E2E room"
    # By name: other tests add rooms, so it's not necessarily the first.
    keys bob C-x b
    type_text bob "E2E room"
    keys bob Enter
    wait_screen bob "after the token expired"
    # The emoji picker: ":tad" offers 🎉, Tab puts it in.
    type_text bob "typed in the interface :tad"
    wait_screen bob ":tada:"
    keys bob Tab
    keys bob Enter
    wait_screen bob "typed in the interface 🎉"
    local out
    out=$(history alice "E2E room" 5)
    expect "typed in the interface" "$out"
    # Live: a message from alice shows up while bob's interface is open.
    tm alice send "E2E room" 'live from alice' >/dev/null 2>&1 || fail "alice's message"
    wait_screen bob "live from alice"
    # Help opens and closes.
    keys bob F1
    wait_screen bob "scroll the conversation"
    keys bob Escape
    keys bob C-x C-c
    wait_screen bob "[exit 0]"
    stop bob
}

t_recover() {
    # A new device of alice's reads the old history from the key backup.
    local out
    out=$(tm alice-2 login "$HS" --method password --user alice --no-open 2>&1) || fail "$out"
    out=$(TRUEMATRIX_INSECURE_RECOVERY_KEY="$RECOVERY_KEY" tm alice-2 encryption recover 2>&1) ||
        fail "$out"
    out=$(tm alice-2 encryption status 2>&1) || fail "$out"
    expect "verified" "$out"
    out=$(history alice-2 "E2E room" 10)
    expect "hello **bob**" "$out"
}

t_verify() {
    # Emoji verification between two devices, both answering yes. The new
    # device asks, a verified one accepts.
    tm alice-3 login "$HS" --method password --user alice --no-open >/dev/null 2>&1 ||
        fail "logging in alice-3"
    local out
    out=$(tm alice verify 2>&1) && fail "verify on a verified device should explain: $out"
    expect "already verified" "$out"
    start v-old alice verify --wait
    wait_screen v-old "Waiting for a verification request"
    start v-new alice-3 verify
    wait_screen v-old "Accept? [y/N]"
    keys v-old y Enter
    wait_screen v-new "Do they match?"
    wait_screen v-old "Do they match?"
    keys v-new y Enter
    keys v-old y Enter
    wait_screen v-new "Verified."
    wait_screen v-old "Verified."
    stop v-new
    stop v-old
    out=$(tm alice-3 encryption status 2>&1) || fail "$out"
    expect "verified" "$out"
}

t_passphrase() {
    local out
    out=$(TRUEMATRIX_INSECURE_PASSPHRASE=wrong "$BIN" --data-dir "$WORK/alice" whoami 2>&1) &&
        fail "a wrong passphrase was accepted: $out"
    expect "passphrase" "$out"
    refute "panicked" "$out"
}

t_resize() {
    # Tiny and odd sizes must not crash the interface.
    start rs alice
    wait_screen rs "E2E room"
    keys rs M-1
    for size in "20 5" "1 1" "45 12" "3 40" "120 35"; do
        tmux resize-window -t rs -x "${size% *}" -y "${size#* }"
        sleep 0.7
        refute "[exit" "$(screen rs)"
    done
    keys rs F1
    tmux resize-window -t rs -x 30 -y 8
    sleep 0.7
    tmux resize-window -t rs -x 120 -y 35
    keys rs Escape
    wait_screen rs "E2E room"
    keys rs C-x C-c
    wait_screen rs "[exit 0]"
    stop rs
}

t_hangup() {
    # Closing the terminal window ends truematrix (and frees the account).
    start hup alice
    wait_screen hup "E2E room"
    stop hup
    local deadline=$((SECONDS + 10)) out
    until out=$(tm alice whoami 2>&1); do
        ((SECONDS < deadline)) || fail "still locked 10 s after the terminal closed: $out"
        sleep 0.5
    done
}

t_revoked() {
    # This device gets deleted from another session: say so, don't spin.
    local token dev out
    token=$(curl -fsS -X POST "$HS/_matrix/client/v3/login" -d '{"type":"m.login.password",
        "identifier":{"type":"m.id.user","user":"alice"},"password":"pw-alice"}' | jq -r .access_token)
    out=$(tm alice-2 whoami 2>&1) || fail "$out"
    dev=$(awk '/^device:/ {print $2}' <<<"$out")
    curl -sS -X POST -H "Authorization: Bearer $token" "$HS/_matrix/client/v3/delete_devices" \
        -d "{\"devices\":[\"$dev\"],\"auth\":{\"type\":\"m.login.password\",
        \"identifier\":{\"type\":\"m.id.user\",\"user\":\"alice\"},\"password\":\"pw-alice\"}}" >/dev/null
    out=$(timeout 60 env TRUEMATRIX_INSECURE_PASSPHRASE=pp-alice-2 "$BIN" --data-dir "$WORK/alice-2" rooms 2>&1) &&
        fail "rooms worked on a deleted device: $out"
    note "$(head -n 3 <<<"$out")"
    expect "log in again" "$out"
    start rv alice-2
    wait_screen rv "log in again" 60
    stop rv
}

t_corrupt() {
    # A damaged local database: a clear error, not a crash.
    local f out
    f=$(find "$WORK/alice-3/store" -name '*.sqlite3' | head -n 1)
    [[ -n $f ]] || fail "no database found under $WORK/alice-3/store: $(ls -R "$WORK/alice-3")"
    head -c 4096 /dev/urandom >"$f"
    out=$(timeout 60 env TRUEMATRIX_INSECURE_PASSPHRASE=pp-alice-3 "$BIN" --data-dir "$WORK/alice-3" rooms 2>&1) &&
        fail "worked with a damaged database: $out"
    note "$(head -n 3 <<<"$out")"
    refute "panicked" "$out"
    expect "truematrix logout" "$out"
    # ...and logging out still clears the way for a new login.
    out=$(tm alice-3 logout 2>&1) || fail "logout with a damaged database: $out"
    out=$(tm alice-3 login "$HS" --method password --user alice --no-open 2>&1) || fail "$out"
}

t_keyring() {
    # A real Secret Service (gnome-keyring) on a private session bus.
    local bus out
    bus=$(dbus-daemon --session --fork --print-address) || fail "starting a session bus"
    export DBUS_SESSION_BUS_ADDRESS=$bus
    echo -n "keyring-pw" | gnome-keyring-daemon --unlock --components=secrets >/dev/null ||
        fail "starting gnome-keyring"
    register carol >/dev/null || fail "registering carol"
    register dave >/dev/null || fail "registering dave"
    # kr ACCOUNT ARGS...: no passphrase in the environment, no terminal.
    kr() {
        local who=$1
        shift
        TRUEMATRIX_INSECURE_PASSWORD="pw-$who" "$BIN" --data-dir "$WORK/$who" "$@" </dev/null
    }

    # A new login with a keyring around: no passphrase at all.
    out=$(kr carol login "$HS" --method password --user carol --no-open 2>&1) || fail "$out"
    expect "no passphrase to type" "$out"
    out=$(kr carol whoami 2>&1) || fail "$out"
    expect "@carol:localhost" "$out"
    out=$(kr carol keyring 2>&1) || fail "$out"
    expect "generated" "$out"
    out=$(kr carol keyring forget 2>&1) && fail "forgot the only copy of a generated key: $out"
    expect "no passphrase to fall back to" "$out"
    # Without the keyring (no session bus), say why instead of prompting.
    out=$(DBUS_SESSION_BUS_ADDRESS= kr carol whoami 2>&1) && fail "worked without a keyring: $out"
    expect "isn't available here" "$out"

    # A passphrase account can have its passphrase remembered, then forgotten.
    out=$(TRUEMATRIX_INSECURE_PASSPHRASE=pp-dave \
        kr dave login "$HS" --method password --user dave --no-open --no-keyring 2>&1) || fail "$out"
    out=$(TRUEMATRIX_INSECURE_PASSPHRASE=wrong kr dave keyring remember 2>&1) &&
        fail "remembered a wrong passphrase: $out"
    out=$(TRUEMATRIX_INSECURE_PASSPHRASE=pp-dave kr dave keyring remember 2>&1) || fail "$out"
    out=$(kr dave whoami 2>&1) || fail "the remembered passphrase wasn't used: $out"
    expect "@dave:localhost" "$out"
    out=$(kr dave keyring forget 2>&1) || fail "$out"
    out=$(kr dave whoami 2>&1) && fail "still unlocked by the keyring after forget: $out"
    out=$(TRUEMATRIX_INSECURE_PASSPHRASE=pp-dave kr dave whoami 2>&1) || fail "$out"

    # Logging out removes the keyring entry.
    out=$(kr carol logout 2>&1) || fail "$out"
    [[ ! -e $WORK/carol/keyring ]] || fail "keyring marker left after logout"
    out=$(kr carol login "$HS" --method password --user carol --no-open 2>&1) || fail "$out"
    out=$(kr carol whoami 2>&1) || fail "$out"
    unset DBUS_SESSION_BUS_ADDRESS
}

t_logout() {
    local out
    out=$(tm bob logout 2>&1) || fail "$out"
    [[ ! -e $WORK/bob/session.json ]] || fail "session file left behind"
    out=$(tm bob whoami 2>&1) && fail "whoami worked after logout: $out"
    true
}

ALL=(server login lock setup room message names refresh tui recover verify
    passphrase resize hangup revoked corrupt keyring logout)

# ------------------------------------------------------------------- main

for _ in $(seq 1 60); do
    curl -fsS "$HS/_matrix/client/versions" >/dev/null 2>&1 && break
    sleep 0.5
done
curl -fsS "$HS/_matrix/client/versions" >/dev/null || {
    echo "the test server didn't start" >&2
    exit 1
}

wanted=("$@")
((${#wanted[@]})) || wanted=("${ALL[@]}")
# Run every test up to the last one asked for (later ones need earlier state),
# reporting only on those asked for.
last=0
for i in "${!ALL[@]}"; do
    for w in "${wanted[@]}"; do [[ ${ALL[$i]} == "$w" ]] && last=$i; done
done
for w in "${wanted[@]}"; do
    [[ " ${ALL[*]} " == *" $w "* ]] || {
        echo "no test named $w (tests: ${ALL[*]})" >&2
        exit 2
    }
done

start_all=$SECONDS
for t in "${ALL[@]:0:$((last + 1))}"; do
    CURRENT=$t
    t0=$SECONDS
    "t_$t"
    echo "${GREEN}ok${RESET}   $t ${DIM}($((SECONDS - t0)) s)${RESET}"
done
tmux kill-server 2>/dev/null || true
[[ -n ${E2E_KEEP:-} ]] || rm -rf "$WORK"
echo "${BOLD}all passed${RESET} in $((SECONDS - start_all)) s"
