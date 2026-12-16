use restate_sdk::prelude::*;
use std::time::Duration;
use tracing::info;
use tracing_subscriber::{Layer, layer::SubscriberExt, util::SubscriberInitExt};

struct Greeter;

#[service]
impl Greeter {
    #[handler]
    async fn greet(&self, ctx: Context<'_>, name: String) -> Result<String, HandlerError> {
        info!("Before sleep");
        ctx.sleep(Duration::from_secs(61)).await?; // More than suspension timeout to trigger replay
        info!("After sleep");
        Ok(format!("Greetings {name}"))
    }
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info,restate_sdk=debug".into());
    let replay_filter = restate_sdk::filter::ReplayAwareFilter;
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_filter(env_filter)
                .with_filter(replay_filter),
        )
        .init();
    serve(Endpoint::builder().bind(Greeter).build()).await
}
