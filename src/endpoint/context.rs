use crate::context::private::SealedDurableFuture;
use crate::context::{
    CallFuture, DurableFuture, InvocationHandle, Request, RequestTarget, RunClosure, RunFuture,
    RunRetryPolicy, SendHandle,
};
use crate::endpoint::futures::await_loop::{AwaitLoop, AwaitOutcome};
use crate::endpoint::futures::durable_future_impl::DurableFutureImpl;
use crate::endpoint::futures::intercept_error::InterceptErrorFuture;
use crate::endpoint::futures::trap::TrapFuture;
use crate::endpoint::handler_state::HandlerStateNotifier;
use crate::endpoint::{
    BoxError, BoxedJournalValueCodec, Error, ErrorInner, InputReceiver, OutputSender,
};
use crate::errors::{HandlerErrorInner, HandlerResult, TerminalError};
use crate::serde::{Deserialize, Serialize};
use bytes::Bytes;
use futures::FutureExt;
use futures::future::{BoxFuture, Either, Shared};
use pin_project_lite::pin_project;
use restate_sdk_shared_core::{
    AttachInvocationTarget, AwakeableHandle, CoreVM, Error as CoreError, Header, NonEmptyValue,
    NotificationHandle, OnMaxAttempts, PayloadOptions, RetryPolicy, RunExitResult, RunHandle,
    Target, TerminalFailure, UnresolvedFuture, VM, Value,
};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::future::{Future, poll_fn};
use std::marker::PhantomData;
use std::mem;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, ready};
use std::time::Duration;
// wasm32-unknown-unknown has no std clock: `std::time::{Instant, SystemTime}::now()`
// abort with "time not implemented on this platform". `web_time` exposes the same API
// backed by `performance.now()` / `Date.now()`. Guarded by `just check-wasm32`.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use std::time::{Instant, SystemTime};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use web_time::{Instant, SystemTime};

pub struct ContextInternalInner {
    pub(crate) vm: CoreVM,
    pub(crate) read: InputReceiver,
    pub(crate) write: OutputSender,
    pub(super) handler_state: HandlerStateNotifier,

    /// True while user code is awaiting a Restate future, see [AwaitLoop].
    /// User code can await only one Restate future at a time.
    pub(crate) awaiting: bool,
    /// Runs the VM asked to execute (`AwaitResponse::ExecuteRun`), whose closure didn't start yet.
    pub(crate) runs_to_execute: HashSet<NotificationHandle>,

    /// We remember here the state of the span replaying field state, because setting it might be expensive (it's guarded behind locks and other stuff).
    /// For details, see [ContextInternalInner::maybe_flip_span_replaying_field]
    pub(super) span_replaying_field_state: bool,
}

impl ContextInternalInner {
    fn new(
        vm: CoreVM,
        read: InputReceiver,
        write: OutputSender,
        handler_state: HandlerStateNotifier,
    ) -> Self {
        Self {
            vm,
            read,
            write,
            handler_state,
            awaiting: false,
            runs_to_execute: HashSet::new(),
            span_replaying_field_state: false,
        }
    }

    /// Write out the output buffered in the VM.
    pub(crate) fn flush_output(&mut self) -> Result<(), ErrorInner> {
        // Skip empty buffers: take_output returns an empty buffer when there's
        // nothing to send (e.g. while replaying completed entries). Sending it
        // would emit an empty HTTP/2 DATA frame per replayed await, which some
        // proxies (e.g. Envoy) reject when consecutive. See sdk-rust#114.
        let b = self.vm.take_output();
        if !b.is_empty() && !self.write.send(b) {
            return Err(ErrorInner::Suspended);
        }
        Ok(())
    }

    /// Pass the result of reading the input stream to the VM.
    pub(crate) fn notify_input(&mut self, read_result: Option<Result<Bytes, BoxError>>) {
        match read_result {
            Some(Ok(b)) => self.vm.notify_input(b),
            Some(Err(e)) => self.vm.notify_error(
                CoreError::new(500u16, format!("Error when reading the body {e:?}",)),
                None,
            ),
            None => self.vm.notify_input_closed(),
        }
    }

    pub(super) fn fail(&mut self, e: Error) {
        self.maybe_flip_span_replaying_field();
        self.vm.notify_error(
            CoreError::new(500u16, e.0.to_string())
                .with_stacktrace(Cow::<str>::Owned(format!("{:#}", e.0))),
            None,
        );
        self.handler_state.mark_error(e);
    }

    /// Fails the invocation with a terminal error, because the input can't be deserialized.
    fn fail_input(&mut self, err: TerminalError) {
        let cause = ErrorInner::Deserialization {
            syscall: "input",
            err: err.0.clone().into(),
        };
        self.fail_input_with_cause(err, cause);
    }

    /// Fails the invocation with a terminal error, because the input can't be read.
    fn fail_input_with_cause(&mut self, err: TerminalError, cause: ErrorInner) {
        let _ = self.vm.sys_write_output(
            NonEmptyValue::Failure(err.into()),
            PayloadOptions::default(),
        );
        let _ = self.vm.sys_end();
        // This causes the trap, plus logs the error
        self.handler_state.mark_error(cause.into());
    }

    pub(super) fn maybe_flip_span_replaying_field(&mut self) {
        if !self.span_replaying_field_state && self.vm.state().is_replaying() {
            tracing::Span::current().record("restate.sdk.is_replaying", true);
            self.span_replaying_field_state = true;
        } else if self.span_replaying_field_state && !self.vm.state().is_replaying() {
            tracing::Span::current().record("restate.sdk.is_replaying", false);
            self.span_replaying_field_state = false;
        }
    }
}

#[allow(unused)]
const fn is_send_sync<T: Send + Sync>() {}
const _: () = is_send_sync::<ContextInternal>();

macro_rules! must_lock {
    ($mutex:expr) => {
        $mutex.try_lock().expect("You're trying to use the restate context in parallel (e.g. from another task/thread) while awaiting a future. This is not supported!")
    };
}
pub(crate) use must_lock;

macro_rules! unwrap_or_trap {
    ($inner_lock:expr, $res:expr) => {
        match $res {
            Ok(t) => t,
            Err(e) => {
                $inner_lock.fail(e.into());
                return Either::Right(TrapFuture::default());
            }
        }
    };
}

macro_rules! unwrap_or_trap_durable_future {
    ($ctx:expr, $inner_lock:expr, $res:expr) => {
        match $res {
            Ok(t) => t,
            Err(e) => {
                $inner_lock.fail(e.into());
                return DurableFutureImpl::new(
                    $ctx.clone(),
                    NotificationHandle::from(u32::MAX),
                    Either::Right(TrapFuture::default()),
                );
            }
        }
    };
}

