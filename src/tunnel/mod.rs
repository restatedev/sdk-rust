//! Serve a Restate [`Endpoint`] over outbound connections to Restate Cloud.
//!
//! [`connect`] dials Restate Cloud, so the service needs no inbound port: requests
//! forwarded by Restate are verified, rewritten and streamed directly into the endpoint.
//! Enable the `tunnel` feature (Unix only) together with a crypto backend, `rust_crypto`
//! (the default) or `aws_lc_rs`. If both are enabled, `rust_crypto` is selected. The
//! engine itself lives in `restate-sdk-shared-core`, shared with the other Restate SDKs.
//!
//! ```rust,no_run
//! # #[path = "../../examples/services/mod.rs"]
//! # mod services;
//! # use services::my_service::MyService;
//! use restate_sdk::prelude::*;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // Reads RESTATE_CONNECT_KEY and RESTATE_CONNECT_NAME.
//!     connect(Endpoint::builder().bind(MyService).build()).await?;
//!     Ok(())
//! }
//! ```
//!
//! ## Configuration
//!
//! A deployment needs two things, given in [`ConnectOptions`] or through the environment:
//!
//! - **A connect key** (`rstcloudv1_…`), from the Cloud UI (Development → Configure SDK):
//!   [`ConnectOptions::key`], then `RESTATE_CONNECT_KEY`. It carries the environment, the
//!   region, the request signing key and, usually, the API key.
//! - **A deployment name**, shared by all replicas of one deployment. It is what you
//!   register with Restate, as `connect://<name>`: [`ConnectOptions::name`], then
//!   `RESTATE_CONNECT_NAME`.
//!
//! A deployment managed by the Restate operator needs neither: without a key, the
//! operator's `RESTATE_INPROC_*` variables are used (`RESTATE_INPROC_TUNNEL_NAME`,
//! `RESTATE_INPROC_ENVIRONMENT_ID`, `RESTATE_INPROC_CLOUD_REGION`,
//! `RESTATE_INPROC_SIGNING_PUBLIC_KEY`, and the token in `RESTATE_AUTH_TOKEN` or the file
//! named by `RESTATE_INPROC_AUTH_TOKEN_FILE`).
//!
//! When the key carries no API key, the token comes from [`ConnectOptions::auth_token`],
//! [`ConnectOptions::auth_token_file`], `RESTATE_AUTH_TOKEN` or the file named by
//! `RESTATE_INPROC_AUTH_TOKEN_FILE`, in this order.
//!
//! ## TLS
//!
//! With `rust_crypto`, the tunnel's TLS uses ring. With `aws_lc_rs`, it uses aws-lc-rs and
//! offers the post-quantum `X25519MLKEM768` key exchange first.

mod legacy;

use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use http::{Request, Response};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::service::service_fn;
use restate_sdk_shared_core::tunnel as engine;
use restate_sdk_shared_core::tunnel::{TunnelEngine, TunnelEngineOptions};

use crate::endpoint::Endpoint;

const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(120);

/// Options for [`connect_with_options`] and [`TunnelConnection::connect`].
///
/// Every field is optional: `None` (or an empty value) falls back to the environment, as
/// described for each field. See the [module documentation](self) for the full picture.
#[derive(Clone, Default)]
pub struct ConnectOptions {
    /// The deployment name, shared by all replicas of one deployment. It is what you
    /// register with Restate, as `connect://<name>`.
    ///
    /// Defaults to `RESTATE_CONNECT_NAME`, then `RESTATE_INPROC_TUNNEL_NAME`.
    pub name: Option<String>,
    /// The connect key (`rstcloudv1_…`), from the Cloud UI (Development → Configure SDK).
    ///
    /// Defaults to `RESTATE_CONNECT_KEY`, then the Restate operator's `RESTATE_INPROC_*`
    /// variables. Prefer the environment variable: the key is a credential.
    pub key: Option<String>,
    /// The bearer token, used only when the key carries no API key, or with the Restate
    /// operator's variables. Wins over [`auth_token_file`](Self::auth_token_file).
    ///
    /// Defaults to `RESTATE_AUTH_TOKEN`, then the file named by
    /// `RESTATE_INPROC_AUTH_TOKEN_FILE`.
    pub auth_token: Option<String>,
    /// A file holding the bearer token. It is read again before every connection attempt,
    /// so a mounted Kubernetes Secret can rotate.
    pub auth_token_file: Option<PathBuf>,
    /// Where the tunnel servers are. Defaults to the tunnel servers of the key's region;
    /// set it only for testing or a bring-your-own-cloud setup.
    pub servers: Option<TunnelServers>,
    /// A stable diagnostic identifier for this process, sent to Restate Cloud. Defaults to
    /// the host name followed by a random suffix.
    pub worker_id: Option<String>,
    /// How long a graceful shutdown lets in-flight invocations finish before cutting the
    /// connections. Defaults to 120 seconds.
    pub shutdown_grace: Option<Duration>,
}

