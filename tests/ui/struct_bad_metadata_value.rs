use restate_sdk::prelude::*;

struct BadMetadataValue;

#[service]
impl BadMetadataValue {
    // Metadata values must be string literals.
    #[handler(metadata(retries = 3))]
    async fn greet(&self, _ctx: Context<'_>) -> HandlerResult<()> {
        Ok(())
    }
}

fn main() {}
