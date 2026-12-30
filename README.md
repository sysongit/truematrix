# truematrix

A Matrix client for the terminal and the desktop: one Linux executable with
a full-screen TUI and a window that works the same way, end-to-end
encryption.

Status: early development. Login, encrypted messaging, the room list and
timeline, device verification, recovery key and key backup work; replies,
reactions, threads and media are next.

## Download

Linux x86-64, glibc 2.36 or newer:

- the latest build of main:
  [truematrix](https://github.com/sysongit/truematrix/releases/download/nightly/truematrix)
  ([checksum](https://github.com/sysongit/truematrix/releases/download/nightly/truematrix.sha256))
- versions: [releases](https://github.com/sysongit/truematrix/releases)

```sh
curl -LO https://github.com/sysongit/truematrix/releases/download/nightly/truematrix
chmod +x truematrix
```

A version is released by pushing its tag: `git tag v0.1.0 && git push --tags`.

## Usage

```sh
truematrix login example.org        # OAuth device code (preferred) or password; then opens the interface
                                    # (just running `truematrix` the first time asks for the server too)
truematrix                          # the window if there's a display, else the terminal interface
truematrix --tui                    # the terminal interface (--gui: the window)
```

In the interface (F1 shows this too):

| Keys | |
|---|---|
| Enter / M-Enter, C-j | send / new line |
| C-x b | switch room (type to filter) |
| M-p, M-n, M-1 … M-0 | previous, next, n-th room |
| PageUp, PageDown (M-v, C-v) | scroll; C-g jumps back to the newest |
| M-↑, M-↓ | select a message, then: `r` reply, `e` edit, `d` delete, `+` 👍, `a` other reaction (emoji or `:shortcode:`), `i` details, `c` (or `y`, `M-w`) copy its text, `s` save attachment, `o` open attachment, `t` thread, Esc done |
| C-g | stop replying or editing |
| C-a C-e C-b C-f M-b M-f | move |
| C-d C-k C-u C-w M-d C-y C-/ | delete, kill, yank, undo |
| ↑ ↓ | lines, then history of sent messages |
| C-x s | show only the rooms of one space, or of one bridged network |
| C-x e | encryption: set up, recovery key, verify this device |
| C-x C-c | quit |

Messages are markdown. Formatting from others (and yours) is shown: bold,
italic, underline, strikethrough, code and code blocks, links (with where
they go when the text says otherwise), headings, quotes, lists, colours;
spoilers stay hidden as ▒▒▒ (copy the message to read one).

Emoji: type `:` and a couple of letters of a shortcode (`:ta`) and matching
emoji pop up; ↑ ↓ to choose, Tab or Enter to put it in, Esc to close. A
whole `:shortcode:` turns into its emoji as you type the closing colon.
Shortcodes are GitHub's, as on Slack and Element (`:+1:`, `:tada:`,
`:joy:`…).

Commands:

| Command | |
|---|---|
| `/me text` | action |
| `/join [#room:server]` | join a room, or accept the invite you're looking at |
| `/leave` | leave (asks first), or decline an invite |
| `/dm @user:server` | direct message (encrypted; reuses an existing one) |
| `/create name` | new private, encrypted room |
| `/invite @user:server` | invite someone to this room |
| `/upload path` | send a file (as a reply when replying) |
| `/nick @user:server [name]` | your own name for someone (`n` on a selected message too) |
| `/label [name]` | your own name for this room |
| `/export` | save the room's history as markdown in your downloads: a heading per day, then `(14:32) Jane: message` |
| `/verify` | verify this device with another of yours |
| `/verify @user:server` | verify someone else (in your direct messages with them) |
| `/encryption` | the encryption panel (`C-x e`) |
| `//text` | send text starting with a slash |

Attachments: `s` saves to your downloads folder (never overwriting), `o`
opens with the default application (asking first for file types that can
run programs). Images get an inline preview: coloured character art from
libcaca's `img2txt` when it's installed; otherwise kitty, sixel or iTerm2
graphics when the terminal supports them, coloured half blocks if not.
`--images caca|graphics|halfblocks|off` (or `TRUEMATRIX_IMAGES`) picks one.
Inside tmux, graphics need `set -g allow-passthrough on`. `v` on an image
shows it full screen in libcaca's `cacaview` (in the terminal; set
`CACA_DRIVER=x11` for a window); quit it with `q` to come back.

Threads: replies in a thread stay out of the room's timeline; the message
that started it shows the number of replies and the latest one. `t` on a
message opens its thread (or starts one), and what you send there goes into
the thread; `C-g` goes back to the room.

Bridges: rooms bridged to another network (Instagram, WhatsApp, Telegram…,
as announced by the bridge's `m.bridge` event) get a dot in the network's
colour in the room list and "via …" in the header, and `C-x s` can show
only one network's rooms, or only plain Matrix rooms.

Mouse: the wheel scrolls, clicking a room opens it, clicking a message
selects it (then use the message keys). While the mouse is in use, most
terminals select text with Shift held down; `--no-mouse` (or
`TRUEMATRIX_NO_MOUSE=1`) turns it off.

The line above the composer shows who's typing. Under a message: its
reactions (yours highlighted). Marks sit in the gutter, left of the bar,
so the text stays clean: ✓ once your message is sent and ✓✓ once someone
has read it (… while sending, ✗ if it failed); `i` on a message lists who
has read up to it.
Logs go to `truematrix.log` in the data directory.

Command-line tools, for scripting and debugging:

```sh
truematrix rooms
truematrix join '#room:example.org'
truematrix send 'Room name' 'Hello **world**'    # markdown
truematrix tail '#room:example.org' -n 50        # history, then follow (Ctrl-C)
truematrix tail '#room:example.org' --no-follow  # history only, for scripts
truematrix export 'Room name' -o chat.md          # whole history as markdown
truematrix export 'Room name' --since 2026-12-01  # (to the terminal)
truematrix encryption               # status
truematrix encryption setup         # first device: identity + recovery key
truematrix encryption recover       # new device: verify with the recovery key
truematrix verify [--wait]          # verify with another device (emoji)
truematrix whoami
truematrix logout                   # removes the device and all local data
truematrix server-info example.org  # what a server supports
```

### Encryption

The first time you use an account that never had end-to-end encryption set
up, set it up (`C-x e`, then `s`): you get a **recovery key** to store in a
password manager. On every new device, either enter the recovery key or
verify the device with one you already have (emoji comparison, started from
either device). Either way the new device becomes trusted by others and
reads your history from the server-side key backup.

Gutter marks for trust: `!` (with the reason after the text) means the
sender's device or identity can't be trusted (possible impersonation); a
faint `?` means the key came from the backup (`i` on the message says so),
so the sender can't be proven, which is normal for history restored on a new
device; `b`, in the network's colour, means the bridge encrypted it, which
is how bridges (Instagram, WhatsApp…) work: they encrypt everyone's
messages with their bot's device. Outside bridged rooms that same case is a
`!`.

The login session and all local data (`$XDG_DATA_HOME/truematrix`, or
`--data-dir`) are encrypted. With a system keyring (GNOME Keyring, KWallet,
KeePassXC: anything offering the Secret Service), login generates a random key
and keeps it there: nothing to type. Without one, or with `login
--no-keyring`, you choose a passphrase and type it at every start;
`truematrix keyring remember` saves it in the keyring later (typing it still
works where the keyring can't be reached, over SSH for example), `keyring
forget` removes it, `keyring` shows which is used. A generated key exists only
in the keyring: losing it means logging in again as a new device (your
recovery key brings the history back), as does forgetting a passphrase.

If the local data gets damaged, `truematrix logout` still removes it, so you
can log in again.

Only one truematrix process can use an account at a time: two would corrupt
encryption state and race token refreshes.

For scripts and tests only, `TRUEMATRIX_INSECURE_PASSPHRASE` and
`TRUEMATRIX_INSECURE_PASSWORD` skip the prompts (anything that can read the
process environment can read them).

### The window

The same interface and keys as in the terminal (F1), and everything also
works with the mouse: hover a message for what can be done with it, click a
key hint to press it, drop a file to send it (on X11). The first login still happens
in a terminal.

It's drawn with OpenGL (3.3, or ES 3.0), and by the processor where there's
no GPU; the log says which. libwayland or libX11, libxkbcommon and libEGL or
libGL are loaded only when the window opens, so the terminal interface runs
without them.

## Settings

`truematrix config` shows where the settings file is
(`$XDG_CONFIG_HOME/truematrix/config.toml`, or `--config`) and what's in
effect; the first time, it writes a commented example. Settings: `data-dir`,
`images` (auto, caca, graphics, halfblocks, off), `mouse`, `downloads`,
`keyring`, `interface` (auto, gui, tui), `reaction` (what `+` adds),
`high-contrast` (black and white only, in both interfaces), and for the window
`font` (messages), `font-mono` (everything else), `font-size`, `gpu`. Command-line options and `TRUEMATRIX_*` variables win over the
file; a misspelled setting is an error that names the valid ones.

## Building

Everything happens inside podman; the host needs only `podman` and `bash`.

```sh
./dev build            # debug build, ~2 s after a change -> target/x86_64-unknown-linux-gnu/debug/truematrix
./dev release          # optimized, minutes -> target/x86_64-unknown-linux-gnu/release/truematrix
./dev dist             # smallest, for publishing (~15 min) -> .../dist/truematrix
./dev check            # rustfmt, clippy, cargo-deny (licenses, advisories)
./dev test
./dev e2e              # end-to-end: a fresh throwaway server, two accounts,
                       # encryption, the interface (tmux), ~3 minutes
./dev e2e message      # up to one test (names in tests/e2e.sh)
./dev run server-info matrix.org
./dev shell            # shell inside the dev container
```

If your homeserver's public name doesn't resolve to its LAN address from your
machine (no hairpin NAT), point the container at it directly:

```sh
export TRUEMATRIX_ADD_HOSTS="matrix.example.org:192.168.1.3"
./dev run server-info matrix.example.org
```

### Local test homeserver

```sh
./dev pod up           # tuwunel on http://127.0.0.1:8008, OAuth + device grant enabled
./dev pod logs
./dev pod down         # stop (keeps data)
./dev pod reset        # stop and wipe data
```

Registration token: `truematrix-test`. Config: `container/tuwunel-test.toml`.
Access tokens live 20 seconds there, so every test run exercises token refresh.

`container/approve-device.sh <code> <user> <password>` approves a device-code
login without a browser.

## Server requirements

- Sliding sync (MSC4186, "simplified sliding sync"): Synapse, tuwunel.
- Login: OAuth 2.0 device authorization grant (preferred) or password.

See [docs/tuwunel-setup.md](docs/tuwunel-setup.md) for tuwunel configuration.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
