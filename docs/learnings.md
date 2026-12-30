# Playzoid-Server — Learnings

Per-task learnings: what worked, what bit, what to do differently.

- Route registration order matters in actix: a `projects` scope that captures
  `/v1/projects/{id}` shadows a sibling `/v1/projects/{id}/tidetable` route and
  returns 404. Register the more specific scope first.
- Windows `cargo test` can fail with LNK1207 "incompatible PDB format" after a
  toolchain change. Delete the stale `target/debug/deps/*.pdb` for that test
  binary and rebuild; it is build output, not source.
- Clippy `nonminimal_bool` fails on `src/services/connections/discord.rs:429`
  on main. It is pre-existing and not part of the tidetable work.
One `## X.Y.Z — Title` section per task, newest first. Keep entries short —
bullets over prose. Read the last few sections before starting a similar task.

## 0.3.14 — WS subaccount participant grouping

- Group keys derive server-side from the ticketed alias only
  (`SELECT parent_account_id … WHERE status <> 'deleted'`); never accept a
  group/parent from the client. Grouping is a DB lookup on connect, best-effort:
  missing pool / unknown alias / lookup error → per-alias identity, and the
  connection still proceeds.
- Rekey membership to `channel → group → alias → conn_key` and widen the
  reverse index to `conn_key → (channel, group, alias)`. The alias must live in
  the reverse index, otherwise the group's last-conn `player-left` cannot name
  *which* alias departed. Learning a new dimension of the same hub pattern.
- Group-level leaf-ness ≠ alias-level: a group is a participant until its *last
  conn across all its aliases* leaves. Multi-alias groups (parent + subaccount)
  need the same refcount discipline one level up.
- `Option<web::Data<MySqlPool>>` is the actix idiom for a DB pool that may be
  absent (degraded mode); `web::Data<T>` alone makes the handler 500. Existing
  no-pool integration tests double as the extractor's regression guard.
- Identifier widening: `players.id` is BIGINT UNSIGNED — decode `u64` (matches
  `entities::Player`), widen to `i64` at the socket layer, never bind an i64
  into an unsigned column where types could mismatch.
- Keep broadcast envelopes Talo-verified: surface the parent relationship as an
  *additive* optional field in a request-side response (`identify.success`),
  never as a change to the verified fan-out shapes.

## 0.3.12 — WS channel join/leave

- Upstream Talo has no `v1.channels.join`/`leave` request token — membership is
  HTTP-driven and sockets only get the `player-joined`/`player-left` fan-out.
  Mirroring the response side exactly and adding socket requests as a
  documented extension beats inventing an envelope shape. Keep the deviation
  visible in memory.md + PR body for the reviewer.
- A `join` with multiple connections per alias is a pure registry add — no
  broadcast. Only the alias's *first* conn (join) and *last* conn (leave) are
  transitions. Cost the same refcount discipline as presence.
- Keep a reverse `conn_key → memberships` index or `LeaveAllChannels` on
  disconnect is O(all channels); with it, it's O(that conn's channels).
- Fan-out ordering matters: remove the departed conn's recipient *before*
  broadcasting `player-left`, or the leaver receives its own obituary.
- `meta.reason` is a TS numeric enum — serialize as JSON number, not string.

## 0.3.11 — WS presence broadcast

- actix `Recipient` mailboxes give no ack — test hub broadcasts by polling an
  `Arc<Mutex<Vec>>` that a mock actor's `Handler` appends to, with a deadline
  loop. Hub `send().await` only orders the *hub's own* handler, not the
  spawned recipients.
- Spawn process-global actors from inside the WS request context via
  `once_cell::Lazy<Addr<…>>::new(|| Actor::new().start())` — the arbiter that
  first touches the `Lazy` lives for the system lifetime, so no `main.rs`
  wiring is needed for a single-process hub.
- Keep side effects out of the actor plumbing: `process_text_frame(&mut self)
  -> (Vec<Value>, bool)` + `leave_presence() -> Option<…>` mean the
  join/leave decisions are unit-testable without a live websocket.
- A second connection to an already-online alias is **not** a transition — no
  broadcast fires, not even to the new socket. Test that, don't assert a dup
  online event.

## 0.3.4 — PUT leaderboard entry

- MySQL returns `COUNT(*)` as signed BIGINT — decode into `i64`, not `u64`,
  or sqlx raises `ColumnDecode`. Same applies to any aggregate on the wire.
- Order HTTP-layer guards cheapest-first so status codes win predictably:
  body validation (400) → ownership (403) → pool availability (503) → DB.
- Integration tests that probe rows with `WHERE score = N` collide across
  tests sharing the dev DB — always scope by the test's unique board/player.

## 0.3.3 — POST leaderboard entry