#[derive(Debug, Eq, PartialEq)]
pub struct InputMetadata {
    pub invocation_id: String,
    pub random_seed: u64,
    pub key: String,
    pub headers: http::HeaderMap<String>,
    pub scope: Option<String>,
    pub limit_key: Option<String>,
    pub idempotency_key: Option<String>,
}

impl From<RequestTarget> for Target {
    fn from(value: RequestTarget) -> Self {
        match value {
            RequestTarget::Service { name, handler } => Target {
                service: name,
                handler,
                key: None,
                idempotency_key: None,
                scope: None,
                limit_key: None,
                headers: vec![],
            },
            RequestTarget::Object { name, key, handler } => Target {
                service: name,
                handler,
                key: Some(key),
                idempotency_key: None,
                scope: None,
                limit_key: None,
                headers: vec![],
            },
            RequestTarget::Workflow { name, key, handler } => Target {
                service: name,
                handler,
                key: Some(key),
                idempotency_key: None,
                scope: None,
                limit_key: None,
                headers: vec![],
            },
        }
    }
}

/// Internal context interface.
///
/// For the high level interfaces, look at [`crate::context`].
#[derive(Clone)]
pub struct ContextInternal {
    svc_name: String,
    handler_name: String,
    inner: Arc<Mutex<ContextInternalInner>>,
    journal_value_codec: Option<BoxedJournalValueCodec>,
}

impl ContextInternal {
    pub(super) fn new(
        vm: CoreVM,
        svc_name: String,
        handler_name: String,
        read: InputReceiver,
        write: OutputSender,
        handler_state: HandlerStateNotifier,
        journal_value_codec: Option<BoxedJournalValueCodec>,
    ) -> Self {
        Self {
            svc_name,
            handler_name,
            inner: Arc::new(Mutex::new(ContextInternalInner::new(
                vm,
                read,
                write,
                handler_state,
            ))),
            journal_value_codec,
        }
    }

    /// Serializes a journal value, then encodes it with the codec, if one is set.
    ///
    /// Call it before taking the lock: the codec is user code.
    fn serialize_journal_value<T: Serialize>(
        &self,
        syscall: &'static str,
        t: &T,
    ) -> Result<Bytes, Error> {
        let value = t
            .serialize()
            .map_err(|e| Error::serialization(syscall, e))?;
        self.encode_journal_value(value)
    }

    /// Like [`Self::serialize_journal_value`], but leaves an empty input as is, because Restate
    /// requires an empty body for handlers that take no input.
    fn serialize_input<T: Serialize>(&self, syscall: &'static str, t: &T) -> Result<Bytes, Error> {
        let value = t
            .serialize()
            .map_err(|e| Error::serialization(syscall, e))?;
        if value.is_empty() {
            return Ok(value);
        }
        self.encode_journal_value(value)
    }

    fn encode_journal_value(&self, value: Bytes) -> Result<Bytes, Error> {
        match &self.journal_value_codec {
            Some(codec) => codec
                .encode(value)
                .map_err(|err| ErrorInner::JournalValueCodec { op: "encode", err }.into()),
            None => Ok(value),
        }
    }

    fn get_async_result(
        &self,
        handle: NotificationHandle,
    ) -> impl Future<Output = Result<Value, Error>> + Send + use<> {
        let ctx = Arc::clone(&self.inner);
        let journal_value_codec = self.journal_value_codec.clone();
        let mut await_loop = AwaitLoop::new(Arc::clone(&ctx), handle.into());
        let value_future = poll_fn(move |cx| {
            // No run closures to poll.
            Poll::Ready(
                match ready!(await_loop.poll_await::<dyn SealedDurableFuture>(cx, &mut [])) {
                    Ok(AwaitOutcome::Completed) => must_take_notification(&ctx, handle),
                    Ok(AwaitOutcome::Cancelled) => Ok(Value::Failure(cancelled_failure())),
                    Err(e) => Err(e.into()),
                },
            )
        });
        async move {
            // The await loop is done here, so decoding doesn't hold the await slot.
            match value_future.await? {
                Value::Success(value) => decode_journal_value(journal_value_codec, value)
                    .await
                    .map(Value::Success),
                value => Ok(value),
            }
        }
    }

    pub fn service_name(&self) -> &str {
        &self.svc_name
    }

    pub fn handler_name(&self) -> &str {
        &self.handler_name
    }

    pub fn input<T: Deserialize>(&self) -> impl Future<Output = (T, InputMetadata)> {
        let mut inner_lock = must_lock!(self.inner);
        let input_result = inner_lock
            .vm
            .sys_input()
            .map_err(ErrorInner::VM)
            .map(|raw_input| {
                let headers = http::HeaderMap::<String>::try_from(
                    &raw_input
                        .headers
                        .into_iter()
                        .map(|h| (h.key.to_string(), h.value.to_string()))
                        .collect::<HashMap<String, String>>(),
                )
                .map_err(|e| {
                    TerminalError::new_with_code(400, format!("Cannot decode headers: {e:?}"))
                })?;

                Ok::<_, TerminalError>((
                    raw_input.input,
                    InputMetadata {
                        invocation_id: raw_input.invocation_id,
                        random_seed: raw_input.random_seed,
                        key: raw_input.key,
                        headers,
                        scope: raw_input.scope,
                        limit_key: raw_input.limit_key,
                        idempotency_key: raw_input.idempotency_key,
                    },
                ))
            });
        inner_lock.maybe_flip_span_replaying_field();

        let (input, metadata) = match input_result {
            Ok(Ok(i)) => i,
            Ok(Err(err)) => {
                inner_lock.fail_input(err);
                return Either::Right(TrapFuture::default());
            }
            Err(e) => {
                inner_lock.fail(e.into());
                return Either::Right(TrapFuture::default());
            }
        };
        drop(inner_lock);

        let ctx = self.clone();
        Either::Left(async move {
            // An empty input isn't encoded: Restate requires it for handlers that take no input.
            // Like a deserialization failure, an input decode failure is terminal.
            let codec = ctx
                .journal_value_codec
                .clone()
                .filter(|_| !input.is_empty());
            let mut input = match decode_journal_value(codec, input).await {
                Ok(input) => input,
                Err(e) => {
                    // Show the codec's own error, not the SDK error that wraps it.
                    let message = match &e.0 {
                        ErrorInner::JournalValueCodec { err, .. } => err.to_string(),
                        other => other.to_string(),
                    };
                    must_lock!(ctx.inner).fail_input_with_cause(
                        TerminalError::new_with_code(
                            400,
                            format!("Failed to decode input using journal value codec: {message}"),
                        ),
                        e.0,
                    );
                    return TrapFuture::default().await;
                }
            };

            match T::deserialize(&mut input) {
                Ok(t) => (t, metadata),
                Err(e) => {
                    must_lock!(ctx.inner).fail_input(TerminalError::new_with_code(
                        400,
                        format!("Cannot decode input payload: {e:?}"),
                    ));
                    TrapFuture::default().await
                }
            }
        })
    }

