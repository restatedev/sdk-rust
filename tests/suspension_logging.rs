use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Full};
use restate_sdk::prelude::*;
use restate_sdk_shared_core::Version;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::SubscriberExt;

struct LoggingService;

#[service]
impl LoggingService {
    /// Suspends, because the sleep can't complete within the request.
    #[handler]
    async fn suspend(&self, ctx: Context<'_>) -> HandlerResult<()> {
        ctx.sleep(Duration::from_secs(60)).await?;
        Ok(())
    }

    /// Fails, because the tests send an empty input, which is not a valid JSON string.
    #[handler]
    async fn fail(&self, _ctx: Context<'_>, _input: String) -> HandlerResult<()> {
        Ok(())
    }
}

/// Layer recording the level and the message of each event.
#[derive(Clone, Default)]
struct RecordedEvents(Arc<Mutex<Vec<(Level, String)>>>);

impl RecordedEvents {
    fn take(&self) -> Vec<(Level, String)> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl<S: Subscriber> Layer<S> for RecordedEvents {
    fn on_event(&self, event: &Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct MessageVisitor(String);

        impl Visit for MessageVisitor {
            fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }

        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.0
            .lock()
            .unwrap()
            .push((*event.metadata().level(), visitor.0));
    }
}

/// Encodes a service protocol message: the header, with message type and length, followed by the
/// protobuf payload.
fn message(ty: u16, payload: &[u8]) -> Bytes {
    let mut buf = BytesMut::new();
    buf.extend_from_slice(&(((ty as u64) << 48) | payload.len() as u64).to_be_bytes());
    buf.extend_from_slice(payload);
    buf.freeze()
}

/// Invokes the handler, closing the input stream right after the journal, like restate-server
/// does when the inactivity timeout fires. Returns the recorded events.
async fn invoke(handler: &str) -> Vec<(Level, String)> {
    let events = RecordedEvents::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(events.clone()));

    let version = Version::minimum_supported_version();
    let mut journal = BytesMut::new();
    // StartMessage { id: "123", debug_id: "123", known_entries: 1 }
    journal.extend_from_slice(&message(0x0000, b"\x0a\x03123\x12\x03123\x18\x01"));
    // InputCommandMessage { value: Value { content: "" } }
    journal.extend_from_slice(&message(0x0400, b"\x72\x00"));

    let endpoint = Endpoint::builder().bind(LoggingService).build();
    let response = endpoint.handle(
        http::Request::builder()
            .uri(format!("/invoke/LoggingService/{handler}"))
            .header(http::header::CONTENT_TYPE, version.content_type())
            .body(Full::new(journal.freeze()))
            .unwrap(),
    );
    assert_eq!(response.status(), 200);

    // Pulling the response body runs the invocation
    response.into_body().collect().await.unwrap();

    events.take()
}

#[tokio::test]
async fn suspension_is_not_logged_as_a_failure() {
    let events = invoke("suspend").await;

    assert!(
        events
            .iter()
            .any(|(level, message)| *level == Level::INFO && message == "Invocation suspended"),
        "Expected the suspension to be logged at INFO, got {events:?}"
    );
    assert!(
        events.iter().all(|(level, _)| *level > Level::WARN),
        "A suspension is not a failure, it must not log at WARN or ERROR, got {events:?}"
    );
}

#[tokio::test]
async fn failure_is_logged_at_warn() {
    let events = invoke("fail").await;

    assert!(
        events.iter().any(|(level, message)| *level == Level::WARN
            && message.starts_with("Error while processing handler")),
        "Expected the failure to be logged at WARN, got {events:?}"
    );
}