impl fmt::Debug for ConnectOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectOptions")
            .field("name", &self.name)
            .field("key", &self.key.as_ref().map(|_| Redacted))
            .field("auth_token", &self.auth_token.as_ref().map(|_| Redacted))
            .field("auth_token_file", &self.auth_token_file)
            .field("servers", &self.servers)
            .field("worker_id", &self.worker_id)
            .field("shutdown_grace", &self.shutdown_grace)
            .finish()
    }
}

impl ConnectOptions {
    fn into_engine(self) -> (engine::ConnectOptions, Duration) {
        let token = match (
            self.auth_token.filter(|token| !token.is_empty()),
            self.auth_token_file
                .filter(|path| !path.as_os_str().is_empty()),
        ) {
            (Some(token), _) => Some(engine::Token::Literal(token)),
            (None, Some(path)) => Some(engine::Token::File(path)),
            (None, None) => None,
        };
        let options = engine::ConnectOptions {
            name: self.name,
            key: self.key,
            token,
            servers: self.servers.map(Into::into),
            worker_id: self.worker_id,
            ..engine::ConnectOptions::default()
        };
        (
            options,
            self.shutdown_grace.unwrap_or(DEFAULT_SHUTDOWN_GRACE),
        )
    }
}

/// Where the tunnel servers are, for [`ConnectOptions::servers`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TunnelServers {
    /// A DNS SRV name, refreshed following its TTL.
    Srv(String),
    /// A fixed list. Entries accept `host:port`, `https://host[:port]`, or (for tests and
    /// bring-your-own-cloud only) `http://host[:port]` for a plaintext connection.
    Explicit(Vec<String>),
}

impl From<TunnelServers> for engine::Servers {
    fn from(servers: TunnelServers) -> Self {
        match servers {
            TunnelServers::Srv(name) => Self::Srv(name),
            TunnelServers::Explicit(servers) => Self::Explicit(servers),
        }
    }
}

/// Serve `endpoint` through outbound connections to Restate Cloud, until the process
/// receives `SIGINT` or `SIGTERM`, or the connection fails for good.
///
/// The connect key and the deployment name come from `RESTATE_CONNECT_KEY` and
/// `RESTATE_CONNECT_NAME` (or the Restate operator's `RESTATE_INPROC_*` variables); use
/// [`connect_with_options`] to pass them in code. The first signal drains in-flight
/// invocations for up to two minutes, a second one stops at once.
///
/// ```rust,no_run
/// # #[path = "../../examples/services/mod.rs"]
/// # mod services;
/// # use services::my_service::MyService;
/// use restate_sdk::prelude::*;
///
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     connect(Endpoint::builder().bind(MyService).build()).await?;
///     Ok(())
/// }
/// ```
pub async fn connect(endpoint: Endpoint) -> Result<(), Error> {
    connect_with_options(endpoint, ConnectOptions::default()).await
}

