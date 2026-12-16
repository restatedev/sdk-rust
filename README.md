[![Documentation](https://img.shields.io/docsrs/restate-sdk)](https://docs.rs/restate-sdk)
[![crates.io](https://img.shields.io/crates/v/restate_sdk.svg)](https://crates.io/crates/restate-sdk/)
[![Examples](https://img.shields.io/badge/view-examples-blue)](https://github.com/restatedev/examples)
[![Discord](https://img.shields.io/discord/1128210118216007792?logo=discord)](https://discord.gg/skW3AZ6uGd)
[![Twitter](https://img.shields.io/twitter/follow/restatedev.svg?style=social&label=Follow)](https://twitter.com/intent/follow?screen_name=restatedev)

# Restate Rust SDK

[Restate](https://restate.dev/) is a system for easily building resilient applications using _distributed durable async/await_. This repository contains the Restate SDK for writing services using Rust.

## Community

- 🤗️ [Join our online community](https://discord.gg/skW3AZ6uGd) for help, sharing feedback and talking to the community.
- 📖 [Check out our documentation](https://docs.restate.dev) to get quickly started!
- 📣 [Follow us on Twitter](https://twitter.com/restatedev) for staying up to date.
- 🙋 [Create a GitHub issue](https://github.com/restatedev/sdk-java/issues) for requesting a new feature or reporting a problem.
- 🏠 [Visit our GitHub org](https://github.com/restatedev) for exploring other repositories.

## Using the SDK

Add Restate and Tokio as dependencies:

```toml
[dependencies]
restate-sdk = "0.14"
tokio = { version = "1", features = ["full"] }
```

Then you're ready to develop your Restate service using Rust:

```rust
use restate_sdk::prelude::*;

struct Greeter;

#[service]
impl Greeter {
    #[handler]
    async fn greet(&self, _ctx: Context<'_>, name: String) -> HandlerResult<String> {
        Ok(format!("Greetings {name}"))
    }
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    // To enable logging/tracing
    // tracing_subscriber::fmt::init();
    serve(Endpoint::builder().bind(Greeter).build()).await
}
```

### Serving

`serve` listens on port 9080 (or the `PORT` environment variable) over HTTP/2 until the process
receives `SIGINT` or `SIGTERM`, then gives open connections up to 10 seconds to finish. Use
`serve_with_options` to choose the port, pass a listener you bound yourself, or stop on a signal
of your own:

```rust
serve_with_options(
    Endpoint::builder().bind(Greeter).build(),
    ServeOptions {
        port: Some(9081),
        ..Default::default()
    },
)
.await?;
```

`serve` replaces `HttpServer`, which is deprecated: `HttpServer::new(endpoint).listen_and_serve(addr)`
becomes `serve(endpoint)` (or `serve_with_options` with `ServeOptions { port, listener,
shutdown_signal }`). Unlike `HttpServer`, `serve` also stops on `SIGTERM` and returns bind errors
instead of panicking.

## Calling services through ingress

The impl-block service macros also generate a typed ingress client for each service. Enable the
`reqwest-client` feature to use the SDK's built-in HTTP transport:

```toml
[dependencies]
restate-sdk = { version = "0.14", features = ["reqwest-client"] }
```

`ReqwestClient` is an alias for the transport-neutral `Client<reqwest::Client>`. Connect it to a
Restate ingress base URI, then wrap it in the generated `<Service>IngressClient`:

```rust
use restate_sdk::ingress::ReqwestClient;

let client = ReqwestClient::connect("http://localhost:8080".parse().unwrap()).unwrap();
let greeter = GreeterIngressClient::from_client(client);

// Wait for the invocation to complete and decode its typed result.
let response = greeter
    .greet("Ada".to_owned())
    .idempotency_key("greet-ada")
    .call()
    .await
    .unwrap();
let invocation = response.invocation_handle();
assert_eq!(response.into_body().unwrap(), "Greetings Ada");
println!("invocation ID: {}", invocation.invocation_id());

// Enqueue an invocation without waiting for its result.
let response = greeter
    .greet("Grace".to_owned())
    .send()
    .await
    .unwrap();
println!("send status: {:?}", response.send_status());
```

Generated object and workflow ingress clients additionally take their key in `from_client`. The
generic `Client<E>` and generated clients are available without `reqwest-client`; implement
`RequestExecutor` to use another buffered HTTP transport.

Generated workflow ingress clients also expose `handle()`, which resolves the invocation handle for
the workflow keyed by the client's key. Use it to re-attach to a running or completed workflow by key
alone, without persisting the invocation ID returned at submission time:

```rust
let workflow = MyWorkflowIngressClient::from_client(client, "order-42");
workflow.run("input".to_owned()).send().await.unwrap();

// Later, from anywhere, re-attach by key and await the result.
let handle = workflow.handle().await.unwrap();
let result = handle.attach().await.unwrap().into_body();
```

To target a Restate Cloud scope, build the client with `scoped_client` instead of `from_client`.
Every request the scoped client issues (and its workflow `handle()` lookup) runs in that scope:

```rust
let greeter = GreeterIngressClient::scoped_client(client, "prod");
```

## Connecting to Restate Cloud

With the optional, Unix-only `tunnel` feature, `connect` serves the endpoint over outbound
connections to Restate Cloud, so the service does not need to expose an inbound port:

```toml
[dependencies]
restate-sdk = { version = "0.14", features = ["tunnel"] }
tokio = { version = "1", features = ["full"] }
```

```rust
use restate_sdk::prelude::*;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    connect(Endpoint::builder().bind(Greeter).build()).await?;
    Ok(())
}
```

`connect` needs a connect key and a deployment name:

| Setting | Option | Environment variable |
|---|---|---|
| Connect key (`rstcloudv1_…`, from the Cloud UI: Development → Configure SDK). It carries the environment, the region, the request signing key and usually the API key. | `ConnectOptions::key` | `RESTATE_CONNECT_KEY` |
| Deployment name, shared by all replicas. It is what you register, as `connect://<name>`. | `ConnectOptions::name` | `RESTATE_CONNECT_NAME` |
| Token, when the key carries no API key | `ConnectOptions::auth_token` / `auth_token_file` | `RESTATE_AUTH_TOKEN` / `RESTATE_INPROC_AUTH_TOKEN_FILE` |

```shell
RESTATE_CONNECT_KEY=rstcloudv1_... RESTATE_CONNECT_NAME=greeter cargo run
```

Once connected, the SDK logs how to register the deployment, for example
`restate deployments register connect://greeter`. `connect` runs until `SIGINT` or `SIGTERM`:
the first signal drains in-flight invocations (up to `ConnectOptions::shutdown_grace`, two
minutes by default), a second one stops at once. `connect_with_options` takes the options in
code, and `TunnelConnection::connect` returns a handle for applications that manage their own
lifecycle (no signal handlers; call `shutdown()` on it).

A deployment managed by the Restate operator needs no configuration: without a connect key, the
operator's `RESTATE_INPROC_*` variables are used.

The tunnel's TLS follows the crypto feature: `rust_crypto` (the default) uses ring, `aws_lc_rs`
uses aws-lc-rs and offers the post-quantum `X25519MLKEM768` key exchange first. When default
features are disabled, enable one of them alongside `tunnel`. If both are enabled, `rust_crypto`
is selected.

See the [complete example](examples/tunnel.rs).

### Migrating from `Tunnel`

`Tunnel` is deprecated. It keeps working, including the environment variables it reads, but
`connect` takes a connect key instead of separate coordinates, and does **not** read
`RESTATE_ENVIRONMENT_ID`, `RESTATE_TUNNEL_NAME`, `RESTATE_SIGNING_PUBLIC_KEY`,
`RESTATE_TUNNEL_SERVERS_SRV` or `RESTATE_TUNNEL_WORKER_ID`:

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

The operator's `RESTATE_INPROC_*` variables work with both.

## Running on Lambda

The Restate Rust SDK supports running services on AWS Lambda using Lambda Function URLs. This allows you to deploy your Restate services as serverless functions.

### Setup

First, enable the `lambda` feature in your `Cargo.toml`:

```toml
[dependencies]
restate-sdk = { version = "0.14", features = ["lambda"] }
tokio = { version = "1", features = ["full"] }
```

### Basic Lambda Service

Here's how to create a simple Lambda service:

```rust
use restate_sdk::prelude::*;

struct Greeter;

#[service]
impl Greeter {
    #[handler]
    async fn greet(&self, _ctx: Context<'_>, name: String) -> HandlerResult<String> {
        Ok(format!("Greetings {name}"))
    }
}

#[tokio::main]
async fn main() {
    // To enable logging/tracing
    // check https://docs.aws.amazon.com/lambda/latest/dg/rust-logging.html#rust-logging-tracing

    // Build and run the Lambda endpoint
    LambdaEndpoint::run(
        Endpoint::builder()
            .bind(Greeter)
            .build(),
    )
    .await
    .unwrap();
}
```

### Deployment

1. Install `cargo-lambda`
   ```
   cargo install cargo-lambda
   ```
2. Build your Lambda function:

   ```bash
   cargo lambda build --release --arm64 --output-format zip
   ```

3. Create a Lambda function with the following configuration:

   - **Runtime**: Amazon Linux 2023
   - **Architecture**: arm64

4. Upload your `zip` file to the Lambda function.

### Logging

The SDK uses tokio's [`tracing`](https://docs.rs/tracing/latest/tracing/) crate to generate logs.
Just configure it as usual through [`tracing_subscriber`](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/) to get your logs.

### Testing

The SDK uses [Testcontainers](https://rust.testcontainers.org/) to support integration testing using a Docker-deployed restate server.
The `restate-sdk-testcontainers` crate provides a framework for initializing the test environment, and an integration test example in `testcontainers/tests/test_container.rs`.

```rust
use restate_sdk::ingress::ReqwestClient;

#[tokio::test]
async fn test_container() {
    tracing_subscriber::fmt::fmt()
        .with_max_level(tracing::Level::INFO) // Set the maximum log level
        .init();

    let endpoint = Endpoint::builder().bind(MyService).build();

    // simple test environment initialization with default configuration
    // let test_environment = TestEnvironment::default().start(endpoint).await.unwrap();

    // custom test environment initialization
    let test_environment = TestEnvironment::new()
        // optional passthrough logging from the Restate server testcontainer
        // prints container logs to tracing::info level
        .with_container_logging()
        .with_container(
            "docker.restate.dev/restatedev/restate".to_string(),
            "1.7.2".to_string(),
        )
        .start(endpoint)
        .await
        .unwrap();

    let ingress_url = test_environment.ingress_url();

    let client = ReqwestClient::connect(ingress_url.parse().unwrap()).unwrap();
    let client = MyServiceIngressClient::from_client(client);

    let response = client
        .my_handler()
        .idempotency_key("abc")
        .call()
        .await
        .unwrap();
    let output = response.into_body().unwrap();

    assert_eq!(output, "hello!");
    info!("MyService/my_handler response: {output:?}");
}
```

## Versions

The Rust SDK is currently in active development, and might break across releases.

The compatibility with Restate is described in the following table:

| Restate \ sdk-rust | 0.11 - 0.12 | 0.13 |
|-------------------------|-------------|------|
| 1.7                     | ✅          | ✅   |
| 1.8                     | ✅          | ✅   |

## Contributing

We’re excited if you join the Restate community and start contributing!
Whether it is feature requests, bug reports, ideas & feedback or PRs, we appreciate any and all contributions.
We know that your time is precious and, therefore, deeply value any effort to contribute!

### Building the SDK locally

Prerequisites:

- [Rust](https://rustup.rs/)
- [Just](https://github.com/casey/just)

To build and test the SDK:

```shell
just verify
```

### Releasing

You need the [Rust toolchain](https://rustup.rs/). To verify:

```
just verify
```

To release you must be part of the [owners team](https://github.com/orgs/restatedev/teams/owners).

To release we use [cargo-release](https://github.com/crate-ci/cargo-release).

```
cargo install cargo-release
```

Before releasing you need to log into crates.io for which you have to create an API token on https://crates.io/me

```
cargo login
```

First try the dry-run:

```
cargo release <VERSION> --exclude test-services --workspace
```

If everything looks good run with `--execute`

```
cargo release <VERSION> --exclude test-services --workspace --execute
```
