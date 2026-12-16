//! # Journal value codec
//!
//! A [`JournalValueCodec`] transforms the bytes of journal values, for example to encrypt them
//! before they reach Restate.
//!
//! Note: This API is in preview and subject to changes.

use bytes::Bytes;
use std::error::Error;
use std::future::Future;

/// Transforms journal values: [`encode`](Self::encode) runs after serialization, and
/// [`decode`](Self::decode) runs before deserialization.
///
/// It applies to handler input and output, state, call parameters and results, send parameters,
/// `ctx.run` results, awakeables, signals and promises. It doesn't apply to failures, headers or
/// state keys.
///
/// Register it on the endpoint with [`Builder::journal_value_codec`], and on the ingress client
/// with [`ClientBuilder::journal_value_codec`].
///
/// [`Builder::journal_value_codec`]: crate::endpoint::Builder::journal_value_codec
/// [`ClientBuilder::journal_value_codec`]: crate::ingress::ClientBuilder::journal_value_codec
///
/// Every reader of these values must use the same codec: services, ingress clients, other SDKs.
///
/// Setting a codec disables Restate's payload non-determinism checks, because encoded bytes can
/// differ on replay (e.g. random IVs).
///
/// Handler input that serializes to nothing (`()`, `None`, empty bytes) isn't encoded, because
/// Restate requires an empty body for handlers that take no input. Other empty values, such as a
/// `()` handler output, are encoded.
///
/// Note: This API is in preview and subject to changes.
///
/// ```rust
/// use bytes::Bytes;
/// use restate_sdk::codec::JournalValueCodec;
///
/// struct MyCodec;
///
/// impl JournalValueCodec for MyCodec {
///     type Error = std::io::Error;
///
///     fn encode(&self, value: Bytes) -> Result<Bytes, Self::Error> {
///         Ok(value) // e.g. encrypt
///     }
///
///     async fn decode(&self, value: Bytes) -> Result<Bytes, Self::Error> {
///         Ok(value) // e.g. decrypt, fetching the key if needed
///     }
/// }
/// ```
pub trait JournalValueCodec: Send + Sync + 'static {
    type Error: Error + Send + Sync + 'static;

    /// Encodes a serialized value. In a handler, a failure fails the attempt, and Restate retries
    /// it.
    fn encode(&self, value: Bytes) -> Result<Bytes, Self::Error>;

    /// Decodes a value before deserialization. In a handler, a failure fails the attempt, and
    /// Restate retries it, except on the handler input, where it fails the invocation with a
    /// terminal error.
    fn decode(&self, value: Bytes) -> impl Future<Output = Result<Bytes, Self::Error>> + Send;
}