/// Like [`connect`], with [`ConnectOptions`].
///
/// ```rust,no_run
/// # #[path = "../../examples/services/mod.rs"]
/// # mod services;
/// # use services::my_service::MyService;
/// use restate_sdk::prelude::*;
///
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     connect_with_options(
///         Endpoint::builder().bind(MyService).build(),
///         ConnectOptions {
///             name: Some("greeter-v1".into()),
///             ..Default::default()
///         },
///     )
///     .await?;
///     Ok(())
/// }
/// ```
pub async fn connect_with_options(
    endpoint: Endpoint,
    options: ConnectOptions,
) -> Result<(), Error> {
    let (options, grace) = options.into_engine();
    let options = TunnelEngineOptions::resolve(options)?;
    let mut signals = Signals::new().map_err(Error::signal)?;
    log_connecting(&options);
    let engine = start_engine(endpoint, options.clone())?;
    run_until_signal(engine, grace, &mut signals, |info| {
        log_connected(&options, info)
    })
    .await
}

fn log_connecting(options: &TunnelEngineOptions) {
    tracing::info!(
        "Connecting to Restate Cloud environment {} ({})",
        options.environment_id,
        options.region
    );
}

fn log_connected(options: &TunnelEngineOptions, info: &engine::TunnelInfo) {
    tracing::debug!("Deployment URL: {}", info.deployment_url);
    tracing::info!("Connected as \"{}\"", options.name);
    tracing::info!("Register it once:");
    tracing::info!(
        "  restate deployments register {}",
        options.registration_identifier()
    );
    tracing::info!("  or open {}", options.registration_deep_link());
}

/// Start the engine, dispatching every forwarded request into `endpoint`.
fn start_engine(endpoint: Endpoint, options: TunnelEngineOptions) -> Result<TunnelEngine, Error> {
    let service = service_fn(move |request: Request<Incoming>| {
        let response = endpoint.handle_tunnel(request).map(|body| {
            let body: engine::TunnelBody = body.map_err(Into::into).boxed_unsync();
            body
        });
        std::future::ready(Ok::<Response<engine::TunnelBody>, Infallible>(response))
    });
    Ok(TunnelEngine::start(service, options)?)
}

/// Wait for the first successful handshake. On failure the engine has stopped: join its
/// task before returning.
async fn wait_ready(engine: &TunnelEngine) -> Result<engine::TunnelInfo, Error> {
    match engine.ready().await {
        Ok(info) => Ok(info),
        Err(error) => {
            let _ = engine.shutdown(Duration::ZERO).await;
            Err(error.into())
        }
    }
}

/// Run until a signal or a fatal error. The first signal drains for up to `grace`, a
/// second one cuts everything at once.
async fn run_until_signal(
    engine: TunnelEngine,
    grace: Duration,
    signals: &mut Signals,
    on_ready: impl FnOnce(&engine::TunnelInfo),
) -> Result<(), Error> {
    let ready = tokio::select! {
        ready = wait_ready(&engine) => Some(ready),
        _ = signals.recv() => None,
    };
    match ready {
        Some(Ok(info)) => on_ready(&info),
        Some(Err(error)) => return Err(error),
        None => return shutdown_after_signal(engine, grace, signals).await,
    }

    tokio::select! {
        // The engine stopped on its own (a fatal error): join its task.
        _ = engine.terminated() => Ok(engine.shutdown(Duration::ZERO).await?),
        _ = signals.recv() => shutdown_after_signal(engine, grace, signals).await,
    }
}

async fn shutdown_after_signal(
    engine: TunnelEngine,
    grace: Duration,
    signals: &mut Signals,
) -> Result<(), Error> {
    // Teardown begins synchronously, before the future is polled.
    let shutdown = engine.shutdown(grace);
    tokio::select! {
        result = shutdown => Ok(result?),
        _ = signals.recv() => Ok(engine.shutdown(Duration::ZERO).await?),
    }
}

/// An in-process Restate Cloud tunnel, configured field by field.
///
/// Deprecated: use [`connect`] / [`connect_with_options`], or
/// [`TunnelConnection::connect`] for a handle. They take a connect key, which carries the
/// environment id, the region and the signing key in one value.
///
/// # Migrating
///
/// | `Tunnel` | Environment variable read by `Tunnel` | Replacement |
/// |---|---|---|
/// | `environment_id`, `signing_public_key`, `region` | `RESTATE_ENVIRONMENT_ID`, `RESTATE_SIGNING_PUBLIC_KEY` | [`ConnectOptions::key`] / `RESTATE_CONNECT_KEY` (the connect key carries them) |
/// | `tunnel_name` | `RESTATE_TUNNEL_NAME` | [`ConnectOptions::name`] / `RESTATE_CONNECT_NAME` |
/// | `tunnel_servers`, `tunnel_servers_srv` | `RESTATE_TUNNEL_SERVERS_SRV` | [`ConnectOptions::servers`] |
/// | `tunnel_worker_id` | `RESTATE_TUNNEL_WORKER_ID` | [`ConnectOptions::worker_id`] |
/// | `auth_token`, `auth_token_file` | `RESTATE_AUTH_TOKEN`, `RESTATE_INPROC_AUTH_TOKEN_FILE` | [`ConnectOptions::auth_token`], [`ConnectOptions::auth_token_file`]; same variables |
/// | `shutdown_grace` | | [`ConnectOptions::shutdown_grace`] |
/// | `run()` | | [`connect`] / [`connect_with_options`] |
/// | `connect()` | | [`TunnelConnection::connect`] |
///
/// The new API reads `RESTATE_CONNECT_KEY` and `RESTATE_CONNECT_NAME`, or the Restate
/// operator's `RESTATE_INPROC_*` variables, which keep working unchanged. It does **not**
/// read `RESTATE_ENVIRONMENT_ID`, `RESTATE_TUNNEL_NAME`, `RESTATE_SIGNING_PUBLIC_KEY`,
/// `RESTATE_TUNNEL_SERVERS_SRV` or `RESTATE_TUNNEL_WORKER_ID`.
///
/// # Configuration
///
/// Operator-managed deployments normally need no explicit options: the
/// operator supplies everything needed as `RESTATE_INPROC_*` env variables.
///
/// When running without the operator, supply the configuration either in code or via env variables:
/// - `RESTATE_ENVIRONMENT_ID`: the `env_...` environment id.
/// - `RESTATE_TUNNEL_NAME`: the tunnel rendezvous name.
/// - `RESTATE_SIGNING_PUBLIC_KEY`: the request-identity public key.
/// - `RESTATE_TUNNEL_SERVERS_SRV`: the SRV discovery name.
/// - `RESTATE_AUTH_TOKEN`: the token.
#[deprecated(
    since = "0.14.0",
    note = "use restate_sdk::connect / connect_with_options (or TunnelConnection::connect). They read RESTATE_CONNECT_KEY and RESTATE_CONNECT_NAME (or the operator's RESTATE_INPROC_* variables), and no longer read RESTATE_ENVIRONMENT_ID, RESTATE_TUNNEL_NAME, RESTATE_SIGNING_PUBLIC_KEY, RESTATE_TUNNEL_SERVERS_SRV or RESTATE_TUNNEL_WORKER_ID"
)]
pub struct Tunnel {
    endpoint: Endpoint,
    config: legacy::Config,
    shutdown_grace: Duration,
}