- Enable sqlx's `json` feature before binding `serde_json::Value` to a JSON
  column — compile passes without it only if you never bind the type.
- One-entry-per-player semantics come free from the unique
  `(leaderboard_id, player_id)` constraint; map the dup error to 409 and
  point clients at PUT instead of upserting silently.
- Rank query pattern: `1 + COUNT(higher scores OR equal score with lower id)`
  keeps ranks stable across ties and pagination.

## 0.3.1/0.3.2 — Leaderboard schema + GET endpoint

- Stacked task branches (`task/A` → `task/B`) avoid conflicts when later
  tasks depend on earlier unmerged ones — but expect CHANGES.md/TODO.md merge
  conflicts on every merge-to-main; resolve top-down.
- Put ranking indexes `(leaderboard_id, score DESC)` in the initial migration,
  not as an afterthought — paginated top-score queries lean on them.

## Earlier phases

- Integration tests default to the Docker dev stack (`#[ignore]`d); run with
  `cargo test --test '*' -- --ignored` while compose is up.
- Unique usernames (`u<uuid12>`) prevent cross-run collisions on the shared
  dev database.

## 0.4.13-followup — Redis connect can hang startup (2026-10-12)

- `redis::aio::ConnectionManager::new` has **no connect timeout** by default.
  Against an unreachable Redis host (TCP blackhole, the CI case) the initial
  handshake never returns: the retry loop re-arms past its nominal
  `number_of_retries`, so the process reaches `main`'s Redis branch and then
  hangs forever. The "degraded mode" path never runs and `HttpServer::bind` is
  never reached — the server is simply dead with a healthy-looking PID.
- Symptom to recognise: process **alive but no LISTEN socket**, and the log
  stops right after the DB-pool warning (no "Starting Playzoid server"). An
  *unparseable* Redis URL does **not** reproduce it — `Client::open` fails fast
  and degraded mode works; only *unreachable* does.
- Fix: bound the handshake yourself. `services::redis::connect` wraps
  `ConnectionManager::new` in `tokio::time::timeout` (3s) and maps any failure
  to `Err(String)`, mirroring `db::build_pool`'s explicit `acquire_timeout`.
  Any dependency whose client has no default timeout must be wrapped the same
  way before it can be called "optional".
- Why it hid: the CI workflow was `workflow_dispatch`-only, so the OpenAPI job
  (which boots the server with unreachable `DATABASE_URL` **and** `REDIS_URL`)
  never ran. Re-enabling CI surfaced it immediately. A test that never executes
  is worse than no test — it certifies a broken path.
- `ConnectionManager` is not `Debug`, so `Result::expect_err` won't compile on a
  `Result<ConnectionManager, _>`. Match the result and panic in the `Ok` arm.

## 0.4.8 — Redis rate limiting

- Cloning a `ServiceRequest` for inspection then building a response from the
  clone panics: the inner `HttpRequest` lives in an `Rc`, and actix's
  `match_info_mut()` requires refcount 1. Decide the path first, then consume
  the request once (`req.into_response(...)` for 429, `service.call(req)`
  otherwise) — never clone.
- A middleware whose `call` returns `Pin<Box<dyn Future + 'static>>` cannot
  capture `&self`. Don't reach for `S: Clone`; store the service as `Arc<S>`
  (needs only `S: 'static`) and clone the `Arc` before the async block.
- `web::Data<T>` downcasts on the concrete type, generics included. A generic
  `RateLimiter<C>` in `app_data` silently mismatches the middleware's lookup —
  the middleware just never runs. Erase to `Arc<dyn WindowCounter>` (or
  similar) so the stored type is monomorphic.
- Object-safe async traits need `Pin<Box<dyn Future + Send>>` returns; to keep
  them `'static`, copy owned captures (connection clone, key string) before
  building the future.

## 0.4.9-0.4.13 — Production hardening batch

- `test::init_service` returns an opaque `impl ServiceFactory`; returning it
  from a helper as `impl` hides its `Service<Request>` impl, so `call_service`
  won't compile. Keep the `init_service(...)` call inline (macro) so the
  concrete type stays visible — `App<impl ServiceFactory<...>>` as a return
  type also works, but only if you return the un-wrapped `App`.
- `#[actix_web::test]` on a non-async fn errors "async keyword missing", and
  `use actix_web::test` shadows the builtin `#[test]` attribute (actix-web
  re-exports a `test` attribute macro). Rename the import (`test as awtest`) or
  every `#[test]` in that module breaks.
- prometheus `CounterVec`/`HistogramVec` with no label values emit NO output —
  a fresh registry renders only the plain gauges. Unit tests must record a
  sample before asserting a vec family exists.
