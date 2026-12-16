use crate::context::private::SealedDurableFuture;
use crate::endpoint::ErrorInner;
use crate::endpoint::context::{ContextInternalInner, must_lock};
use restate_sdk_shared_core::{AwaitResponse, Error as CoreError, UnresolvedFuture, VM};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

/// Outcome of an [`AwaitLoop`].
pub(crate) enum AwaitOutcome {
    /// Some of the awaited handles completed, and their notifications can be taken.
    ///
    /// This doesn't mean the whole [`UnresolvedFuture`] is resolved: the owner of the loop checks
    /// which handles completed, see [`AwaitResponse::AnyCompleted`].
    Completed,
    /// The invocation got cancelled while awaiting.
    Cancelled,
}

enum State {
    /// Not polled yet.
    Init,
    /// Owns the context's await slot, see [`ContextInternalInner::awaiting`],
    /// and asks the VM to make progress with `do_await`.
    Awaiting,
    /// Owns the context's await slot. The last `do_await` said that only new input,
    /// or a run completion proposal, can make progress.
    WaitingInput,
    /// Returned [`Poll::Ready`], and doesn't own the await slot.
    Done,
}

/// The one and only loop driving the VM while user code awaits a Restate future.
///
/// User code can await a single Restate future at a time. Concurrency is achieved only through
/// Restate combinators ([`crate::select!`], [`crate::context::DurableFuturesUnordered`]), which
/// await several handles with a single `AwaitLoop`. This makes the `AwaitLoop` the only reader of
/// the input stream, and the only caller of `do_await`.
///
/// `ctx.run()` closures are executed lazily: the VM asks to execute them (`ExecuteRun`) only when
/// they're part of the awaited future. Because the closures are owned by the run futures, the
/// owner of the `AwaitLoop` passes the awaited futures on each poll, and the loop polls their run
/// closures with [`SealedDurableFuture::poll_run_closure`].
pub(crate) struct AwaitLoop {
    ctx: Arc<Mutex<ContextInternalInner>>,
    future: UnresolvedFuture,
    state: State,
}

impl AwaitLoop {
    pub(crate) fn new(ctx: Arc<Mutex<ContextInternalInner>>, future: UnresolvedFuture) -> Self {
        Self {
            ctx,
            future,
            state: State::Init,
        }
    }

    pub(crate) fn poll_await<F: SealedDurableFuture + ?Sized>(
        &mut self,
        cx: &mut Context<'_>,
        futures: &mut [Pin<&mut F>],
    ) -> Poll<Result<AwaitOutcome, ErrorInner>> {
        match self.state {
            State::Init => {
                let mut inner = must_lock!(self.ctx);
                if inner.awaiting {
                    self.state = State::Done;
                    return Poll::Ready(Err(ErrorInner::ConcurrentAwait));
                }
                inner.awaiting = true;
                self.state = State::Awaiting;
            }
            State::Awaiting | State::WaitingInput => {}
            State::Done => panic!("AwaitLoop polled after completion"),
        }

        let res = self.poll_loop(cx, futures);
        if res.is_ready() {
            self.release();
        }
        res
    }

    fn poll_loop<F: SealedDurableFuture + ?Sized>(
        &mut self,
        cx: &mut Context<'_>,
        futures: &mut [Pin<&mut F>],
    ) -> Poll<Result<AwaitOutcome, ErrorInner>> {
        loop {
            // Run closures are polled without holding the lock.
            let mut proposed_run_completion = false;
            for fut in futures.iter_mut() {
                proposed_run_completion |= fut.as_mut().poll_run_closure(cx);
            }

            let mut inner = must_lock!(self.ctx);

            // Flush what we have, notably commands, run completion proposals,
            // and the AwaitingOnMessage describing what we're waiting for,
            // before eventually blocking on input.
            inner.flush_output()?;

            if matches!(self.state, State::WaitingInput) && !proposed_run_completion {
                match inner.read.poll_recv(cx) {
                    Poll::Ready(read_result) => inner.notify_input(read_result),
                    // Either new input, or one of the executing run closures
                    // (polled with the same waker) will wake us up.
                    Poll::Pending => return Poll::Pending,
                }
            }
            self.state = State::Awaiting;

            match inner.vm.do_await(self.future.clone()) {
                Ok(AwaitResponse::AnyCompleted) => {
                    // DoProgress might cause a flip of the replaying state
                    inner.maybe_flip_span_replaying_field();
                    return Poll::Ready(Ok(AwaitOutcome::Completed));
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
                    self.state = State::WaitingInput;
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

    /// Moves to [`State::Done`], releasing the await slot if owned.
    fn release(&mut self) {
        if let State::Awaiting | State::WaitingInput =
            std::mem::replace(&mut self.state, State::Done)
        {
            // Use try_lock: this might be invoked while dropping, and we don't want to panic there.
            if let Ok(mut inner) = self.ctx.try_lock() {
                inner.awaiting = false;
            }
        }
    }
}

impl Drop for AwaitLoop {
    fn drop(&mut self) {
        self.release();
    }
}