#[allow(deprecated)]
impl Tunnel {
    /// Create a tunnel that dispatches forwarded requests into `endpoint`.
    pub fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            config: legacy::Config::default(),
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
        }
    }

    /// Set the Restate Cloud region used for SRV discovery.
    pub fn region(mut self, region: impl Into<String>) -> Self {
        self.config.region = Some(region.into());
        self
    }

    /// Set an explicit SRV discovery name instead of deriving one from a
    /// Restate Cloud region.
    pub fn tunnel_servers_srv(mut self, name: impl Into<String>) -> Self {
        self.config.tunnel_servers_srv = Some(name.into());
        self
    }

    /// Use a fixed set of tunnel servers. Entries accept `host:port`,
    /// `https://host[:port]`, or (for test/BYOC only) `http://host[:port]`.
    pub fn tunnel_servers<I, S>(mut self, servers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.config.tunnel_servers = Some(servers.into_iter().map(Into::into).collect());
        self
    }

    /// Set the Restate Cloud environment id (`env_...`).
    pub fn environment_id(mut self, environment_id: impl Into<String>) -> Self {
        self.config.environment_id = Some(environment_id.into());
        self
    }

    /// Set the bearer token directly. A nonempty direct token takes precedence
    /// over any configured token file.
    ///
    /// When neither this nor [`auth_token_file`](Self::auth_token_file) is set,
    /// the token is read from the `RESTATE_AUTH_TOKEN` environment variable, and
    /// failing that from the file named by `RESTATE_INPROC_AUTH_TOKEN_FILE`.
    /// Unlike a token file, an environment-supplied token is not reread and so
    /// does not rotate.
    pub fn auth_token(mut self, token: impl Into<String>) -> Self {
        self.config.auth_token = Some(token.into());
        self
    }

    /// Set a bearer-token file. The path is reopened before every dial so a
    /// projected Kubernetes Secret can rotate through symlink replacement.
    pub fn auth_token_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.config.auth_token_file = Some(path.into());
        self
    }

    /// Set the request-identity public key used for forwarded requests.
    pub fn signing_public_key(mut self, key: impl Into<String>) -> Self {
        self.config.signing_public_key = Some(key.into());
        self
    }

    /// Set the tunnel rendezvous name shared by replicas of this deployment.
    pub fn tunnel_name(mut self, name: impl Into<String>) -> Self {
        self.config.tunnel_name = Some(name.into());
        self
    }

    /// Set the stable diagnostic identifier sent for this worker/process.
    pub fn tunnel_worker_id(mut self, id: impl Into<String>) -> Self {
        self.config.tunnel_worker_id = Some(id.into());
        self
    }

    /// Set the default graceful-shutdown deadline.
    pub fn shutdown_grace(mut self, grace: Duration) -> Self {
        self.shutdown_grace = grace;
        self
    }

    /// Validate, connect, and block until a process signal or fatal tunnel
    /// error. The first SIGINT/SIGTERM drains and a second forces closure.
    pub async fn run(self) -> Result<(), Error> {
        let options = self.config.resolve().map_err(Error::configuration)?;
        let mut signals = Signals::new().map_err(Error::signal)?;
        let engine = start_engine(self.endpoint, options)?;
        run_until_signal(engine, self.shutdown_grace, &mut signals, |info| {
            tracing::info!(
                tunnel_name = info.name,
                proxy_url = info.proxy_url,
                tunnel_url = info.tunnel_url,
                "Restate Cloud tunnel connected. Register this deployment with Restate: {}",
                info.deployment_url
            );
        })
        .await
    }

    /// Start the tunnel without installing signal handlers. This completes
    /// only after the first successful Cloud handshake.
    pub async fn connect(self) -> Result<TunnelConnection, Error> {
        let options = self.config.resolve().map_err(Error::configuration)?;
        let engine = start_engine(self.endpoint, options)?;
        let info = wait_ready(&engine).await?;
        Ok(TunnelConnection {
            engine,
            info: TunnelInfo(info),
            shutdown_grace: self.shutdown_grace,
        })
    }
}

