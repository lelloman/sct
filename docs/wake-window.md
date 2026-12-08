# Storage wake window

ScT can run on storage that sleeps when idle (on farlab: a NAS woken on demand
by the storage gateway in front of ScT). Every request that reaches a sleeping
storage wakes it. Scheduled clients such as backups would wake it at a different
time each, so an administrator can confine them to one daily **wake window**.

## Contract

- `GET /api/v1/wake-schedule` returns `WakeSchedule { revision, window }` to any
  authenticated principal, so a gateway can read it with a credential that has
  no grants. `window` is `null` (every request may wake the storage) or
  `WakeWindow { start_minute_utc: 0–1439, duration_minutes: 1–1440 }`. A window
  may cross midnight; 1440 minutes is the whole day.
- `PUT /api/v1/admin/wake-schedule` with `UpdateWakeScheduleRequest
  { expected_revision, window }` is administrator-only, revision-checked and
  audited as `wake_schedule.updated`.
- The window is UTC so it never depends on a server's time zone. The web UI
  (Storage administration → Wake window) edits it in the browser's local time;
  a daylight-saving change moves its local times by an hour.
- A client marks a request deferrable with the header `x-sct-deferrable: 1`
  (`sct_protocol::DEFERRABLE_HEADER`; the SDK's `Client::deferrable()` sets it on
  every request). Interactive use never sets it.
- `storage_deferred` (HTTP 503) means: the storage is asleep, the request was
  deferrable and the window is closed. `retry` is `after` with `delay_ms` until
  the window opens (plus jitter to spread clients); `Retry-After` carries the
  same delay rounded up to seconds. The SDK exposes it as `Error::deferred_for()`.
  It is a scheduling answer, not a failure.
- Every error with `retry: after` now sends `Retry-After` from its `delay_ms`
  (previously always `1`).

## Enforcement

ScT itself only stores the schedule: while the storage sleeps ScT is not
running, so the gateway enforces it. The farlab gateway (homelab
`farlab/sct-gateway`) refreshes a copy from ScT while ScT is up and immediately
after an edit through it, and answers deferrable requests while storage is
detached:

| Storage | Window | Deferrable request | Other requests |
|---|---|---|---|
| attached (awake or waking) | any | proxied | proxied |
| detached | open, or no window | wakes storage | wakes storage |
| detached | closed | `storage_deferred` + delay | wakes storage |

A request that wakes storage is held until ScT is ready (up to 100 s at farlab)
or answered `destination_unavailable` with a retry delay. The Rust SDK's 150 s
read timeout outlasts the hold, so a wake is not reported as a transport error.

Without a copy of the schedule (a fresh gateway before ScT first runs) nothing
is deferred. Work already running when the window closes is not interrupted.
