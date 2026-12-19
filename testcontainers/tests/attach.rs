//! Attaching from a handler to an invocation by its idempotency key
//! (`Request::attach`).

use restate_sdk::ingress::ReqwestClient;
use restate_sdk::prelude::*;
use restate_sdk_testcontainers::TestEnvironment;

struct Counter;

#[object]
impl Counter {
    /// Counts its own runs.
    #[handler]
    async fn bump(&self, ctx: ObjectContext<'_>) -> HandlerResult<u32> {
        let n = ctx.get::<u32>("n").await?.unwrap_or_default() + 1;
        ctx.set("n", n);
        Ok(n)
    }

    #[handler]
    async fn count(&self, ctx: SharedObjectContext<'_>) -> HandlerResult<u32> {
        Ok(ctx.get::<u32>("n").await?.unwrap_or_default())
    }
}

struct Caller;

#[service]
impl Caller {
    /// Calls `Counter/bump` under an idempotency key, then attaches to the same
    /// request: both answers are the one run's.
    #[handler]
    async fn call_then_attach(&self, ctx: Context<'_>, key: String) -> HandlerResult<String> {
        let called = ctx
            .object_client::<CounterClient>("c")
            .bump()
            .idempotency_key(key.clone())
            .call()
            .await?;
        let attached = ctx
            .object_client::<CounterClient>("c")
            .bump()
            .idempotency_key(key)
            .attach()
            .await?;
        Ok(format!("{called} {attached}"))
    }

    /// Attaches under a key no request used: nothing runs, and the attach fails.
    #[handler]
    async fn attach_unknown(&self, ctx: Context<'_>, key: String) -> HandlerResult<String> {
        let attached = ctx
            .object_client::<CounterClient>("c")
            .bump()
            .idempotency_key(key)
            .attach()
            .await;
        Ok(match attached {
            Ok(n) => format!("attached {n}"),
            Err(e) => format!("failed {}", e.code()),
        })
    }
}

#[tokio::test]
async fn attach_by_idempotency_key() {
    let endpoint = Endpoint::builder().bind(Counter).bind(Caller).build();
    let test_environment = TestEnvironment::new()
        .with_container(
            "docker.io/restatedev/restate".to_string(),
            "latest".to_string(),
        )
        .start(endpoint)
        .await
        .unwrap();
    let client = ReqwestClient::connect(test_environment.ingress_url().parse().unwrap()).unwrap();
    let caller = CallerIngressClient::from_client(client.clone());
    let counter = CounterIngressClient::from_client(client, "c");

    let answers = caller
        .call_then_attach("k1".to_owned())
        .call()
        .await
        .unwrap()
        .into_body()
        .unwrap();
    assert_eq!(answers, "1 1");

    let unknown = caller
        .attach_unknown("never-used".to_owned())
        .call()
        .await
        .unwrap()
        .into_body()
        .unwrap();
    assert_eq!(unknown, "failed 404");

    // `bump` ran once: neither attach started an invocation.
    let count = counter.count().call().await.unwrap().into_body().unwrap();
    assert_eq!(count, 1);
}