/// Metadata learned from a successful Cloud handshake.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TunnelInfo(engine::TunnelInfo);

impl TunnelInfo {
    /// Tunnel name confirmed by Restate Cloud.
    pub fn tunnel_name(&self) -> &str {
        &self.0.name
    }

    /// Proxy URL advertised by Restate Cloud.
    pub fn proxy_url(&self) -> &str {
        &self.0.proxy_url
    }

    /// Tunnel URL advertised by Restate Cloud.
    pub fn tunnel_url(&self) -> &str {
        &self.0.tunnel_url
    }

    /// Deployment URL for this in-process endpoint.
    pub fn deployment_url(&self) -> &str {
        &self.0.deployment_url
    }
}

/// Application-owned handle to a connected tunnel, for when the application manages its
/// own lifecycle: no signal handlers are installed.
///
/// Dropping this value or [`close`](Self::close) is abrupt. Use
/// [`shutdown`](Self::shutdown) to drain gracefully.
#[derive(Debug)]
pub struct TunnelConnection {
    engine: TunnelEngine,
    info: TunnelInfo,
    shutdown_grace: Duration,
}

impl TunnelConnection {
    /// Connect `endpoint` to Restate Cloud, completing after the first successful
    /// handshake. Unlike [`connect_with_options`], this installs no signal handlers.
    ///
    /// ```rust,no_run
    /// # #[path = "../../examples/services/mod.rs"]
    /// # mod services;
    /// # use services::my_service::MyService;
    /// use restate_sdk::prelude::*;
    ///
    /// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// let connection = TunnelConnection::connect(
    ///     Endpoint::builder().bind(MyService).build(),
    ///     ConnectOptions::default(),
    /// )
    /// .await?;
    /// println!("Deployment URL: {}", connection.info().deployment_url());
    /// // ...
    /// connection.shutdown().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn connect(endpoint: Endpoint, options: ConnectOptions) -> Result<Self, Error> {
        let (options, shutdown_grace) = options.into_engine();
        let options = TunnelEngineOptions::resolve(options)?;
        log_connecting(&options);
        let engine = start_engine(endpoint, options.clone())?;
        let info = wait_ready(&engine).await?;
        log_connected(&options, &info);
        Ok(Self {
            engine,
            info: TunnelInfo(info),
            shutdown_grace,
        })
    }

    /// Metadata from the first successful Cloud handshake.
    pub fn info(&self) -> &TunnelInfo {
        &self.info
    }

    /// Begin a bounded graceful drain using the configured grace.
    /// Teardown starts synchronously before this method returns its future.
    pub fn shutdown(self) -> impl Future<Output = Result<(), Error>> + Send + 'static {
        let grace = self.shutdown_grace;
        self.shutdown_with_grace(grace)
    }

    /// Begin a graceful drain with an explicit deadline.
    /// Teardown starts synchronously before this method returns its future.
    pub fn shutdown_with_grace(
        self,
        grace: Duration,
    ) -> impl Future<Output = Result<(), Error>> + Send + 'static {
        let shutdown = self.engine.shutdown(grace);
        async move { Ok(shutdown.await?) }
    }

    /// Abruptly close all tunnel connections.
    /// Teardown starts synchronously before this method returns its future.
    pub fn close(self) -> impl Future<Output = Result<(), Error>> + Send + 'static {
        self.shutdown_with_grace(Duration::ZERO)
    }
}

