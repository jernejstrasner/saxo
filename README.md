# saxo

Read-only Saxo OpenAPI CLI for macOS. **LIVE is the default for every command**,
including login, status, and logout. Starting with v0.3.0, add `--demo` to any
existing scripts that relied on the old SIM default. Explicit `--live` still
works. The two flags are mutually exclusive.

The CLI only sends GET requests to portfolio and history endpoints. The only
POST requests exchange authorization codes or refresh tokens with Saxo.
Choose read-only permissions in Saxo when available. The CLI cannot change
permissions already granted to your app.

## Connect an app

In [Saxo Apps](https://www.developer.saxo/openapi/appmanagement), check your
LIVE app's grant type and registered redirect. The defaults are Authorization
Code with an app secret and `http://localhost:8080/` (including the trailing slash).

```sh
saxo login
saxo status
saxo accounts
saxo portfolio
```

Enter your **app key** and **app secret** in the terminal at the hidden
prompts. Use the corresponding account in your browser. The browser sends the code
to a temporary listener on 127.0.0.1. Return to the terminal to check that
the token exchange completed. The listener times out after five minutes.

- If Saxo reports that the redirect URI is unregistered, press Ctrl+C and retry
  with the exact URL listed for your app. For example, use
  `saxo login --redirect http://localhost:8080` if the portal omits the final slash.
  After a successful login, `saxo login` reuses the saved redirect.
- If the port is busy, stop the conflicting service or register another local
  redirect and pass it with `--redirect`.
- For a PKCE app, use `saxo login --setup --pkce --redirect http://localhost/callback`
  with your registered path. The CLI selects a free port for a portless PKCE URL.
- To switch apps or replace credentials, run `saxo login --setup`.
- A 24-hour developer token is unnecessary for these flows.

## Query

```sh
saxo balances
saxo positions
saxo orders
saxo transactions --from 2026-01-01 --to 2026-01-31
saxo performance --from 2026-01-01
saxo portfolio --json
saxo accounts --json | jq '.[].AccountId'
```

Balances are consolidated across the client. Positions are individual lots.
The table shows Saxo's trade P/L and instrument currency. An em dash means a
field was absent or null. Check price delays and data access before using quotes.
`transactions` and `performance` default to the last 30 UTC dates ending today. Saxo may
have limited history, reporting, or price data in SIM.

For raw queries, JSON output contains the full returned records, which may include personal or
financial information. Collections are arrays with pages merged. The CLI
follows Saxo's next-page link when present. If a full 100-row page lacks a
link, it requests the next offset with the same filters. An incomplete count
or repeated page causes an error instead of returning partial results.

Portfolio is an object with `balances` and `positions` from two sequential requests.
Status describes local credentials and expiry. Use `saxo accounts` to check
the actual connection.

## Return history and benchmark

```sh
saxo history
saxo history --all
saxo benchmark --from 2025-01-01 --to 2025-12-31
saxo history --ytd --daily --json | jq '.daily[-5:]'
```

`benchmark` is an alias for `history`. Both compare your time-weighted return with
the benchmark supplied by Saxo for your client. The default is January 1 through
the latest available date. With only `--to`, the period starts on January 1 of
that year. Use `--all` for the full history. The existing `performance` command
still returns the separate Saxo trade summary.

- Rows show returns within the requested period. The first and last years
  may be partial. Each year is rebased to the last observation of the previous
  year. Gaps are portfolio minus benchmark in percentage points.
- Drawdowns measure declines from the highest cumulative return so far within
  the query, including the starting baseline. Annualized returns are geometric,
  using 365.25 days per year for at least 365 calendar days of observations.
- Missing observations appear as an em dash or JSON null. If the year-end or
  baseline dates differ, the gap is omitted. Daily rows are cumulative from
  the query start and use the union of published dates without filling gaps.
- In JSON, returns and drawdowns are fractions (0.05 means 5%). Only `gap_pp`
  is in percentage points. Account values and net transfers use the client's
  base currency. Net transfers show the final cumulative value from Saxo.
  The daily observations are included only with `--daily`.

See the [Saxo performance guide](https://www.developer.saxo/openapi/learn/performance).

## Sessions

The CLI saves credentials and tokens in the macOS login Keychain under
`saxo-cli.openapi`, separately for SIM and LIVE. It refreshes tokens on demand
when nearing expiry or after a 401. Once the refresh token expires, run
`saxo login` again. No background process keeps a session alive.

`saxo logout` removes local credentials and tokens for the selected environment.
This leaves the browser session and Saxo application registration intact.
If a sandbox blocks Keychain queries, use a regular macOS terminal.

LIVE requires a [separate approved app](https://www.developer.saxo/openapi/learn/direct-clients-request-for-openapi-application-credentials-for-the-live-environ).
Use `saxo login` with that app's credentials. For simulation, use your SIM
app's credentials and pass `--demo` on every command. There is no automatic
fallback between environments.

```sh
saxo --demo login
saxo --demo status
saxo portfolio --demo
```

`saxo logout` removes the LIVE entry. `saxo --demo logout` removes the SIM entry.

## Build and test

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
mkdir -p "$HOME/.local/bin"
install -m 755 target/release/saxo "$HOME/.local/bin/saxo"
```

Tests use fixtures and a loopback callback. Run
`cargo test --locked keychain_round_trip -- --ignored` for the optional macOS
Keychain test. It writes and removes a random test entry.

Saxo reference guides cover [Authorization Code](https://www.developer.saxo/openapi/learn/oauth-authorization-code-grant),
[PKCE](https://www.developer.saxo/openapi/learn/oauth-authorization-code-grant-pkce)
and [SIM and LIVE](https://www.developer.saxo/openapi/learn/environments).
