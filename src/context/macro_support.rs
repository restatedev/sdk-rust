use crate::endpoint::ContextInternal;
use restate_sdk_shared_core::NotificationHandle;
use std::task::Context;

// Sealed future trait, used by select statement
#[doc(hidden)]
pub trait SealedDurableFuture {
    fn inner_context(&self) -> ContextInternal;
    fn handle(&self) -> NotificationHandle;

    /// Polls the `ctx.run()` closure backing this future, if any, starting it if the VM asked to
    /// execute it. Returns true if the closure completed, and its result was proposed.
    ///
    /// Used by the Restate combinators to execute the run closures of the awaited futures
    /// concurrently. Implementations must not move out of `self`, as this might be invoked
    /// on a pinned future.
    fn poll_run_closure(&mut self, _cx: &mut Context<'_>) -> bool {
        false
    }
}
