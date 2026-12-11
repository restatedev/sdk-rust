use crate::endpoint::ErrorInner;
use crate::endpoint::context::{ContextInternalInner, must_lock};
use restate_sdk_shared_core::{
    AwaitResponse, Error as CoreError, NotificationHandle, UnresolvedFuture, VM,
};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

/// Outcome of an [`AwaitLoop`].
pub(crate) enum AwaitOutcome {
    /// The handle at this index (in the awaited handles) is completed,
    /// and its notification can be taken.
    Completed(usize),
    /// The invocation got cancelled while awaiting.
    Cancelled,
}

/// The one and only loop driving the VM while user code awaits a Restate future.
///
/// User code can await a single Restate future at a time. Concurrency is achieved only through
/// Restate combinators ([`crate::select!`], [`crate::context::DurableFuturesUnordered`]), which
/// await several handles with a single `AwaitLoop`. This makes the `AwaitLoop` the only reader of
/// the input stream, and the only caller of `do_await`.
///
/// `ctx.run()` closures are executed lazily: the VM asks to execute them (`ExecuteRun`) only when
/// they're part of the awaited handles. Because the closures are owned by the run futures, the
/// owner of the `AwaitLoop` passes a `poll_run_closures` function, which polls the run closures
/// of the awaited futures and returns `true` if any of them completed (proposing its result).
pub(crate) struct AwaitLoop {
    ctx: Arc<Mutex<ContextInternalInner>>,
    handles: Vec<NotificationHandle>,
    /// If true, await the single handle, otherwise the first completed among the handles.
    single: bool,
    /// Whether this loop owns the context's await slot, see [`ContextInternalInner::awaiting`].
    registered: bool,
    /// The last `do_await` said only new input can make progress (or a run completion proposal).
    waiting_input: bool,
}

impl AwaitLoop {
    pub(crate) fn single(
        ctx: Arc<Mutex<ContextInternalInner>>,
        handle: NotificationHandle,
    ) -> Self {
        Self::new(ctx, vec![handle], true)
    }

    pub(crate) fn first_completed(
        ctx: Arc<Mutex<ContextInternalInner>>,
        handles: Vec<NotificationHandle>,
    ) -> Self {
        Self::new(ctx, handles, false)
    }

    fn new(
        ctx: Arc<Mutex<ContextInternalInner>>,
        handles: Vec<NotificationHandle>,
        single: bool,
    ) -> Self {
        Self {
            ctx,
            handles,
            single,
            registered: false,
            waiting_input: false,
        }
    }

    pub(crate) fn poll_await(
        &mut self,
        cx: &mut Context<'_>,
        mut poll_run_closures: impl FnMut(&mut Context<'_>) -> bool,
    ) -> Poll<Result<AwaitOutcome, ErrorInner>> {
        if !self.registered {
            let mut inner = must_lock!(self.ctx);
            if inner.awaiting {
                return Poll::Ready(Err(ErrorInner::ConcurrentAwait));
            }
            inner.awaiting = true;
            self.registered = true;
        }

        let res = self.poll_await_inner(cx, &mut poll_run_closures);
        if res.is_ready() {
            self.unregister();
        }
        res
    }

    fn poll_await_inner(
        &mut self,
        cx: &mut Context<'_>,
        poll_run_closures: &mut impl FnMut(&mut Context<'_>) -> bool,
    ) -> Poll<Result<AwaitOutcome, ErrorInner>> {
        loop {
            // Run closures are polled without holding the lock.
            let proposed_run_completion = poll_run_closures(cx);

            let mut inner = must_lock!(self.ctx);

            // Unless a run completion was proposed, only new input can make progress.
            if self.waiting_input && !proposed_run_completion {
                match inner.read.poll_recv(cx) {
                    Poll::Ready(read_result) => inner.notify_input(read_result),
                    Poll::Pending => return Poll::Pending,
                }
            }
            self.waiting_input = false;

            // Flush what we have, notably commands and run completion proposals,
            // before eventually blocking.
            inner.flush_output()?;

            let unresolved_future = if self.single {
                UnresolvedFuture::Single(self.handles[0])
            } else {
                UnresolvedFuture::FirstCompleted(
                    self.handles
                        .iter()
                        .copied()
                        .map(UnresolvedFuture::Single)
                        .collect(),
                )
            };
            match inner.vm.do_await(unresolved_future) {
                Ok(AwaitResponse::AnyCompleted) => {
                    // DoProgress might cause a flip of the replaying state
                    inner.maybe_flip_span_replaying_field();
                    let idx = self
                        .handles
                        .iter()
                        .position(|h| inner.vm.is_completed(*h))
                        .expect(
                            "This is not supposed to happen, none of the awaited handles is completed even though do_await returned AnyCompleted",
                        );
                    return Poll::Ready(Ok(AwaitOutcome::Completed(idx)));
                }
                Ok(AwaitResponse::ExecuteRun(handle)) => {
                    // Mark the run as to execute, and loop to poll the run closures, starting it.
                    inner.runs_to_execute.insert(handle);
                }
                Ok(AwaitResponse::CancelSignalReceived) => {
                    return Poll::Ready(Ok(AwaitOutcome::Cancelled));
                }
                Ok(AwaitResponse::WaitingExternalProgress {
                    waiting_input: true,
                    ..
                }) => {
                    // do_await buffered an AwaitingOnMessage describing what we're
                    // suspending on; flush it to the runtime before we block on input,
                    // otherwise the runtime never learns what we're waiting for.
                    inner.flush_output()?;
                    match inner.read.poll_recv(cx) {
                        Poll::Ready(read_result) => inner.notify_input(read_result),
                        Poll::Pending => {
                            // Either new input, or one of the executing run closures
                            // (polled with the same waker) will wake us up.
                            self.waiting_input = true;
                            return Poll::Pending;
                        }
                    }
                }
                Ok(AwaitResponse::WaitingExternalProgress {
                    waiting_run_proposal: true,
                    ..
                }) => {
                    // Input is closed, and some run closure is executing:
                    // it will wake us up once it completes, and the next poll will propose it.
                    //
                    // TODO(release_run) with a future shared-core where "suspensions await all ongoing
                    //  ctx.run()", this can also be a run that's not part of this await (e.g. the loser of a
                    //  previous select!, kept or dropped by the user), which nobody polls.
                    //  Once shared-core exposes a way to release an executing run, call it for the
                    //  started-but-unfinished runs at the end of each await and on run future drop.
                    return Poll::Pending;
                }
                Ok(
                    r @ (AwaitResponse::WaitingExternalProgress { .. }
                    | AwaitResponse::EphemeralNotificationReady(_)),
                ) => {
                    return Poll::Ready(Err(CoreError::new(
                        500u16,
                        format!("Unexpected await response {r:?}, this is an SDK bug"),
                    )
                    .into()));
                }
                Err(e) => {
                    return Poll::Ready(Err(e.into()));
                }
            }
        }
    }

    fn unregister(&mut self) {
        if self.registered {
            self.registered = false;
            // Use try_lock: this might be invoked while dropping, and we don't want to panic there.
            if let Ok(mut inner) = self.ctx.try_lock() {
                inner.awaiting = false;
            }
        }
    }
}

impl Drop for AwaitLoop {
    fn drop(&mut self) {
        self.unregister();
    }
}