    pub fn get<T: Deserialize>(
        &self,
        key: &str,
    ) -> impl Future<Output = Result<Option<T>, TerminalError>> + Send {
        let mut inner_lock = must_lock!(self.inner);
        let handle = unwrap_or_trap!(
            inner_lock,
            inner_lock
                .vm
                .sys_state_get(key.to_owned(), None, PayloadOptions::default())
        );
        inner_lock.maybe_flip_span_replaying_field();

        let poll_future = self.get_async_result(handle).map(|res| match res {
            Ok(Value::Void) => Ok(Ok(None)),
            Ok(Value::Success(mut s)) => {
                let t =
                    T::deserialize(&mut s).map_err(|e| Error::deserialization("get_state", e))?;
                Ok(Ok(Some(t)))
            }
            Ok(Value::Failure(f)) => Ok(Err(f.into())),
            Ok(v) => Err(ErrorInner::UnexpectedValueVariantForSyscall {
                variant: <&'static str>::from(v),
                syscall: "get_state",
            }
            .into()),
            Err(e) => Err(e),
        });

        Either::Left(InterceptErrorFuture::new(self.clone(), poll_future))
    }

    pub fn get_keys(&self) -> impl Future<Output = Result<Vec<String>, TerminalError>> + Send {
        let mut inner_lock = must_lock!(self.inner);
        let handle = unwrap_or_trap!(inner_lock, inner_lock.vm.sys_state_get_keys(None,));
        inner_lock.maybe_flip_span_replaying_field();

        let poll_future = self.get_async_result(handle).map(|res| match res {
            Ok(Value::Failure(f)) => Ok(Err(f.into())),
            Ok(Value::StateKeys(s)) => Ok(Ok(s)),
            Ok(v) => Err(ErrorInner::UnexpectedValueVariantForSyscall {
                variant: <&'static str>::from(v),
                syscall: "get_keys",
            }
            .into()),
            Err(e) => Err(e),
        });

        Either::Left(InterceptErrorFuture::new(self.clone(), poll_future))
    }

    pub fn set<T: Serialize>(&self, key: &str, t: T) {
        let value = self.serialize_journal_value("set_state", &t);
        let mut inner_lock = must_lock!(self.inner);
        match value {
            Ok(b) => {
                let _ =
                    inner_lock
                        .vm
                        .sys_state_set(key.to_owned(), b, None, PayloadOptions::default());
                inner_lock.maybe_flip_span_replaying_field();
            }
            Err(e) => {
                inner_lock.fail(e);
            }
        }
    }

    pub fn clear(&self, key: &str) {
        let mut inner_lock = must_lock!(self.inner);
        let _ = inner_lock.vm.sys_state_clear(key.to_string(), None);
        inner_lock.maybe_flip_span_replaying_field();
    }

    pub fn clear_all(&self) {
        let mut inner_lock = must_lock!(self.inner);
        let _ = inner_lock.vm.sys_state_clear_all(None);
        inner_lock.maybe_flip_span_replaying_field();
    }

