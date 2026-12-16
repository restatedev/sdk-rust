//! Encrypts journal values with the AWS KMS codec in `codec.rs`, set on the endpoint and on the
//! ingress client with `journal_value_codec`.
//!
//! ```text
//! export KMS_KEY_ID=alias/my-key
//! cargo run --example kms_codec --features reqwest-client
//! restate deployments register http://localhost:9080
//! cargo run --example kms_codec --features reqwest-client -- save alice 'my secret'
//! cargo run --example kms_codec --features reqwest-client -- read alice
//! ```

mod codec;

use codec::KmsCodec;
use restate_sdk::ingress::Client;
use restate_sdk::prelude::*;

/// A virtual object whose input, output, state and run results are all encrypted.
struct SecretNotes;

#[object]
impl SecretNotes {
    #[handler]
    async fn save(&self, ctx: ObjectContext<'_>, note: String) -> HandlerResult<String> {
        ctx.set("note", note.clone());
        let audit = ctx
            .run(|| async move { Ok(format!("saved {} bytes", note.len())) })
            .name("audit")
            .await?;
        Ok(audit)
    }

    #[handler]
    async fn read(&self, ctx: SharedObjectContext<'_>) -> HandlerResult<Option<String>> {
        Ok(ctx.get("note").await?)
    }
}

const USAGE: &str = "usage: kms_codec [save KEY NOTE | read KEY]";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();

    let key_id = std::env::var("KMS_KEY_ID")
        .map_err(|_| "set KMS_KEY_ID to the ID, ARN or alias of the KMS key that wraps the DEKs")?;
    let config = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
    let codec = KmsCodec::new(aws_sdk_kms::Client::new(&config), key_id).await?;

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        // The service encodes and decodes every journal value with the codec.
        let endpoint = Endpoint::builder()
            .bind(SecretNotes)
            .journal_value_codec(codec)
            .build();
        HttpServer::new(endpoint)
            .listen_and_serve("0.0.0.0:9080".parse()?)
            .await;
        return Ok(());
    }

    // Request bodies and responses are encrypted too, so the client needs the same codec.
    let client = Client::builder("http://localhost:8080".parse()?, reqwest::Client::new())
        .journal_value_codec(codec)
        .build()?;
    match &args[..] {
        [command, key, note] if command == "save" => {
            let notes = SecretNotesIngressClient::from_client(client, key.clone());
            println!("{}", notes.save(note.clone()).call().await?.into_body()?);
        }
        [command, key] if command == "read" => {
            let notes = SecretNotesIngressClient::from_client(client, key.clone());
            println!("{:?}", notes.read().call().await?.into_body()?);
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}
