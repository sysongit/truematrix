# truematrix

A Matrix client for Linux. One executable gives you a window when you're on
a desktop and a full-screen terminal interface when you're not, both with
the same emacs-style keys. End-to-end encryption works out of the box.

![The window](docs/window.png)

It's early days: chatting, encryption, verification, replies, reactions,
threads and attachments all work, but expect rough edges.

## Install

Linux x86-64 with glibc 2.36 or newer. Grab the latest build of `main`:

```sh
curl -LO https://github.com/sysongit/truematrix/releases/download/nightly/truematrix
chmod +x truematrix
```

or a version from the [releases](https://github.com/sysongit/truematrix/releases).

## Getting started

```sh
truematrix login example.org    # then opens the interface
truematrix                      # next time
```

Login uses the server's OAuth device flow when it has one, a password
otherwise. Your server needs sliding sync (Synapse and tuwunel have it).

`truematrix` opens a window if there's a display and the terminal interface
if there isn't; `--gui` and `--tui` pick one. The first login always happens
in a terminal.

![The terminal interface](docs/terminal.png)

## Keys

F1 shows all of them. The ones you'll use most:

| Keys | |
|---|---|
| Enter, M-Enter | send, new line |
| C-x b | switch room (type to filter) |
| M-p, M-n, M-1 … M-0 | previous, next, n-th room |
| PageUp, PageDown | scroll; C-g jumps back to the newest |
| M-↑, M-↓ | select a message |
| C-x s | only show rooms from one space or bridged network |
| C-x e | encryption |
| C-x C-c | quit |

On a selected message: `r` reply, `t` thread, `e` edit, `d` delete, `+`
react 👍, `a` react with something else, `c` copy, `s` save or `o` open its
attachment, `v` view an image, `i` details, Esc to stop. The composer has
the usual emacs editing keys, and ↑ goes back through what you sent.

In the window everything also works with the mouse: hover a message for its
actions, click any key hint in the status bar to press it, drop a file to
send it (X11 only for now).

Messages are markdown. Type `:` and a few letters for emoji (`:ta` → 🌮 🎉
…).

## Commands

| | |
|---|---|
| `/me text` | an action |
| `/join #room:server` | join a room, or accept the invite you're looking at |
| `/leave` | leave, or decline an invite |
| `/dm @user:server` | direct message |
| `/create name` | new private, encrypted room |
| `/invite @user:server` | invite someone |
| `/upload path` | send a file |
| `/nick @user:server name` | your own name for someone |
| `/label name` | your own name for this room |
| `/export` | save the room's history as markdown |
| `/verify [@user:server]` | verify this device, or someone else |

## Encryption

The first time, set encryption up with `C-x e` and keep the recovery key it
gives you somewhere safe. On every new device, enter that key or verify from
a device you already have (emoji comparison). Either way the new device can
read your history.

Marks next to messages: ✓ sent, ✓✓ read, `!` the sender can't be trusted
(the reason follows the message), a faint `?` restored from backup so the
sender can't be proven, which is normal for old history on a new device,
`b` encrypted by a bridge.

Everything stored locally is encrypted, with a key kept in your system
keyring (GNOME Keyring, KWallet, KeePassXC…). Without a keyring you choose a
passphrase instead and type it at each start. `truematrix keyring` switches
between the two.

## Settings

`truematrix config` shows where the settings file is and writes a commented
example the first time. For instance:

```toml
interface = "gui"          # or "tui"; default: a window when there's a display
reaction = "🎉"            # what + adds
high-contrast = true       # black and white only, in both interfaces
font = "Inter"             # messages in the window; default: the desktop's
font-mono = "Iosevka"      # everything else in the window
font-size = 13
scale = 2                  # the window on a HiDPI screen; C-+ C-- C-0 change it
images = "halfblocks"      # in the terminal: caca, graphics, halfblocks, off
```

## From scripts

```sh
truematrix rooms
truematrix send 'weekend hike' 'see you at **8:15**'
truematrix tail 'weekend hike'              # history, then follows
truematrix export 'weekend hike' -o hike.md
truematrix encryption                       # status
```

`truematrix help` lists the rest.

## Building

Everything builds and runs in podman: the host needs only `podman` and
`bash`.

```sh
./dev build      # debug build, seconds
./dev release    # optimized build
./dev check      # rustfmt, clippy, cargo-deny
./dev test
./dev e2e        # end-to-end tests against a throwaway server, ~4 minutes
./dev pod up     # a local tuwunel test server on 127.0.0.1:8008
```

Binaries end up in `target/x86_64-unknown-linux-gnu/`. Pushing to `main`
updates the nightly build; pushing a `v*` tag publishes a release.

[docs/tuwunel-setup.md](docs/tuwunel-setup.md) covers running tuwunel.

## License

GPL-3.0-or-later.