    /// Awaits the first completed of `futures`, returning its index. While awaiting, the
    /// `ctx.run()` closures of the futures, if any, are executed concurrently.
    /// Used by [`crate::select!`] and [`crate::context::DurableFuturesUnordered`].
    pub(crate) fn select<'a, F>(
        &self,
        mut futures: Vec<Pin<&'a mut F>>,
    ) -> impl Future<Output = Result<usize, TerminalError>> + use<'a, F>
    where
        F: SealedDurableFuture + ?Sized + 'a,
    {
        let handles: Vec<_> = futures.iter().map(|f| f.handle()).collect();
        let ctx = Arc::clone(&self.inner);
        let mut await_loop = AwaitLoop::new(
            Arc::clone(&ctx),
            UnresolvedFuture::FirstCompleted(
                handles
                    .iter()
                    .copied()
                    .map(UnresolvedFuture::Single)
                    .collect(),
            ),
        );
        InterceptErrorFuture::new(
            self.clone(),
            poll_fn(move |cx| {
                Poll::Ready(match ready!(await_loop.poll_await(cx, &mut futures)) {
                    Ok(AwaitOutcome::Completed) => {
                        let inner = must_lock!(ctx);
                        Ok(Ok(handles
                            .iter()
                            .position(|h| inner.vm.is_completed(*h))
                            .expect("do_await returned AnyCompleted, but none of the selected handles is completed")))
                    }
                    Ok(AwaitOutcome::Cancelled) => Ok(Err(cancelled_failure().into())),
                    Err(e) => Err(Error::from(e)),
                })
            }),
        )
    }

    pub fn sleep(
        &self,
        sleep_duration: Duration,
    ) -> impl DurableFuture<Output = Result<(), TerminalError>> + Send {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("Duration since unix epoch cannot fail");
        let mut inner_lock = must_lock!(self.inner);
        let handle = unwrap_or_trap_durable_future!(
            self,
            inner_lock,
            inner_lock
                .vm
                .sys_sleep(String::default(), now + sleep_duration, Some(now))
        );
        inner_lock.maybe_flip_span_replaying_field();

        let poll_future = self.get_async_result(handle).map(|res| match res {
            Ok(Value::Void) => Ok(Ok(())),
            Ok(Value::Failure(f)) => Ok(Err(f.into())),
            Ok(v) => Err(ErrorInner::UnexpectedValueVariantForSyscall {
                variant: <&'static str>::from(v),
                syscall: "sleep",
            }
            .into()),
            Err(e) => Err(e),
        });

        DurableFutureImpl::new(self.clone(), handle, Either::Left(poll_future))
    }

    pub fn request<Req, Res>(
        &self,
        request_target: RequestTarget,
        req: Req,
    ) -> Request<'_, Req, Res> {
        Request::new(self, request_target, req)
    }

    pub fn call<Req: Serialize, Res: Deserialize>(
        &self,
        request_target: RequestTarget,
        idempotency_key: Option<String>,
        scope: Option<String>,
        limit_key: Option<String>,
        headers: Vec<(String, String)>,
        req: Req,
    ) -> impl CallFuture<Response = Res> + Send {
        let input = self.serialize_input("call", &req);
        let mut inner_lock = must_lock!(self.inner);

        let mut target: Target = request_target.into();
        target.idempotency_key = idempotency_key;
        target.scope = scope;
        target.limit_key = limit_key;
        target.headers = headers
            .into_iter()
            .map(|(k, v)| Header {
                key: k.into(),
                value: v.into(),
            })
            .collect();
        let call_result = input.and_then(|input| {
            inner_lock
                .vm
                .sys_call(target, input, None, PayloadOptions::default())
                .map_err(Into::into)
        });

        let call_handle = match call_result {
            Ok(t) => t,
            Err(e) => {
                inner_lock.fail(e);
                return CallFutureImpl {
                    invocation_id_future: Either::Right(TrapFuture::default()).shared(),
                    result_future: Either::Right(TrapFuture::default()),
                    call_notification_handle: NotificationHandle::from(u32::MAX),
                    ctx: self.clone(),
                };
            }
        };
        inner_lock.maybe_flip_span_replaying_field();
        drop(inner_lock);

        // Let's prepare the two futures here
        let invocation_id_fut = InterceptErrorFuture::new(
            self.clone(),
            self.get_async_result(call_handle.invocation_id_notification_handle)
                .map(|res| match res {
                    Ok(Value::Failure(f)) => Ok(Err(f.into())),
                    Ok(Value::InvocationId(s)) => Ok(Ok(s)),
                    Ok(v) => Err(ErrorInner::UnexpectedValueVariantForSyscall {
                        variant: <&'static str>::from(v),
                        syscall: "call",
                    }
                    .into()),
                    Err(e) => Err(e),
                }),
        );
        let result_future = self
            .get_async_result(call_handle.call_notification_handle)
            .map(|res| match res {
                Ok(Value::Success(mut s)) => Ok(Ok(
                    Res::deserialize(&mut s).map_err(|e| Error::deserialization("call", e))?
                )),
                Ok(Value::Failure(f)) => Ok(Err(TerminalError::from(f))),
                Ok(v) => Err(ErrorInner::UnexpectedValueVariantForSyscall {
                    variant: <&'static str>::from(v),
                    syscall: "call",
                }
                .into()),
                Err(e) => Err(e),
            });

        CallFutureImpl {
            invocation_id_future: Either::Left(invocation_id_fut).shared(),
            result_future: Either::Left(result_future),
            call_notification_handle: call_handle.call_notification_handle,
            ctx: self.clone(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn send<Req: Serialize>(
        &self,
        request_target: RequestTarget,
        idempotency_key: Option<String>,
        scope: Option<String>,
        limit_key: Option<String>,
        headers: Vec<(String, String)>,
        req: Req,
        delay: Option<Duration>,
    ) -> SendHandle {
        let input = self.serialize_input("send", &req);
        let mut inner_lock = must_lock!(self.inner);

        let mut target: Target = request_target.into();
        target.idempotency_key = idempotency_key;
        target.scope = scope;
        target.limit_key = limit_key;
        target.headers = headers
            .into_iter()
            .map(|(k, v)| Header {
                key: k.into(),
                value: v.into(),
            })
            .collect();
        let input = match input {
            Ok(b) => b,
            Err(e) => {
                inner_lock.fail(e);
                return SendHandle::new(self.clone(), TrapFuture::default().boxed());
            }
        };

        let send_handle = match inner_lock.vm.sys_send(
            target,
            input,
            delay.map(|delay| {
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .expect("Duration since unix epoch cannot fail")
                    + delay
            }),
            None,
            PayloadOptions::default(),
        ) {
            Ok(h) => h,
            Err(e) => {
                inner_lock.fail(e.into());
                return SendHandle::new(self.clone(), TrapFuture::default().boxed());
            }
        };
        inner_lock.maybe_flip_span_replaying_field();
        drop(inner_lock);

        let invocation_id_fut = InterceptErrorFuture::new(
            self.clone(),
            self.get_async_result(send_handle.invocation_id_notification_handle)
                .map(|res| match res {
                    Ok(Value::Failure(f)) => Ok(Err(f.into())),
                    Ok(Value::InvocationId(s)) => Ok(Ok(s)),
                    Ok(v) => Err(ErrorInner::UnexpectedValueVariantForSyscall {
                        variant: <&'static str>::from(v),
                        syscall: "send",
                    }
                    .into()),
                    Err(e) => Err(e),
                }),
        );

        SendHandle::new(self.clone(), invocation_id_fut.boxed())
    }

    pub fn invocation_handle(&self, invocation_id: String) -> InvocationHandle {
        InvocationHandle::new(self.clone(), invocation_id)
    }

    /// Cancel a target invocation (fire-and-forget).
    pub fn cancel_invocation(&self, invocation_id: &str) {
        let mut inner_lock = must_lock!(self.inner);
        let _ = inner_lock
            .vm
            .sys_cancel_invocation(invocation_id.to_owned());
        inner_lock.maybe_flip_span_replaying_field();
    }

    /// Attach to a target invocation, awaiting its output.
    pub fn attach_invocation<T: Deserialize + 'static>(
        &self,
        invocation_id: String,
    ) -> impl DurableFuture<Output = Result<T, TerminalError>> + Send + use<T> {
        self.attach(Ok(AttachInvocationTarget::InvocationId(invocation_id)))
    }

    /// Attach to the invocation a request made with an idempotency key, awaiting its output.
    /// It never creates an invocation.
    pub fn attach_request<T: Deserialize + 'static>(
        &self,
        request_target: RequestTarget,
        idempotency_key: Option<String>,
        scope: Option<String>,
    ) -> impl DurableFuture<Output = Result<T, TerminalError>> + Send + use<T> {
        let target = match idempotency_key {
            Some(idempotency_key) => {
                let (service_name, service_key, handler_name) = match request_target {
                    RequestTarget::Service { name, handler } => (name, None, handler),
                    RequestTarget::Object { name, key, handler }
                    | RequestTarget::Workflow { name, key, handler } => (name, Some(key), handler),
                };
                Ok(AttachInvocationTarget::IdempotencyId {
                    service_name,
                    service_key,
                    handler_name,
                    idempotency_key,
                    scope,
                })
            }
            None => Err(CoreError::new(
                500u16,
                format!(
                    "cannot attach to a request to {request_target} without an idempotency key"
                ),
            )),
        };
        self.attach(target)
    }

    fn attach<T: Deserialize + 'static>(
        &self,
        target: Result<AttachInvocationTarget, CoreError>,
    ) -> impl DurableFuture<Output = Result<T, TerminalError>> + Send + use<T> {
        let mut inner_lock = must_lock!(self.inner);
        let handle = unwrap_or_trap_durable_future!(
            self,
            inner_lock,
            target.and_then(|target| inner_lock.vm.sys_attach_invocation(target))
        );
        inner_lock.maybe_flip_span_replaying_field();
        drop(inner_lock);

        let poll_future = self.get_async_result(handle).map(|res| match res {
            Ok(Value::Success(mut s)) => Ok(Ok(T::deserialize(&mut s)
                .map_err(|e| Error::deserialization("attach_invocation", e))?)),
            Ok(Value::Failure(f)) => Ok(Err(f.into())),
            Ok(v) => Err(ErrorInner::UnexpectedValueVariantForSyscall {
                variant: <&'static str>::from(v),
                syscall: "attach_invocation",
            }
            .into()),
            Err(e) => Err(e),
        });

        DurableFutureImpl::new(self.clone(), handle, Either::Left(poll_future))
    }

    /// Await a named signal on the current invocation.
    pub fn signal<T: Deserialize + 'static>(
        &self,
        name: &str,
    ) -> impl DurableFuture<Output = Result<T, TerminalError>> + Send + use<T> {
        let mut inner_lock = must_lock!(self.inner);
        let handle = unwrap_or_trap_durable_future!(
            self,
            inner_lock,
            inner_lock.vm.create_signal_handle(name.to_owned())
        );
        inner_lock.maybe_flip_span_replaying_field();
        drop(inner_lock);

        let poll_future = self.get_async_result(handle).map(|res| match res {
            Ok(Value::Success(mut s)) => {
                let t = T::deserialize(&mut s).map_err(|e| Error::deserialization("signal", e))?;
                Ok(Ok(t))
            }
            Ok(Value::Failure(f)) => Ok(Err(f.into())),
            Ok(v) => Err(ErrorInner::UnexpectedValueVariantForSyscall {
                variant: <&'static str>::from(v),
                syscall: "signal",
            }
            .into()),
            Err(e) => Err(e),
        });

        DurableFutureImpl::new(self.clone(), handle, Either::Left(poll_future))
    }

    /// Resolve a named signal on a target invocation.
    pub fn resolve_signal<T: Serialize>(&self, invocation_id: &str, name: &str, t: T) {
        let value = self.serialize_journal_value("resolve_signal", &t);
        let mut inner_lock = must_lock!(self.inner);
        match value {
            Ok(b) => {
                let _ = inner_lock.vm.sys_complete_signal(
                    invocation_id.to_owned(),
                    name.to_owned(),
                    NonEmptyValue::Success(b),
                );
            }
            Err(e) => {
                inner_lock.fail(e);
            }
        }
    }

    /// Reject a named signal on a target invocation.
    pub fn reject_signal(&self, invocation_id: &str, name: &str, failure: TerminalError) {
        let _ = must_lock!(self.inner).vm.sys_complete_signal(
            invocation_id.to_owned(),
            name.to_owned(),
            NonEmptyValue::Failure(failure.into()),
        );
    }

    pub fn awakeable<T: Deserialize>(
        &self,
    ) -> (
        String,
        impl DurableFuture<Output = Result<T, TerminalError>> + Send,
    ) {
        let mut inner_lock = must_lock!(self.inner);
        let maybe_awakeable_id_and_handle = inner_lock.vm.sys_awakeable();
        inner_lock.maybe_flip_span_replaying_field();

        let (awakeable_id, handle) = match maybe_awakeable_id_and_handle {
            Ok(AwakeableHandle { id, handle }) => (id, handle),
            Err(e) => {
                inner_lock.fail(e.into());
                return (
                    // TODO NOW this is REALLY BAD. The reason for this is that we would need to return a future of a future instead, which is not nice.
                    //  we assume for the time being this works because no user should use the awakeable without doing any other syscall first, which will prevent this invalid awakeable id to work in the first place.
                    "invalid".to_owned(),
                    DurableFutureImpl::new(
                        self.clone(),
                        NotificationHandle::from(u32::MAX),
                        Either::Right(TrapFuture::default()),
                    ),
                );
            }
        };
        drop(inner_lock);

        let poll_future = self.get_async_result(handle).map(|res| match res {
            Ok(Value::Success(mut s)) => Ok(Ok(
                T::deserialize(&mut s).map_err(|e| Error::deserialization("awakeable", e))?
            )),
            Ok(Value::Failure(f)) => Ok(Err(f.into())),
            Ok(v) => Err(ErrorInner::UnexpectedValueVariantForSyscall {
                variant: <&'static str>::from(v),
                syscall: "awakeable",
            }
            .into()),
            Err(e) => Err(e),
        });

        (
            awakeable_id,
            DurableFutureImpl::new(self.clone(), handle, Either::Left(poll_future)),
        )
    }

    pub fn resolve_awakeable<T: Serialize>(&self, id: &str, t: T) {
        let value = self.serialize_journal_value("resolve_awakeable", &t);
        let mut inner_lock = must_lock!(self.inner);
        match value {
            Ok(b) => {
                let _ = inner_lock.vm.sys_complete_awakeable(
                    id.to_owned(),
                    NonEmptyValue::Success(b),
                    PayloadOptions::default(),
                );
            }
            Err(e) => {
                inner_lock.fail(e);
            }
        }
    }

    pub fn reject_awakeable(&self, id: &str, failure: TerminalError) {
        let _ = must_lock!(self.inner).vm.sys_complete_awakeable(
            id.to_owned(),
            NonEmptyValue::Failure(failure.into()),
            PayloadOptions::default(),
        );
    }

    pub fn promise<T: Deserialize>(
        &self,
        name: &str,
    ) -> impl DurableFuture<Output = Result<T, TerminalError>> + Send {
        let mut inner_lock = must_lock!(self.inner);
        let handle = unwrap_or_trap_durable_future!(
            self,
            inner_lock,
            inner_lock.vm.sys_get_promise(name.to_owned())
        );
        inner_lock.maybe_flip_span_replaying_field();
        drop(inner_lock);

        let poll_future = self.get_async_result(handle).map(|res| match res {
            Ok(Value::Success(mut s)) => {
                let t = T::deserialize(&mut s).map_err(|e| Error::deserialization("promise", e))?;
                Ok(Ok(t))
            }
            Ok(Value::Failure(f)) => Ok(Err(f.into())),
            Ok(v) => Err(ErrorInner::UnexpectedValueVariantForSyscall {
                variant: <&'static str>::from(v),
                syscall: "promise",
            }
            .into()),
            Err(e) => Err(e),
        });

        DurableFutureImpl::new(self.clone(), handle, Either::Left(poll_future))
    }

    pub fn peek_promise<T: Deserialize>(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<T>, TerminalError>> + Send {
        let mut inner_lock = must_lock!(self.inner);
        let handle = unwrap_or_trap!(inner_lock, inner_lock.vm.sys_peek_promise(name.to_owned()));
        inner_lock.maybe_flip_span_replaying_field();
        drop(inner_lock);

        let poll_future = self.get_async_result(handle).map(|res| match res {
            Ok(Value::Void) => Ok(Ok(None)),
            Ok(Value::Success(mut s)) => {
                let t = T::deserialize(&mut s)
                    .map_err(|e| Error::deserialization("peek_promise", e))?;
                Ok(Ok(Some(t)))
            }
            Ok(Value::Failure(f)) => Ok(Err(f.into())),
            Ok(v) => Err(ErrorInner::UnexpectedValueVariantForSyscall {
                variant: <&'static str>::from(v),
                syscall: "peek_promise",
            }
            .into()),
            Err(e) => Err(e),
        });

        Either::Left(InterceptErrorFuture::new(self.clone(), poll_future))
    }

    pub fn resolve_promise<T: Serialize>(&self, name: &str, t: T) {
        let value = self.serialize_journal_value("resolve_promise", &t);
        let mut inner_lock = must_lock!(self.inner);
        match value {
            Ok(b) => {
                let _ = inner_lock.vm.sys_complete_promise(
                    name.to_owned(),
                    NonEmptyValue::Success(b),
                    PayloadOptions::default(),
                );
            }
            Err(e) => {
                inner_lock.fail(e);
            }
        }
    }

    pub fn reject_promise(&self, id: &str, failure: TerminalError) {
        let _ = must_lock!(self.inner).vm.sys_complete_promise(
            id.to_owned(),
            NonEmptyValue::Failure(failure.into()),
            PayloadOptions::default(),
        );
    }

    pub fn run<'a, Run, Fut, Out>(
        &'a self,
        run_closure: Run,
    ) -> impl RunFuture<Result<Out, TerminalError>> + DurableFuture + Send + 'a
    where
        Run: RunClosure<Fut = Fut, Output = Out> + Send + 'a,
        Fut: Future<Output = HandlerResult<Out>> + Send + 'a,
        Out: Serialize + Deserialize + 'static,
    {
        RunFutureImpl::new(self.clone(), run_closure)
    }

    // Used by codegen
    pub fn handle_handler_result<T: Serialize>(&self, res: HandlerResult<T>) {
        let res = res.map(|success| self.serialize_journal_value("output", &success));
        let mut inner_lock = must_lock!(self.inner);

        let res_to_write = match res {
            Ok(Ok(t)) => NonEmptyValue::Success(t),
            Ok(Err(e)) => {
                inner_lock.fail(e);
                return;
            }
            Err(e) => match e.0 {
                HandlerErrorInner::Retryable(err) => {
                    inner_lock.fail(ErrorInner::HandlerResult { err }.into());
                    return;
                }
                HandlerErrorInner::Terminal(t) => NonEmptyValue::Failure(TerminalError(t).into()),
            },
        };

        let _ = inner_lock
            .vm
            .sys_write_output(res_to_write, PayloadOptions::default());
        inner_lock.maybe_flip_span_replaying_field();
    }

    pub fn end(&self) {
        let _ = must_lock!(self.inner).vm.sys_end();
    }

    pub(crate) fn consume_to_end(&self) {
        let mut inner_lock = must_lock!(self.inner);

        let b = inner_lock.vm.take_output();
        if !b.is_empty() && !inner_lock.write.send(b) {
            // Nothing we can do anymore here
        }
    }

    /// Drain the request input stream to completion.
    ///
    /// This ensures we don't close the HTTP/2 response stream before the request
    /// stream is done, which causes connection errors on proxies like Google Cloud Run.
    pub(crate) async fn drain_input(&self) -> Result<(), ErrorInner> {
        let drain = async {
            loop {
                let result = poll_fn(|cx| {
                    let mut inner = must_lock!(self.inner);
                    inner.read.poll_recv(cx)
                })
                .await;
                match result {
                    None => return Ok(()),
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => return Err(ErrorInner::InputDrain(e)),
                }
            }
        };

        // wasm32-unknown-unknown has no Tokio runtime to drive the timer, so the drain
        // is bounded by the host's request lifetime there instead.
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        let drain = async {
            tokio::time::timeout(Duration::from_secs(60), drain)
                .await
                .unwrap_or_else(|_| {
                    Err(ErrorInner::InputDrain(
                        "Timed out draining input stream after 60s".into(),
                    ))
                })
        };

        drain.await
    }

    pub(super) fn fail(&self, e: Error) {
        must_lock!(self.inner).fail(e)
    }
}

