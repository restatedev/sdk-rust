//! # Serving
//! Restate services run as an HTTP endpoint.
//!
//! ## Creating an HTTP endpoint
//! 1. Create the endpoint
//! 2. Bind one or multiple services to it.
//! 3. [`serve`] it: listen on port `9080` (or the `PORT` environment variable) for
//!    connections and requests, until the process receives `SIGINT` or `SIGTERM`.
//!
//! ```rust,no_run
//! # #[path = "../examples/services/mod.rs"]
//! # mod services;
//! # use services::my_service::MyService;
//! # use services::my_virtual_object::MyVirtualObject;
//! # use services::my_workflow::MyWorkflow;
//! use restate_sdk::prelude::*;
//!
//! #[tokio::main]
//! async fn main() -> std::io::Result<()> {
//!     serve(
//!         Endpoint::builder()
//!             .bind(MyService)
//!             .bind(MyVirtualObject)
//!             .bind(MyWorkflow)
//!             .build(),
//!     )
//!     .await
//! }
//! ```
//!
//! Use [`serve_with_options`] to pick the port, pass a listener you bound yourself, or stop
//! on a signal of your own:
//!
//! ```rust,no_run
//! # #[path = "../examples/services/mod.rs"]
//! # mod services;
//! # use services::my_service::MyService;
//! use restate_sdk::prelude::*;
//!
//! #[tokio::main]
//! async fn main() -> std::io::Result<()> {
//!     serve_with_options(
//!         Endpoint::builder().bind(MyService).build(),
//!         ServeOptions {
//!             port: Some(9081),
//!             ..Default::default()
//!         },
//!     )
//!     .await
//! }
//! ```
//!
//! To serve through outbound connections to Restate Cloud instead, see `connect` (the
//! `tunnel` feature).
//!
//! ## Validating request identity
//!
//! SDKs can validate that incoming requests come from a particular Restate
//! instance. You can find out more about request identity in the [Security docs](https://docs.restate.dev/operate/security#locking-down-service-access).
//! Add the identity key to your endpoint as follows:
//!
//! ```rust,no_run
//! # #[path = "../examples/services/mod.rs"]
//! # mod services;
//! # use services::my_service::MyService;
//! # use restate_sdk::prelude::*;
//! #
//! # #[tokio::main]
//! # async fn main() -> std::io::Result<()> {
//!     serve(
//!         Endpoint::builder()
//!             .bind(MyService)
//!             .identity_key("publickeyv1_w7YHemBctH5Ck2nQRQ47iBBqhNHy4FV7t2Usbye2A6f")
//!             .unwrap()
//!             .build(),
//!     )
//!     .await
//! # }
//! ```

use crate::endpoint::Endpoint;
use crate::hyper::HyperEndpoint;
use futures::FutureExt;
use hyper::server::conn::http2;
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::time::Duration;
use tokio::net::TcpListener;
use tracing::{info, warn};

/// How long the accept loop pauses after an error that isn't about a single connection.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_secs(1);

/// How long a shutdown waits for open connections to finish.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

const DEFAULT_PORT: u16 = 9080;
const PORT_ENV: &str = "PORT";

/// Options for [`serve_with_options`]. Every field is optional.
#[derive(Default)]
pub struct ServeOptions {
    /// The port to listen on, on all IPv4 interfaces (`0.0.0.0`). Defaults to the `PORT`
    /// environment variable, then `9080`. Ignored when [`listener`](Self::listener) is set.
    pub port: Option<u16>,
    /// A listener you bound yourself, for example to pick the interface or to learn the
    /// port of `127.0.0.1:0`.
    pub listener: Option<TcpListener>,
    /// Stop serving when this future completes. Defaults to `SIGINT` or `SIGTERM`
    /// (`Ctrl-C` outside Unix). Open connections then get up to 10 seconds to finish.
    pub shutdown_signal: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl fmt::Debug for ServeOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServeOptions")
            .field("port", &self.port)
            .field("listener", &self.listener)
            .field(
                "shutdown_signal",
                &self.shutdown_signal.as_ref().map(|_| ".."),
            )
            .finish()
    }
}

/// Serve `endpoint` over HTTP/2 on port `9080` (or the `PORT` environment variable),
/// until the process receives `SIGINT` or `SIGTERM`.
///
/// Fails if the port cannot be bound. See [`serve_with_options`] for the options.
///
/// ```rust,no_run
/// # #[path = "../examples/services/mod.rs"]
/// # mod services;
/// # use services::my_service::MyService;
/// use restate_sdk::prelude::*;
///
/// #[tokio::main]
/// async fn main() -> std::io::Result<()> {
///     serve(Endpoint::builder().bind(MyService).build()).await
/// }
/// ```
pub async fn serve(endpoint: Endpoint) -> io::Result<()> {
    serve_with_options(endpoint, ServeOptions::default()).await
}

