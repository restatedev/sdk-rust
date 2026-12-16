# Release Notes: `serve()` and `connect()`, connect keys, and the shared tunnel engine

## New Feature

### What Changed
Two entry points, both taking the `Endpoint` and both in the prelude:

```rust
use restate_sdk::prelude::*;

// HTTP/2 on port 9080 (or $PORT), until SIGINT or SIGTERM.
serve(Endpoint::builder().bind(Greeter).build()).await?;

// Outbound connections to Restate Cloud (the `tunnel` feature, Unix only), until SIGINT or SIGTERM.
connect(Endpoint::builder().bind(Greeter).build()).await?;
```

- `serve_with_options(endpoint, ServeOptions { port, listener, shutdown_signal })` picks the
  port, takes a listener you bound yourself, or stops on a future of your own.
- `connect_with_options(endpoint, ConnectOptions { name, key, auth_token, auth_token_file,
  servers, worker_id, shutdown_grace })` takes the configuration in code, and
  `TunnelConnection::connect(endpoint, options)` returns a handle without installing signal
  handlers (`info()`, `shutdown()`, `shutdown_with_grace()`, `close()`).
- `ServeOptions` and `ConnectOptions` implement `Default`; every field is optional.
- `connect` takes a **connect key** (`rstcloudv1_…`, from the Cloud UI: Development → Configure
  SDK), which carries the environment id, the region, the request signing key and usually the
  API key, plus a **deployment name**: `ConnectOptions::key` / `RESTATE_CONNECT_KEY` and
  `ConnectOptions::name` / `RESTATE_CONNECT_NAME`. Under the Restate operator, its
  `RESTATE_INPROC_*` variables are used instead, as before. Once connected it logs how to
  register the deployment (`restate deployments register connect://<name>`, or a Cloud UI link).

### Why This Matters
The same idioms as the TypeScript SDK, and one value to copy from the Cloud UI instead of four
separate settings.

### Impact on Users
- New code should use `serve` and `connect`. Existing code keeps compiling, with deprecation
  warnings (see below).

## Deprecation

### What Changed
`HttpServer` and `Tunnel` are deprecated. Both keep working as before.

- `HttpServer::new(endpoint).listen_and_serve(addr)` → `serve(endpoint)`, or
  `serve_with_options` with `ServeOptions { port, listener, shutdown_signal }`. Unlike
  `HttpServer`, `serve` also stops on `SIGTERM` (not just `SIGINT`) and returns bind errors
  instead of panicking.
- `Tunnel` → `connect` / `connect_with_options` / `TunnelConnection::connect`:

| `Tunnel` | Environment variable read by `Tunnel` | Replacement |
|---|---|---|
| `environment_id`, `signing_public_key`, `region` | `RESTATE_ENVIRONMENT_ID`, `RESTATE_SIGNING_PUBLIC_KEY` | `ConnectOptions::key` / `RESTATE_CONNECT_KEY` (the connect key carries them) |
| `tunnel_name` | `RESTATE_TUNNEL_NAME` | `ConnectOptions::name` / `RESTATE_CONNECT_NAME` |
| `tunnel_servers`, `tunnel_servers_srv` | `RESTATE_TUNNEL_SERVERS_SRV` | `ConnectOptions::servers` |
| `tunnel_worker_id` | `RESTATE_TUNNEL_WORKER_ID` | `ConnectOptions::worker_id` |
| `auth_token`, `auth_token_file` | `RESTATE_AUTH_TOKEN`, `RESTATE_INPROC_AUTH_TOKEN_FILE` | `ConnectOptions::auth_token`, `auth_token_file`; same variables |
| `shutdown_grace` | | `ConnectOptions::shutdown_grace` |
| `Tunnel::new(endpoint).run()` | | `connect(endpoint)` |
| `Tunnel::new(endpoint).connect()` | | `TunnelConnection::connect(endpoint, options)` |

### Impact on Users
- **Environment variables:** `connect` reads `RESTATE_CONNECT_KEY` and `RESTATE_CONNECT_NAME`
  (or the operator's `RESTATE_INPROC_*` variables, unchanged). It does **not** read
  `RESTATE_ENVIRONMENT_ID`, `RESTATE_TUNNEL_NAME`, `RESTATE_SIGNING_PUBLIC_KEY`,
  `RESTATE_TUNNEL_SERVERS_SRV` or `RESTATE_TUNNEL_WORKER_ID`; only the deprecated `Tunnel` still
  does. A deployment configured through those variables must switch to a connect key when it
  moves to `connect`.
- Operator-managed deployments need no change: `connect(endpoint)` works with the operator's
  variables as `Tunnel::new(endpoint).run()` did.

## Behavioral Change

### What Changed
The tunnel engine (connections, handshake, request identity, draining, reconnects) now comes
from `restate-sdk-shared-core`, shared with the other Restate SDKs, instead of the SDK's own
copy. `Tunnel` runs on it too: its configuration is resolved exactly as before, then handed to
the shared engine.

### Impact on Users
- The protocol is unchanged. Restate Cloud sees the same credentials and the same drain behavior.
- When a tunnel server disappears from the SRV records, its connections now drain gracefully
  instead of being cut.
- Some error texts changed: invalid tunnel servers and token-file problems are reported with the
  shared engine's wording.
- With `Tunnel`, if a builder `environment_id` differs from an injected
  `RESTATE_INPROC_ENVIRONMENT_ID`, a warning is now logged (the builder value still wins).
- As before, the endpoint's own identity keys (`Endpoint::builder().identity_key(..)`) do not
  apply to tunnelled requests: the tunnel verifies them against the environment's signing key.
- The `tunnel` feature no longer pulls in `hickory-resolver`, `hostname`, `jsonwebtoken`,
  `rustls-native-certs`, `socket2`, `tokio-rustls`, `tokio-util` and `url` directly; the shared
  core brings what it needs.
