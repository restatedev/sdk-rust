#![cfg(feature = "http_server")]

use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use http::{Request, StatusCode};
use http_body_util::Empty;
use hyper_util::rt::{TokioExecutor, TokioIo};
use restate_sdk::prelude::{Endpoint, ServeOptions, serve_with_options};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const TEST_TIMEOUT: Duration = Duration::from_secs(3);

/// `GET /health` over HTTP/2 with prior knowledge, as Restate does.
async fn health(address: SocketAddr) -> StatusCode {
    let stream = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .unwrap();
    let connection = tokio::spawn(connection);
    let request = Request::get(format!("http://{address}/health"))
        .body(Empty::<Bytes>::new())
        .unwrap();
    let status = sender.send_request(request).await.unwrap().status();
    // Dropping the last sender closes the connection.
    drop(sender);
    connection.await.unwrap().unwrap();
    status
}

#[tokio::test]
async fn serve_with_options_serves_until_the_shutdown_signal() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(serve_with_options(
        Endpoint::builder().build(),
        ServeOptions {
            listener: Some(listener),
            shutdown_signal: Some(Box::pin(async move {
                let _ = stopped.await;
            })),
            ..Default::default()
        },
    ));

    assert_eq!(health(address).await, StatusCode::OK);
    assert_eq!(health(address).await, StatusCode::OK);

    stop.send(()).unwrap();
    tokio::time::timeout(TEST_TIMEOUT, server)
        .await
        .expect("serve did not stop after the shutdown signal")
        .unwrap()
        .unwrap();
    assert!(TcpStream::connect(address).await.is_err());
}

#[tokio::test]
async fn serve_with_options_returns_bind_errors() {
    let occupied = TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = occupied.local_addr().unwrap().port();
    let error = serve_with_options(
        Endpoint::builder().build(),
        ServeOptions {
            port: Some(port),
            shutdown_signal: Some(Box::pin(std::future::pending())),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
}

#[tokio::test]
#[allow(deprecated)]
async fn deprecated_http_server_still_serves() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(
        restate_sdk::prelude::HttpServer::new(Endpoint::builder().build())
            .serve_with_cancel(listener, stopped),
    );

    assert_eq!(health(address).await, StatusCode::OK);

    stop.send(()).unwrap();
    tokio::time::timeout(TEST_TIMEOUT, server)
        .await
        .expect("serve_with_cancel did not stop after the cancel signal")
        .unwrap();
}
