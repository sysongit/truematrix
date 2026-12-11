# Setting up tuwunel for truematrix

truematrix logs in with the OAuth 2.0 **device authorization grant**: it shows a
URL and a short code, and you approve the login in any browser. Your password
never goes through the client. Tuwunel ships the OAuth server; it only has to
be turned on.

Tested against tuwunel 2.1.0. Check your version's `tuwunel-example.toml` if
a key is rejected: the config layout has moved between releases.

## `tuwunel.toml`

```toml
[global]
server_name = "example.org"
# Optional: tuwunel appends " 💕" to new users' display names by default.
new_user_displayname_suffix = ""

[global.authentication.oidc]
# Let the built-in OAuth server authenticate against tuwunel's own accounts.
native_auth = true
# Keep the default (true): every new client shows an approve/deny page naming
# the client. Turning it off lets anyone who can register an OAuth client
# phish a sign-in link.
require_client_approval = true
# Optional: throttle the OAuth endpoints per IP (token bucket).
rc_per_second = 1
rc_burst_count = 10

[global.well_known]
# Required: this becomes the OAuth issuer. Must be the public HTTPS URL that
# clients reach the client-server API on.
client = "https://matrix.example.org"
# server = "matrix.example.org:443"   # if you also delegate federation
```

Then restart tuwunel.

## Caddy

Caddy has to serve the discovery documents and the OAuth endpoints, not
just `/_matrix`. The simplest choice is to proxy the whole Matrix host:

```caddyfile
matrix.example.org {
    reverse_proxy 127.0.0.1:8008
}
```

If `server_name` is the bare domain (`example.org`) and Matrix lives on a
subdomain, the bare domain must serve `/.well-known/matrix/*`. Tuwunel
generates them from `[global.well_known]`, so proxy them through:

```caddyfile
example.org {
    handle /.well-known/matrix/* {
        reverse_proxy 127.0.0.1:8008
    }
    # ... the rest of the site
}
```

If you proxy only some paths, also include `/_tuwunel/*` and the OAuth
endpoints that `GET /_matrix/client/v1/auth_metadata` lists.

## Check it

```sh
./dev run server-info example.org
```

You should see `oauth 2.0: yes`, `device grant: yes` and a sliding sync
version.