/// Future returned by `ctx.run()`.
///
/// The run command is registered lazily (on the first [`SealedDurableFuture::handle`] or poll),
/// so the builder methods of [`RunFuture`] can still be used after `ctx.run()`.
///
/// The closure is executed lazily as well: only once the VM asks to (`ExecuteRun`), which happens
/// when this future is part of the awaited future, either awaited directly or through a Restate
/// combinator such as [`crate::select!`]. The closure is owned by this future: if this future is
/// kept around (e.g. it is still in a [`crate::context::DurableFuturesUnordered`] after `next()`
/// returned another future), the closure is paused while the user code awaits other futures, and
/// resumes the next time this future is awaited.
/// If this future is dropped, the closure is dropped as well.
///
/// TODO(release_run) the VM still considers a paused or dropped run as executing. With shared-core
///  8.7.4, this means that while such a run is around, the SDK doesn't send `AwaitingOn` anymore,
///  so Restate can't suspend the invocation eagerly (to free its concurrency slot for queued
///  invocations). It still suspends normally once the inactivity timeout closes the input.
///  Once shared-core exposes a way to release an executing run, call it at the end of each await
///  for the started but unfinished runs, and when dropping this future.
///  For dropped runs, an alternative that needs no shared-core change: since there's no async
///  drop, in `Drop` propose a terminal "cancelled" result for a started but unfinished run (a
///  synchronous VM call, flushed by the next await or the end of the handler), like sqlx queues
///  the rollback of a dropped transaction. The run is then journaled as failed.
struct RunFutureImpl<Run, Ret, RunFnFut> {
    run: RunCommand<Run, Ret, RunFnFut>,
    state: RunFutureState,
}

