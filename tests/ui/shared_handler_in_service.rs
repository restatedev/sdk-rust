use restate_sdk::prelude::*;

#[service]
trait SharedHandlerInService {
    #[shared]
    async fn my_handler() -> HandlerResult<()>;
}

struct SharedHandlerInServiceImpl;

impl SharedHandlerInService for SharedHandlerInServiceImpl {
    async fn my_handler(&self, _: Context<'_>) -> HandlerResult<()> {
        Ok(())
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();
    serve(
        Endpoint::builder()
            .with_service(SharedHandlerInServiceImpl.serve())
            .build(),
    )
    .await
    .unwrap();
}