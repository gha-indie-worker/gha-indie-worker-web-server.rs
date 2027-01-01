# gha-indie-worker-web-server.rs

Rust web server (Axum/Maud/HTMX). Four API avenues live in `src/transport`.

`server::startup_plan` is the pure effect boundary. It validates immutable
configuration and derives non-sensitive backend capabilities before `run`
produces output; database connection strings never enter the printable plan.

`GET /api/runs` serves the JSON file named by `GHA_INDIE_WORKER_STATUS_FILE`,
read again on each request. It returns 503 when the file is not set, missing,
larger than 1 MiB or not valid JSON.
The page `/status` shows that list.

<!-- org sweep last-pusher reset PR #7 -->

<!-- org sweep last-pusher reset PR #18 -->
