# truematrix

A terminal Matrix client: one static Linux executable, a full-screen TUI,
end-to-end encryption.

Status: early development. Login, encrypted messaging and session handling
work from the command line; the full-screen interface is next.

## Usage

```sh
truematrix login example.org        # OAuth device code (preferred) or password
truematrix rooms
truematrix join '#room:example.org'
truematrix send 'Room name' 'Hello **world**'    # markdown
truematrix tail '#room:example.org' -n 50        # history, then follow (Ctrl-C)
truematrix whoami
truematrix logout                   # removes the device and all local data
truematrix server-info example.org  # what a server supports
```

A passphrase is asked at every start: it encrypts the login session and all
local data (`$XDG_DATA_HOME/truematrix`, or `--data-dir`). Forgetting it means
logging in again as a new device.

Only one truematrix process can use an account at a time: two would corrupt
encryption state and race token refreshes.

For scripts and tests only, `TRUEMATRIX_INSECURE_PASSPHRASE` and
`TRUEMATRIX_INSECURE_PASSWORD` skip the prompts (anything that can read the
process environment can read them).

## Building

Everything happens inside podman; the host needs only `podman` and `bash`.

```sh
./dev build            # static musl binary -> target/x86_64-unknown-linux-musl/release/truematrix
./dev cargo build      # debug build (faster) -> target/x86_64-unknown-linux-musl/debug/truematrix
./dev check            # rustfmt, clippy, cargo-deny (licenses, advisories)
./dev test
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