enum RunFutureState {
    /// Not awaited directly yet. It can still be polled through a Restate combinator.
    Idle,
    /// Awaited directly.
    Awaiting(AwaitLoop),
    /// The invocation got cancelled while the closure was executing:
    /// let it complete and propose its result, before returning the cancellation.
    ///
    /// TODO(run cancellation) this keeps the behavior of the previous implementation, where a
    ///  started closure always ran to completion. Instead, the closure should get a cancellation
    ///  signal it can react to, rather than the cancellation waiting for the closure to complete.
    Cancelling,
    /// The run completed with a success value, decoding it with the journal value codec.
    Decoding(BoxFuture<'static, Result<Bytes, Error>>),
    /// Returned [`Poll::Ready`].
    Done,
}

/// The run command backing a [`RunFutureImpl`]: its registration, and its closure.
///
/// This is what the [`AwaitLoop`] polls, see [`SealedDurableFuture::poll_run_closure`].
struct RunCommand<Run, Ret, RunFnFut> {
    ctx: ContextInternal,
    name: String,
    retry_policy: RetryPolicy,
    handle: OnceLock<NotificationHandle>,
    closure: RunClosureState<Run, RunFnFut>,
    phantom_data: PhantomData<fn() -> Ret>,
}

enum RunClosureState<Run, RunFnFut> {
    NotStarted(Run),
    Executing {
        fut: Pin<Box<RunFnFut>>,
        start_time: Instant,
    },
    Done,
}

// Nothing is structurally pinned: the closure is never pinned, and its future is boxed.
impl<Run, Ret, RunFnFut> Unpin for RunCommand<Run, Ret, RunFnFut> {}

impl<Run, Ret, RunFnFut> RunCommand<Run, Ret, RunFnFut>
where
    Run: RunClosure<Fut = RunFnFut, Output = Ret>,
    Ret: Serialize + Deserialize,
    RunFnFut: Future<Output = HandlerResult<Ret>>,
{
    /// Registers the run command, if not done already.
    fn handle(&self) -> NotificationHandle {
        *self.handle.get_or_init(|| {
            let mut inner_lock = must_lock!(self.ctx.inner);
            match inner_lock.vm.sys_run(self.name.clone()) {
                Ok(RunHandle { handle, .. }) => {
                    inner_lock.maybe_flip_span_replaying_field();
                    handle
                }
                Err(e) => {
                    inner_lock.fail(e.into());
                    NotificationHandle::from(u32::MAX)
                }
            }
        })
    }

    /// Polls the closure, starting it if the VM asked to execute it.
    ///
    /// Returns true if the closure completed, and its result was proposed to the VM.
    fn poll_closure(&mut self, cx: &mut Context<'_>) -> bool {
        loop {
            match &mut self.closure {
                RunClosureState::NotStarted(_) => {
                    let Some(handle) = self.handle.get() else {
                        return false;
                    };
                    if !must_lock!(self.ctx.inner).runs_to_execute.remove(handle) {
                        return false;
                    }
                    let RunClosureState::NotStarted(closure) =
                        mem::replace(&mut self.closure, RunClosureState::Done)
                    else {
                        unreachable!()
                    };
                    self.closure = RunClosureState::Executing {
                        fut: Box::pin(closure.run()),
                        start_time: Instant::now(),
                    };
                }
                RunClosureState::Executing { fut, start_time } => {
                    let Poll::Ready(res) = fut.as_mut().poll(cx) else {
                        return false;
                    };
                    let attempt_duration = start_time.elapsed();
                    self.closure = RunClosureState::Done;

                    let res = match res {
                        Ok(t) => match self.ctx.serialize_journal_value("run", &t) {
                            Ok(b) => RunExitResult::Success(b),
                            Err(e) => {
                                self.ctx.fail(e);
                                cx.waker().wake_by_ref();
                                return false;
                            }
                        },
                        Err(e) => match e.0 {
                            HandlerErrorInner::Retryable(err) => RunExitResult::RetryableFailure {
                                attempt_duration,
                                error: CoreError::new(500u16, err.to_string()),
                            },
                            HandlerErrorInner::Terminal(t) => {
                                RunExitResult::TerminalFailure(TerminalError(t).into())
                            }
                        },
                    };
                    let handle = *self
                        .handle
                        .get()
                        .expect("The run must have been registered to execute the closure");
                    let _ = must_lock!(self.ctx.inner).vm.propose_run_completion(
                        handle,
                        res,
                        mem::take(&mut self.retry_policy),
                    );
                    return true;
                }
                RunClosureState::Done => return false,
            }
        }
    }

    fn is_executing(&self) -> bool {
        matches!(self.closure, RunClosureState::Executing { .. })
    }
}

impl<Run, Ret, RunFnFut> SealedDurableFuture for RunCommand<Run, Ret, RunFnFut>
where
    Run: RunClosure<Fut = RunFnFut, Output = Ret>,
    Ret: Serialize + Deserialize,
    RunFnFut: Future<Output = HandlerResult<Ret>>,
{
    fn inner_context(&self) -> ContextInternal {
        self.ctx.clone()
    }

    fn handle(&self) -> NotificationHandle {
        RunCommand::handle(self)
    }

    fn poll_run_closure(self: Pin<&mut Self>, cx: &mut Context<'_>) -> bool {
        self.get_mut().poll_closure(cx)
    }
}

impl<Run, Ret, RunFnFut> RunFutureImpl<Run, Ret, RunFnFut> {
    fn new(ctx: ContextInternal, closure: Run) -> Self {
        Self {
            run: RunCommand {
                ctx,
                name: "".to_string(),
                retry_policy: RetryPolicy::Infinite,
                handle: OnceLock::new(),
                closure: RunClosureState::NotStarted(closure),
                phantom_data: PhantomData,
            },
            state: RunFutureState::Idle,
        }
    }

