//! Tests for the journal value codec, driving invocations through the endpoint with protocol
//! messages.

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use restate_sdk::codec::JournalValueCodec;
use restate_sdk::prelude::*;
use restate_sdk_shared_core::Version;
use restate_sdk_shared_core::service_protocol::messages::{
    CallCommandMessage, ErrorMessage, InputCommandMessage, OneWayCallCommandMessage,
    OutputCommandMessage, ProposeRunCompletionMessage, RestateEncodableMessage, RunCommandMessage,
    RunCompletionNotificationMessage, SetStateCommandMessage, StartMessage, Value,
    output_command_message, propose_run_completion_message, run_completion_notification_message,
    start_message,
};
use restate_sdk_shared_core::service_protocol::{Decoder, Encoder, MessageType, RawMessage};
use std::fmt;

const VERSION: Version = Version::V6;

/// Adds a prefix on encode, and requires it on decode.
struct PrefixCodec;

#[derive(Debug)]
struct CodecError(&'static str);

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot {}", self.0)
    }
}

impl std::error::Error for CodecError {}

impl JournalValueCodec for PrefixCodec {
    type Error = CodecError;

    fn encode(&self, value: Bytes) -> Result<Bytes, CodecError> {
        if value == "\"fail-encode\"" {
            return Err(CodecError("encode"));
        }
        Ok([b"enc:", value.as_ref()].concat().into())
    }

    async fn decode(&self, value: Bytes) -> Result<Bytes, CodecError> {
        value
            .strip_prefix(b"enc:")
            .map(Bytes::copy_from_slice)
            .ok_or(CodecError("decode"))
    }
}

struct Codec;

#[object]
impl Codec {
    #[handler]
    async fn state(&self, ctx: ObjectContext<'_>, input: String) -> HandlerResult<String> {
        let old: Option<String> = ctx.get("k").await?;
        ctx.set("k", input.clone());
        Ok(format!("{}+{input}", old.unwrap_or_default()))
    }

    #[handler]
    async fn run(&self, ctx: ObjectContext<'_>, input: String) -> HandlerResult<String> {
        ctx.set("k", input);
        Ok(ctx.run(|| async { Ok("ran".to_string()) }).await?)
    }

    #[handler]
    async fn echo(&self, _ctx: ObjectContext<'_>, input: String) -> HandlerResult<String> {
        Ok(input)
    }

    #[handler]
    async fn unit(&self, _ctx: ObjectContext<'_>) -> HandlerResult<()> {
        Ok(())
    }

    #[handler]
    async fn calls(&self, ctx: ObjectContext<'_>) -> HandlerResult<()> {
        ctx.object_client::<CodecClient>("other").unit().send();
        ctx.object_client::<CodecClient>("other")
            .echo("x".to_string())
            .send();
        Ok(ctx
            .object_client::<CodecClient>("other")
            .unit()
            .call()
            .await?)
    }
}

fn enc(json: &str) -> Bytes {
    Bytes::from(format!("enc:{json}"))
}

fn start(known_entries: u32, state: Option<Bytes>) -> StartMessage {
    StartMessage {
        id: Bytes::from_static(b"invocation-id"),
        debug_id: "inv".to_string(),
        known_entries,
        state_map: state
            .map(|value| start_message::StateEntry {
                key: Bytes::from_static(b"k"),
                value,
            })
            .into_iter()
            .collect(),
        key: "key".to_string(),
        ..Default::default()
    }
}

fn input(value: Bytes) -> InputCommandMessage {
    InputCommandMessage {
        value: Some(Value { content: value }),
        ..Default::default()
    }
}

fn encode(msg: &impl RestateEncodableMessage) -> Bytes {
    Encoder::new(VERSION).encode(msg)
}

/// Runs one invocation through an endpoint with the codec, and returns the messages it sent back.
async fn invoke(handler: &str, journal: Vec<Bytes>) -> Vec<RawMessage> {
    let endpoint = Endpoint::builder()
        .bind(Codec)
        .journal_value_codec(PrefixCodec)
        .build();
    invoke_endpoint(endpoint, handler, journal).await
}

async fn invoke_endpoint(
    endpoint: Endpoint,
    handler: &str,
    journal: Vec<Bytes>,
) -> Vec<RawMessage> {
    let request = http::Request::builder()
        .method("POST")
        .uri(format!("/invoke/Codec/{handler}"))
        .header("content-type", VERSION.content_type())
        .body(Full::new(journal.concat().into()))
        .unwrap();

    let body = endpoint
        .handle(request)
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    let mut decoder = Decoder::new(VERSION);
    decoder.push(body);
    std::iter::from_fn(|| decoder.consume_next().unwrap()).collect()
}

