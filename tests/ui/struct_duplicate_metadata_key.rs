use restate_sdk::prelude::*;

struct DuplicateMetadataKey;

// The same metadata key can't be set twice.
#[service(metadata(team = "payments", "team" = "billing"))]
impl DuplicateMetadataKey {
    #[handler]
    async fn greet(&self, _ctx: Context<'_>) -> HandlerResult<()> {
        Ok(())
    }
}

fn main() {}
