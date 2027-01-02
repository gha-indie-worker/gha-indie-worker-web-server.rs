# gha-indie-worker-web-server.rs

Rust web server (Axum/Maud/HTMX). Four API avenues live in `src/transport`.

`server::startup_plan` is the pure effect boundary. It validates immutable
configuration and derives non-sensitive backend capabilities before `run`
produces output; database connection strings never enter the printable plan.

`GET /api/runs` serves the JSON file named by `GHA_INDIE_WORKER_STATUS_FILE`,
read again on each request. It returns 503 when the file is not set, missing,
larger than 1 MiB or not valid JSON.
The page `/status` shows that list.

Main settings, all environment variables:

- `GHA_INDIE_WORKER_WEB_BIND`: the address to listen on, by default `127.0.0.1:8081`.
- `GHA_INDIE_WORKER_API_HTTP_BASE`: the address of the API server. Without it, the
  dashboard reports the API as not configured.
- `GHA_INDIE_WORKER_STATUS_FILE`: see above.
- `SHARED_AUTH_BASE`: the address of the login service, for example
  `https://auth.indiebuild.dev`. Pages under `/app` open only if its
  `/auth/verify` confirms the visitor's session. Without this setting, nobody can open them.
  It must use `https`, except for a login service on the same computer.
- `GHA_INDIE_WORKER_SESSION_COOKIE_NAME`: the login service's session cookie, the same
  value as its `AUTH_SESSION_COOKIE_NAME`. Without it, only an `Authorization: Bearer`
  header is accepted.
- `GHA_INDIE_WORKER_SIGN_IN_PREFIX`: the path on this site that a proxy forwards to the
  login service, for example `/shared-auth`, the same value as its
  `AUTH_BROWSER_PUBLIC_PREFIX`. Use `/` if the proxy forwards `/auth/browser/` itself
  and that setting is empty. Without it, the sign-in button says that sign-in is not available.

`/healthz` and `/readyz` answer 200 while the server is running. They do not check
the API server.

## Finished builds

The workflow "Build program and receipt" builds the server for Linux (x86-64 and
ARM) and macOS (Apple silicon). Each download holds the program and an
`indiebuild.artifact.v1` receipt: its hash, size, computer type and commit.
Bretelle can check and run it without building it again:

```sh
gh run download <run-id> -n gha-indie-worker-web-server-aarch64-apple-darwin -D my-app/dist
```

```toml
# my-app/bretelle.toml
port = 18091
health_path = "/readyz"

[app]
receipt = "dist/gha-indie-worker-web-server.json"

[app.env]
GHA_INDIE_WORKER_WEB_BIND = "127.0.0.1:{port}"
```

Receipts are not signed. They show that the program is the one described, not
who built it. Downloads are kept for 14 days.

<!-- org sweep last-pusher reset PR #7 -->

<!-- org sweep last-pusher reset PR #18 -->