fn find(messages: &[RawMessage], ty: MessageType) -> RawMessage {
    messages
        .iter()
        .find(|m| m.ty() == ty)
        .unwrap_or_else(|| panic!("no {ty:?} in {messages:?}"))
        .clone()
}

fn output(messages: &[RawMessage]) -> output_command_message::Result {
    find(messages, MessageType::OutputCommand)
        .decode_to::<OutputCommandMessage>(0)
        .unwrap()
        .result
        .unwrap()
}

#[tokio::test]
async fn encodes_writes_and_decodes_reads() {
    let messages = invoke(
        "state",
        vec![
            encode(&start(1, Some(enc("\"old\"")))),
            encode(&input(enc("\"new\""))),
        ],
    )
    .await;

    let set_state = find(&messages, MessageType::SetStateCommand)
        .decode_to::<SetStateCommandMessage>(0)
        .unwrap();
    assert_eq!(set_state.value.unwrap().content, enc("\"new\""));
    assert_eq!(
        output(&messages),
        output_command_message::Result::Value(Value {
            content: enc("\"old+new\"")
        })
    );
}

#[tokio::test]
async fn encodes_run_result_on_first_execution() {
    let messages = invoke(
        "run",
        vec![encode(&start(1, None)), encode(&input(enc("\"new\"")))],
    )
    .await;

    let proposal = find(&messages, MessageType::ProposeRunCompletion)
        .decode_to::<ProposeRunCompletionMessage>(0)
        .unwrap();
    assert_eq!(
        proposal.result.unwrap(),
        propose_run_completion_message::Result::Value(enc("\"ran\""))
    );
}

#[tokio::test]
async fn replay_decodes_run_result_and_skips_payload_checks() {
    let messages = invoke(
        "run",
        vec![
            encode(&start(4, None)),
            encode(&input(enc("\"new\""))),
            // The replayed bytes differ (e.g. random IVs): payload checks are off, so no mismatch.
            encode(&SetStateCommandMessage {
                key: Bytes::from_static(b"k"),
                value: Some(Value {
                    content: enc("\"different\""),
                }),
                ..Default::default()
            }),
            encode(&RunCommandMessage {
                result_completion_id: 1,
                ..Default::default()
            }),
            encode(&RunCompletionNotificationMessage {
                completion_id: 1,
                result: Some(run_completion_notification_message::Result::Value(Value {
                    content: enc("\"ran\""),
                })),
            }),
        ],
    )
    .await;

    assert_eq!(
        output(&messages),
        output_command_message::Result::Value(Value {
            content: enc("\"ran\"")
        })
    );
}

#[tokio::test]
async fn input_decode_failure_is_terminal() {
    let messages = invoke(
        "echo",
        vec![
            encode(&start(1, None)),
            encode(&input(Bytes::from_static(b"\"not encoded\""))),
        ],
    )
    .await;

    let output_command_message::Result::Failure(failure) = output(&messages) else {
        panic!("expected a failure output");
    };
    assert_eq!(failure.code, 400);
    assert_eq!(
        failure.message,
        "Failed to decode input using journal value codec: cannot decode"
    );
    find(&messages, MessageType::End);
}

#[tokio::test]
async fn state_decode_failure_is_retryable() {
    let messages = invoke(
        "state",
        vec![
            encode(&start(1, Some(Bytes::from_static(b"\"not encoded\"")))),
            encode(&input(enc("\"new\""))),
        ],
    )
    .await;

    let error = find(&messages, MessageType::Error)
        .decode_to::<ErrorMessage>(0)
        .unwrap();
    assert_eq!(error.code, 500);
    assert!(
        messages
            .iter()
            .all(|m| m.ty() != MessageType::OutputCommand)
    );
}

#[tokio::test]
async fn output_encode_failure_is_retryable() {
    let messages = invoke(
        "echo",
        vec![
            encode(&start(1, None)),
            encode(&input(enc("\"fail-encode\""))),
        ],
    )
    .await;

    let error = find(&messages, MessageType::Error)
        .decode_to::<ErrorMessage>(0)
        .unwrap();
    assert_eq!(error.code, 500);
    assert!(
        messages
            .iter()
            .all(|m| m.ty() != MessageType::OutputCommand)
    );
}

