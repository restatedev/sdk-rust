use restate_sdk::prelude::*;

pub struct MyService;

#[service]
impl MyService {
    #[handler]
    async fn my_handler(&self, _ctx: Context<'_>, greeting: String) -> Result<String, HandlerError> {
        Ok(format!("{greeting}!"))
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();
    #[cfg(feature = "http_server")]
    serve(Endpoint::builder().bind(MyService).build())
        .await
        .unwrap();
}
