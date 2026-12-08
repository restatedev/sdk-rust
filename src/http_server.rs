//! # Serving
//! Restate services run as an HTTP endpoint.
//!
//! ## Creating an HTTP endpoint
//! 1. Create the endpoint
//! 2. Bind one or multiple services to it.
//! 3. Listen on the specified port (default `9080`) for connections and requests.
//!
//! ```rust,no_run
//! # #[path = "../examples/services/mod.rs"]
//! # mod services;
//! # use services::my_service::MyService;
//! # use services::my_virtual_object::MyVirtualObject;
//! # use services::my_workflow::MyWorkflow;
//! use restate_sdk::endpoint::Endpoint;
//! use restate_sdk::http_server::HttpServer;
//!
//! #[tokio::main]
//! async fn main() {
//!     HttpServer::new(
//!         Endpoint::builder()
//!             .bind(MyService)
//!             .bind(MyVirtualObject)
//!             .bind(MyWorkflow)
//!             .build(),
//!     )
//!     .listen_and_serve("0.0.0.0:9080".parse().unwrap())
//!     .await;
//! }
//! ```
//!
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
//! # use restate_sdk::endpoint::Endpoint;
//! # use restate_sdk::http_server::HttpServer;
//! #
//! # #[tokio::main]
//! # async fn main() {
//!     HttpServer::new(
//!         Endpoint::builder()
//!             .bind(MyService)
//!             .identity_key("publickeyv1_w7YHemBctH5Ck2nQRQ47iBBqhNHy4FV7t2Usbye2A6f")
//!             .unwrap()
//!             .build(),
//!     )
//!     .listen_and_serve("0.0.0.0:9080".parse().unwrap())
//!     .await;
//! # }
//! ```

use crate::endpoint::Endpoint;
use crate::hyper::HyperEndpoint;
use futures::FutureExt;
use hyper::server::conn::http2;
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpListener;
use tracing::{info, warn};

/// How long the accept loop pauses after an error that isn't about a single connection.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_secs(1);

/// Http server to expose your Restate services.
pub struct HttpServer {
    endpoint: Endpoint,
}

impl From<Endpoint> for HttpServer {
    fn from(endpoint: Endpoint) -> Self {
        Self { endpoint }
    }
}

impl HttpServer {
    /// Create new [`HttpServer`] from an [`Endpoint`].
    pub fn new(endpoint: Endpoint) -> Self {
        Self { endpoint }
    }

    /// Listen on the given address and serve.
    ///
    /// The future will be completed once `SIGTERM` is sent to the process.
    pub async fn listen_and_serve(self, addr: SocketAddr) {
        let listener = TcpListener::bind(addr).await.expect("listener can bind");
        self.serve(listener).await;
    }

    /// Serve on the given listener.
    ///
    /// The future will be completed once `SIGTERM` is sent to the process.
    pub async fn serve(self, listener: TcpListener) {
        self.serve_with_cancel(listener, tokio::signal::ctrl_c().map(|_| ()))
            .await;
    }

    /// Serve on the given listener, and cancel the execution with the given future.
    pub async fn serve_with_cancel(self, listener: TcpListener, cancel_signal_future: impl Future) {
        let endpoint = HyperEndpoint::new(self.endpoint);
        let graceful = hyper_util::server::graceful::GracefulShutdown::new();

        // when this signal completes, start shutdown
        let mut signal = std::pin::pin!(cancel_signal_future);

        info!("Starting listening on {}", listener.local_addr().unwrap());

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
            _ = tokio::time::sleep(Duration::from_secs(10)) => {
                warn!("Timed out waiting for all connections to close");
            }
        }
    }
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