#[tokio::test]
async fn run_decode_failure_is_retryable() {
    let messages = invoke(
        "run",
        vec![
            encode(&start(4, None)),
            encode(&input(enc("\"new\""))),
            encode(&SetStateCommandMessage {
                key: Bytes::from_static(b"k"),
                value: Some(Value {
                    content: enc("\"new\""),
                }),
                ..Default::default()
            }),
            encode(&RunCommandMessage {
                result_completion_id: 1,
                ..Default::default()
            }),
            encode(&RunCompletionNotificationMessage {
                completion_id: 1,
                result: Some(run_completion_notification_message::Result::Value(Value {
                    content: Bytes::from_static(b"\"not encoded\""),
                })),
            }),
        ],
    )
    .await;

    let error = find(&messages, MessageType::Error)
        .decode_to::<ErrorMessage>(0)
        .unwrap();
    assert_eq!(error.code, 500);
    assert!(
        error
            .message
            .starts_with("Journal value codec failed to decode")
    );
    assert!(
        messages
            .iter()
            .all(|m| m.ty() != MessageType::OutputCommand)
    );
}

#[tokio::test]
async fn empty_values_are_encoded_and_a_raw_empty_input_is_accepted() {
    // An encoded empty input, and an empty one from a caller that sends no body.
    for value in [enc(""), Bytes::new()] {
        let messages = invoke("unit", vec![encode(&start(1, None)), encode(&input(value))]).await;

        assert_eq!(
            output(&messages),
            output_command_message::Result::Value(Value { content: enc("") })
        );
    }
}

#[tokio::test]
async fn empty_call_and_send_parameters_are_encoded() {
    let messages = invoke(
        "calls",
        vec![encode(&start(1, None)), encode(&input(enc("")))],
    )
    .await;

    let sends: Vec<Bytes> = messages
        .iter()
        .filter(|m| m.ty() == MessageType::OneWayCallCommand)
        .cloned()
        .map(|m| {
            m.decode_to::<OneWayCallCommandMessage>(0)
                .unwrap()
                .parameter
        })
        .collect();
    assert_eq!(sends, vec![enc(""), enc("\"x\"")]);
    let call = find(&messages, MessageType::CallCommand)
        .decode_to::<CallCommandMessage>(0)
        .unwrap();
    assert_eq!(call.parameter, enc(""));
}

/// The inputs that discovery declares for `unit`, which takes no input, and `echo`, which does.
async fn handler_inputs(endpoint: Endpoint) -> (serde_json::Value, serde_json::Value) {
    let request = http::Request::builder()
        .uri("/discover")
        .header("accept", "application/vnd.restate.endpointmanifest.v2+json")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let body = endpoint
        .handle(request)
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    let manifest: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let input = |name: &str| {
        manifest["services"][0]["handlers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["name"] == name)
            .unwrap()["input"]
            .clone()
    };
    (input("unit"), input("echo"))
}

#[tokio::test]
async fn with_codec_no_input_handlers_accept_an_optional_body() {
    let with_codec = Endpoint::builder()
        .bind(Codec)
        .journal_value_codec(PrefixCodec)
        .build();
    let (unit, echo) = handler_inputs(with_codec).await;
    assert_eq!(
        unit,
        serde_json::json!({"contentType": "*/*", "required": false})
    );
    // A handler that takes input keeps it.
    assert_eq!(echo["contentType"], "application/json");
    assert_eq!(echo["required"], true);

    let without_codec = Endpoint::builder().bind(Codec).build();
    assert_eq!(handler_inputs(without_codec).await.0, serde_json::json!({}));
}

#[tokio::test]
async fn input_deserialization_failure_after_decode_is_terminal() {
    let messages = invoke(
        "echo",
        vec![encode(&start(1, None)), encode(&input(enc("not json")))],
    )
    .await;

    let output_command_message::Result::Failure(failure) = output(&messages) else {
        panic!("expected a failure output");
    };
    assert_eq!(failure.code, 400);
    assert!(failure.message.starts_with("Cannot decode input payload"));
}

#[tokio::test]
async fn without_codec_values_are_unchanged() {
    let endpoint = Endpoint::builder().bind(Codec).build();
    let messages = invoke_endpoint(
        endpoint,
        "state",
        vec![
            encode(&start(1, Some(Bytes::from_static(b"\"old\"")))),
            encode(&input(Bytes::from_static(b"\"new\""))),
        ],
    )
    .await;

    let set_state = find(&messages, MessageType::SetStateCommand)
        .decode_to::<SetStateCommandMessage>(0)
        .unwrap();
    assert_eq!(set_state.value.unwrap().content, "\"new\"");
    assert_eq!(
        output(&messages),
        output_command_message::Result::Value(Value {
            content: Bytes::from_static(b"\"old+new\"")
        })
    );
}
