use crate::context::private::SealedDurableFuture;
use crate::errors::TerminalError;
use std::future::Future;
use std::pin::Pin;

/// Awaits the first completed of `futures`, returning its index. While awaiting, the `ctx.run()`
/// closures of the futures, if any, are executed concurrently. Used by [`crate::select!`].
pub fn select<'a>(
    futures: Vec<Pin<&'a mut (dyn SealedDurableFuture + Send + 'a)>>,
) -> impl Future<Output = Result<usize, TerminalError>> + Send + 'a {
    let ctx = futures
        .first()
        .expect("select! has at least one branch")
        .inner_context();
    ctx.select(futures)
}