/// Like [`serve`], with [`ServeOptions`].
///
/// ```rust,no_run
/// # #[path = "../examples/services/mod.rs"]
/// # mod services;
/// # use services::my_service::MyService;
/// use restate_sdk::prelude::*;
///
/// #[tokio::main]
/// async fn main() -> std::io::Result<()> {
///     let listener = tokio::net::TcpListener::bind("127.0.0.1:9080").await?;
///     serve_with_options(
///         Endpoint::builder().bind(MyService).build(),
///         ServeOptions {
///             listener: Some(listener),
///             shutdown_signal: Some(Box::pin(async {
///                 tokio::signal::ctrl_c().await.ok();
///             })),
///             ..Default::default()
///         },
///     )
///     .await
/// }
/// ```
pub async fn serve_with_options(endpoint: Endpoint, options: ServeOptions) -> io::Result<()> {
    let ServeOptions {
        port,
        listener,
        shutdown_signal,
    } = options;
    // Install the signal handlers before binding, so a signal never goes unnoticed.
    let shutdown_signal = match shutdown_signal {
        Some(signal) => signal,
        None => default_shutdown_signal()?,
    };
    let listener = match listener {
        Some(listener) => listener,
        None => {
            let port = match port {
                Some(port) => port,
                None => port_from_env()?,
            };
            TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port))).await?
        }
    };
    serve_listener(endpoint, listener, shutdown_signal).await
}

fn port_from_env() -> io::Result<u16> {
    match std::env::var(PORT_ENV) {
        Ok(port) if !port.is_empty() => port.trim().parse().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{PORT_ENV} is not a valid port: {port:?}"),
            )
        }),
        _ => Ok(DEFAULT_PORT),
    }
}

#[cfg(unix)]
fn default_shutdown_signal() -> io::Result<Pin<Box<dyn Future<Output = ()> + Send>>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(Box::pin(async move {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
    }))
}

#[cfg(not(unix))]
fn default_shutdown_signal() -> io::Result<Pin<Box<dyn Future<Output = ()> + Send>>> {
    Ok(Box::pin(tokio::signal::ctrl_c().map(|_| ())))
}

/// Http server to expose your Restate services.
#[deprecated(
    since = "0.14.0",
    note = "use restate_sdk::serve / serve_with_options, which also stop on SIGTERM and return bind errors"
)]
pub struct HttpServer {
    endpoint: Endpoint,
}

#[allow(deprecated)]
impl From<Endpoint> for HttpServer {
    fn from(endpoint: Endpoint) -> Self {
        Self { endpoint }
    }
}

#[allow(deprecated)]
impl HttpServer {
    /// Create new [`HttpServer`] from an [`Endpoint`].
    pub fn new(endpoint: Endpoint) -> Self {
        Self { endpoint }
    }

    /// Listen on the given address and serve.
    ///
    /// The future will be completed once `SIGINT` is sent to the process.
    pub async fn listen_and_serve(self, addr: SocketAddr) {
        let listener = TcpListener::bind(addr).await.expect("listener can bind");
        self.serve(listener).await;
    }

    /// Serve on the given listener.
    ///
    /// The future will be completed once `SIGINT` is sent to the process.
    pub async fn serve(self, listener: TcpListener) {
        self.serve_with_cancel(listener, tokio::signal::ctrl_c().map(|_| ()))
            .await;
    }

    /// Serve on the given listener, and cancel the execution with the given future.
    pub async fn serve_with_cancel(self, listener: TcpListener, cancel_signal_future: impl Future) {
        if let Err(e) = serve_listener(self.endpoint, listener, cancel_signal_future).await {
            warn!("Failed to serve: {e}");
        }
    }
}

/// The accept loop: serve HTTP/2 connections on `listener` until `signal` completes, then
/// give open connections up to [`SHUTDOWN_GRACE`] to finish.
async fn serve_listener(
    endpoint: Endpoint,
    listener: TcpListener,
    signal: impl Future,
) -> io::Result<()> {
    let endpoint = HyperEndpoint::new(endpoint);
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();

    // when this signal completes, start shutdown
    let mut signal = std::pin::pin!(signal);

    info!("Starting listening on {}", listener.local_addr()?);

    // Our server accept loop
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, remote) = match accepted {
                    Ok(accepted) => accepted,
                    // The connection went away before we accepted it; take the next one.
                    Err(e) if is_connection_error(&e) => continue,
                    // Other errors (e.g. running out of file descriptors) don't break the
                    // listener either, but retrying right away would spin while they last.
                    Err(e) => {
                        warn!(
                            "Error accepting connection, retrying in {:?}: {e}",
                            ACCEPT_ERROR_BACKOFF
                        );
                        tokio::select! {
                            _ = tokio::time::sleep(ACCEPT_ERROR_BACKOFF) => continue,
                            _ = &mut signal => {
                                info!("Shutting down");
                                break;
                            }
                        }
                    }
                };
                // Without this, Nagle's algorithm holds back small HTTP/2 frames
                // until the peer acks, stalling the invocation stream.
                if let Err(e) = stream.set_nodelay(true) {
                    warn!("Failed to set TCP_NODELAY on connection {remote}: {e}");
                }
                let endpoint = endpoint.clone();

                let conn = http2::Builder::new(TokioExecutor::default())
                    .serve_connection(TokioIo::new(stream), endpoint);

                let fut = graceful.watch(conn);

                tokio::spawn(async move {
                    if let Err(e) = fut.await {
                        warn!("Error serving connection {remote}: {:?}", e);
                    }
                });
            },
            _ = &mut signal => {
                info!("Shutting down");
                // stop the accept loop
                break;
            }
        }
    }

    // Wait graceful shutdown
    tokio::select! {
        _ = graceful.shutdown() => {},
        _ = tokio::time::sleep(SHUTDOWN_GRACE) => {
            warn!("Timed out waiting for all connections to close");
        }
    }
    Ok(())
}

/// Errors about a single pending connection, which `accept` can return while the listener itself
/// is fine.
fn is_connection_error(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
    )
}