    fn complete(
        &mut self,
        cx: &mut Context<'_>,
        res: Result<Result<Ret, TerminalError>, Error>,
    ) -> Poll<Result<Ret, TerminalError>> {
        self.state = RunFutureState::Done;
        match res {
            Ok(r) => Poll::Ready(r),
            Err(e) => {
                self.run.ctx.fail(e);

                // Here is the secret sauce. This will immediately cause the whole future chain to be polled,
                //  but the poll here will be intercepted by HandlerStateAwareFuture
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }
}

fn deserialize_run_result<Ret: Deserialize>(
    mut s: Bytes,
) -> Result<Result<Ret, TerminalError>, Error> {
    Ret::deserialize(&mut s)
        .map(Ok)
        .map_err(|e| Error::deserialization("run", e))
}

impl<Run, Ret, RunFnFut> RunFuture<Result<Ret, TerminalError>> for RunFutureImpl<Run, Ret, RunFnFut>
where
    Run: RunClosure<Fut = RunFnFut, Output = Ret>,
    Ret: Serialize + Deserialize,
    RunFnFut: Future<Output = HandlerResult<Ret>>,
{
    fn retry_policy(mut self, retry_policy: RunRetryPolicy) -> Self {
        self.run.retry_policy = RetryPolicy::Exponential {
            initial_interval: retry_policy.initial_delay,
            factor: retry_policy.factor,
            max_interval: retry_policy.max_delay,
            max_attempts: retry_policy.max_attempts,
            max_duration: retry_policy.max_duration,
            on_max_attempts: OnMaxAttempts::FailAsTerminal,
        };
        self
    }

    fn name(mut self, name: impl Into<String>) -> Self {
        self.run.name = name.into();
        self
    }
}

impl<Run, Ret, RunFnFut> Future for RunFutureImpl<Run, Ret, RunFnFut>
where
    Run: RunClosure<Fut = RunFnFut, Output = Ret>,
    Ret: Serialize + Deserialize,
    RunFnFut: Future<Output = HandlerResult<Ret>>,
{
    type Output = Result<Ret, TerminalError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let handle = this.run.handle();
        loop {
            match &mut this.state {
                RunFutureState::Idle => {
                    this.state = RunFutureState::Awaiting(AwaitLoop::new(
                        Arc::clone(&this.run.ctx.inner),
                        handle.into(),
                    ));
                }
                RunFutureState::Awaiting(await_loop) => {
                    let res =
                        // Run closure gets polled within the await loop
                        match ready!(await_loop.poll_await(cx, &mut [Pin::new(&mut this.run)])) {
                            Ok(AwaitOutcome::Completed) => {
                                match must_take_notification(&this.run.ctx.inner, handle) {
                                    Ok(Value::Success(s)) => {
                                        this.state = RunFutureState::Decoding(
                                            decode_journal_value(
                                                this.run.ctx.journal_value_codec.clone(),
                                                s,
                                            )
                                            .boxed(),
                                        );
                                        continue;
                                    }
                                    Ok(Value::Failure(f)) => Ok(Err(f.into())),
                                    Ok(v) => Err(ErrorInner::UnexpectedValueVariantForSyscall {
                                        variant: <&'static str>::from(v),
                                        syscall: "run",
                                    }
                                    .into()),
                                    Err(e) => Err(e),
                                }
                            }
                            Ok(AwaitOutcome::Cancelled) if this.run.is_executing() => {
                                this.state = RunFutureState::Cancelling;
                                continue;
                            }
                            Ok(AwaitOutcome::Cancelled) => Ok(Err(cancelled_failure().into())),
                            Err(e) => Err(e.into()),
                        };
                    return this.complete(cx, res);
                }
                RunFutureState::Decoding(decode_future) => {
                    let res = ready!(decode_future.poll_unpin(cx)).and_then(deserialize_run_result);
                    return this.complete(cx, res);
                }
                RunFutureState::Cancelling => {
                    this.run.poll_closure(cx);
                    if this.run.is_executing() {
                        return Poll::Pending;
                    }
                    this.state = RunFutureState::Done;
                    return Poll::Ready(Err(cancelled_failure().into()));
                }
                RunFutureState::Done => panic!("ctx.run() future polled after completion"),
            }
        }
    }
}

impl<Run, Ret, RunFnFut> SealedDurableFuture for RunFutureImpl<Run, Ret, RunFnFut>
where
    Run: RunClosure<Fut = RunFnFut, Output = Ret>,
    Ret: Serialize + Deserialize,
    RunFnFut: Future<Output = HandlerResult<Ret>>,
{
    fn inner_context(&self) -> ContextInternal {
        self.run.ctx.clone()
    }

    fn handle(&self) -> NotificationHandle {
        self.run.handle()
    }

    fn poll_run_closure(self: Pin<&mut Self>, cx: &mut Context<'_>) -> bool {
        self.get_mut().run.poll_closure(cx)
    }
}

impl<Run, Ret, RunFnFut> DurableFuture for RunFutureImpl<Run, Ret, RunFnFut>
where
    Run: RunClosure<Fut = RunFnFut, Output = Ret>,
    Ret: Serialize + Deserialize,
    RunFnFut: Future<Output = HandlerResult<Ret>>,
{
}

pin_project! {
    struct CallFutureImpl<InvIdFut: Future, ResultFut> {
        #[pin]
        invocation_id_future: Shared<InvIdFut>,
        #[pin]
        result_future: ResultFut,
        call_notification_handle: NotificationHandle,
        ctx: ContextInternal,
    }
}

impl<InvIdFut, ResultFut, Res> Future for CallFutureImpl<InvIdFut, ResultFut>
where
    InvIdFut: Future<Output = Result<String, TerminalError>> + Send,
    ResultFut: Future<Output = Result<Result<Res, TerminalError>, Error>> + Send,
{
    type Output = Result<Res, TerminalError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let result = ready!(this.result_future.poll(cx));

        match result {
            Ok(r) => Poll::Ready(r),
            Err(e) => {
                this.ctx.fail(e);

                // Here is the secret sauce. This will immediately cause the whole future chain to be polled,
                //  but the poll here will be intercepted by HandlerStateAwareFuture
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }
}

impl<InvIdFut, ResultFut, Res> CallFuture for CallFutureImpl<InvIdFut, ResultFut>
where
    InvIdFut: Future<Output = Result<String, TerminalError>> + Send,
    ResultFut: Future<Output = Result<Result<Res, TerminalError>, Error>> + Send,
{
    type Response = Res;

    fn invocation_handle(
        &self,
    ) -> impl Future<Output = Result<InvocationHandle, TerminalError>> + Send {
        let invocation_id_fut = Shared::clone(&self.invocation_id_future);
        let ctx = self.ctx.clone();
        async move {
            let invocation_id = invocation_id_fut.await?;
            Ok(ctx.invocation_handle(invocation_id))
        }
    }

    fn invocation_id(&self) -> impl Future<Output = Result<String, TerminalError>> + Send {
        Shared::clone(&self.invocation_id_future)
    }
}

impl<InvIdFut, ResultFut> crate::context::private::SealedDurableFuture
    for CallFutureImpl<InvIdFut, ResultFut>
where
    InvIdFut: Future,
{
    fn inner_context(&self) -> ContextInternal {
        self.ctx.clone()
    }

    fn handle(&self) -> NotificationHandle {
        self.call_notification_handle
    }
}

impl<InvIdFut, ResultFut, Res> DurableFuture for CallFutureImpl<InvIdFut, ResultFut>
where
    InvIdFut: Future<Output = Result<String, TerminalError>> + Send,
    ResultFut: Future<Output = Result<Result<Res, TerminalError>, Error>> + Send,
{
}

impl Error {
    fn serialization<E: std::error::Error + Send + Sync + 'static>(
        syscall: &'static str,
        e: E,
    ) -> Self {
        ErrorInner::Serialization {
            syscall,
            err: Box::new(e),
        }
        .into()
    }

    fn deserialization<E: std::error::Error + Send + Sync + 'static>(
        syscall: &'static str,
        e: E,
    ) -> Self {
        ErrorInner::Deserialization {
            syscall,
            err: Box::new(e),
        }
        .into()
    }
}

fn cancelled_failure() -> TerminalFailure {
    TerminalFailure {
        code: 409,
        message: "cancelled".to_string(),
        metadata: vec![],
    }
}

// To be used when we expect a notification to be available.
fn must_take_notification(
    ctx: &Mutex<ContextInternalInner>,
    handle: NotificationHandle,
) -> Result<Value, Error> {
    match must_lock!(ctx).vm.take_notification(handle) {
        Ok(Some(v)) => Ok(v),
        Ok(None) => {
            panic!("This is not supposed to happen, handle was flagged as completed")
        }
        Err(e) => Err(ErrorInner::from(e).into()),
    }
}

/// Decodes a journal value with the codec, if one is set.
async fn decode_journal_value(
    journal_value_codec: Option<BoxedJournalValueCodec>,
    value: Bytes,
) -> Result<Bytes, Error> {
    match journal_value_codec {
        Some(codec) => codec
            .decode(value)
            .await
            .map_err(|err| ErrorInner::JournalValueCodec { op: "decode", err }.into()),
        None => Ok(value),
    }
}