- Live Redis rate-limit integration tests are flaky across reruns inside the
  same 60s window unless the test deletes its own bucket keys first — clean
  `rl:{class}:{ip}:{window_start}` before asserting, don't just randomise IPs.
- OpenAPI from a route table beats per-handler `#[utoipa::path]` for a large
  handler surface: one table + builder code + a drift unit test + a CI scrape
  is far less churn and still fails on drift.
- `cargo audit` gating requires curating `.cargo/audit.toml`: bump deps to
  clear what's fixable (validator 0.20 cleared idna), and ignore the rest with
  an explicit rationale so the gate stays meaningful.
- A "one row only" invariant is cheapest as a `TINYINT` column fixed to 1 with
  a `UNIQUE` key: it closes the check-then-insert race in the database instead
  of relying on the service to lock an empty table range.
- Bootstrap secrets need an explicit redacted `Debug` when they live inside a
  `#[derive(Debug)]` config tree; otherwise a single `?config` in a log line
  prints the temporary password.
- A salted hash cannot be looked up, so a one-time token needs a clear lookup
  half: `<public_id>.<secret>` lets acceptance fetch the row by public id and
  verify only the secret, while storing just the secret's hash.
- Lock the whole member set in id order before checking a "last owner" rule;
  locking the target first and then the owners opens a deadlock between two
  owner actions.
- MySQL `JSON` columns do not decode into `String` under sqlx: use
  `sqlx::types::Json<T>` or store the serialized value in `TEXT` when the code
  wants to round-trip it as a string.
- A root actix scope such as `/v1` captures later sibling `/v1/...` routes; use
  the exact module prefix (`/v1/setup`, `/v1/pool`) so independent route groups
  cannot shadow each other.
- Middleware that fills a request extension (request id) must be the outermost
  wrap: an inner middleware cannot see extensions inserted by an outer one
  because it owns the request first.
- Actix `ServiceResponse::map_body` can replace an error body without reading
  it; wrapping the response in `BoxBody` keeps the middleware response type
  uniform while preserving already-correct problem documents.
- `sqlx` records a checksum per migration: never edit an applied migration in a
  shared dev database. Revert and re-apply locally, or add a new migration.
- Async frame handlers can reorder writes even when the socket delivered frames
  in order. Guard append-only output with the lifecycle status (only while
  running) so a late output frame cannot corrupt a completed result.
- An idempotency ledger makes terminal replay independent of connectivity:
  look up the execution before requiring a live host, and return the recorded
  result for terminal rows.
- Three SDKs generated from one contract can still disagree on shapes the
  document does not pin. Comparing their answers to each other — not just to
  the document — is what finds it: `ChatFrame::cursor()` in Rust returned a
  live message's sequence while Python and TypeScript returned only the
  `chat.current` cursor, and `POST /v1/hosts/enroll` returned `410` without
  declaring it. Both were invisible to each SDK's own tests.
- A scenario that interpolates `{{binding}}` into a value the bindings must
  agree on will fail the agreement check for the wrong reason: the error
  message quotes the per-binding slug. Use one constant for shared-failure
  steps and per-binding values only where the answer is not compared.
- `cargo test -p tidepool-client --all-features` is intermittently red on a
  loaded machine: `tests/async_client.rs` reports
  `hyper::Error(IncompleteMessage)` against the scripted local server roughly
  one run in five, while `--test async_client` alone passes. Pre-existing and
  unrelated to the conformance suite; it is why the conformance CI job does not
  gate on the Rust SDK's own integration suite.
- A forward-only `after=` cursor can still page backwards: step the cursor back
  a page, request forward from there and discard everything at or above the
  requested cursor. A page shorter than the page size is not proof of the start
  when sequences have gaps, so keep stepping until a full page is collected or
  `after=0` was read.
- A test helper that captures its own `Instant` internally shifts every
  deadline relative to the caller's clock. Return the helper's clock, or a
  `base + interval` drive lands a few microseconds short of the interval and a
  timer test fails intermittently by design.

## Manual dispatch and host recovery

Exercise host reconnect through `recover_for_host` against MySQL. Testing `recover_run` alone misses the scan query. Grouping by both run IDs keeps the scan ordered and unique when several steps share a host. A delivery key deduplicates the run, while a stable printable execution ID lets the host recognize the same step after reconnect.

## Live activity and run detail

- A scheduled controller read must publish its result to the mounted page.
  Updating the controller snapshot alone leaves the rendered detail stale.
  Check both the subscription and the rendered rows when testing timers.
- A filter change or a pause can race an in-flight feed read. Reject old
  responses before publishing, including when a request completes after
  the page has been disposed.

## Testing cancellation through a bridge

A member login can mask a missing API-key authorization path. Test with the
dispatch key and a second active run. Confirm the host stopped only the
requested execution before reporting cancellation to the caller.