/// Tunnel startup, protocol, or lifecycle error.
#[derive(Debug)]
pub struct Error(ErrorInner);

#[derive(Debug, thiserror::Error)]
enum ErrorInner {
    #[error("{0}")]
    Configuration(String),
    #[error("{0}")]
    Startup(String),
    #[error("tunnel: fatal connection error: {0}")]
    Fatal(String),
    #[error("tunnel: closed before the first successful handshake")]
    ClosedBeforeReady,
    #[error("tunnel: signal setup failed: {0}")]
    Signal(#[source] std::io::Error),
}

impl Error {
    fn configuration(error: impl fmt::Display) -> Self {
        Self(ErrorInner::Configuration(error.to_string()))
    }

    fn signal(error: std::io::Error) -> Self {
        Self(ErrorInner::Signal(error))
    }
}

impl From<engine::ConfigError> for Error {
    fn from(error: engine::ConfigError) -> Self {
        Self::configuration(format_args!("tunnel: {error}"))
    }
}

impl From<engine::StartError> for Error {
    fn from(error: engine::StartError) -> Self {
        Self(ErrorInner::Startup(error.to_string()))
    }
}

impl From<engine::Error> for Error {
    fn from(error: engine::Error) -> Self {
        match error {
            engine::Error::Fatal { reason } => Self(ErrorInner::Fatal(reason)),
            engine::Error::Closed => Self(ErrorInner::ClosedBeforeReady),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// Descriptive alias for callers that prefer a qualified error name.
pub type TunnelError = Error;

#[derive(Clone, Copy)]
struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

struct Signals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}

impl Signals {
    fn new() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {},
            _ = self.terminate.recv() => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_options_map_onto_the_engine() {
        let (options, grace) = ConnectOptions {
            name: Some("greeter".into()),
            key: Some("rstcloudv1_secret".into()),
            auth_token: Some("key_literal".into()),
            auth_token_file: Some("/token".into()),
            servers: Some(TunnelServers::Srv("tunnel.example".into())),
            worker_id: Some("worker-1".into()),
            shutdown_grace: Some(Duration::from_secs(5)),
        }
        .into_engine();
        assert_eq!(options.name.as_deref(), Some("greeter"));
        assert_eq!(options.key.as_deref(), Some("rstcloudv1_secret"));
        assert_eq!(
            options.token,
            Some(engine::Token::Literal("key_literal".into()))
        );
        assert_eq!(
            options.servers,
            Some(engine::Servers::Srv("tunnel.example".into()))
        );
        assert_eq!(options.worker_id.as_deref(), Some("worker-1"));
        assert_eq!(grace, Duration::from_secs(5));

        let (options, grace) = ConnectOptions {
            auth_token: Some(String::new()),
            auth_token_file: Some("/token".into()),
            ..ConnectOptions::default()
        }
        .into_engine();
        assert_eq!(options.token, Some(engine::Token::File("/token".into())));
        assert_eq!(grace, DEFAULT_SHUTDOWN_GRACE);

        let (options, _) = ConnectOptions::default().into_engine();
        assert_eq!(options.token, None);
        assert_eq!(options.key, None);
    }

    #[test]
    fn connect_options_debug_redacts_credentials() {
        let options = ConnectOptions {
            key: Some("rstcloudv1_secret".into()),
            auth_token: Some("key_literal".into()),
            ..ConnectOptions::default()
        };
        let output = format!("{options:?}");
        assert!(!output.contains("secret"));
        assert!(!output.contains("key_literal"));
        assert!(output.contains("REDACTED"));
    }

    /// With `aws_lc_rs`, the SDK turns on rustls' `prefer-post-quantum`, so the provider
    /// the shared-core engine builds offers X25519MLKEM768 first.
    #[cfg(all(feature = "aws_lc_rs", not(feature = "rust_crypto")))]
    #[test]
    fn aws_lc_rs_prefers_post_quantum_key_exchange() {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        assert_eq!(
            provider.kx_groups.first().map(|group| group.name()),
            Some(rustls::NamedGroup::X25519MLKEM768)
        );
    }
}
