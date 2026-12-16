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
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Install a subscriber so the startup lines (including how to register the
    // deployment) are printed.
    tracing_subscriber::fmt::init();

    // Reads the connect key from RESTATE_CONNECT_KEY and the deployment name from
    // RESTATE_CONNECT_NAME. Under the Restate operator, its RESTATE_INPROC_* variables
    // are used instead. Runs until SIGINT or SIGTERM.
    connect(Endpoint::builder().bind(Greeter).build()).await?;

    Ok(())
}
