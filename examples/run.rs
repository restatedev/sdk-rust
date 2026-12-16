use restate_sdk::prelude::*;
use std::collections::HashMap;

struct RunExample(reqwest::Client);

#[service]
impl RunExample {
    #[handler]
    async fn do_run(
        &self,
        context: Context<'_>,
    ) -> Result<Json<HashMap<String, String>>, HandlerError> {
        let res = context
            .run(|| async move {
                let req = self.0.get("https://httpbin.org/ip").build()?;

                let res = self
                    .0
                    .execute(req)
                    .await?
                    .json::<HashMap<String, String>>()
                    .await?;

                Ok(Json::from(res))
            })
            .name("get_ip")
            .await?
            .into_inner();

        Ok(res.into())
    }
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt::init();
    serve(
        Endpoint::builder()
            .bind(RunExample(reqwest::Client::new()))
            .build(),
    )
    .await
}
