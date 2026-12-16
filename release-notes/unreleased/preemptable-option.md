# Release Notes: `preemptable` service/handler option

## New Feature

### What Changed
Services and handlers can now opt out of preemption with the new `preemptable` option:

```rust
#[restate_sdk::service(preemptable = false)]
impl MyService {
    #[handler(preemptable)] // opt this handler back in
    async fn my_handler(&self, ctx: Context<'_>) -> HandlerResult<()> { Ok(()) }
}
```

It is also available programmatically via `ServiceOptions::preemptable` and
`HandlerOptions::preemptable`. The handler-level setting overrides the service-level one, which
defaults to `true`.

The SDK now also negotiates endpoint manifest discovery protocol V6.

### Why This Matters
When enabled, Restate may preempt the invocation when idle (e.g. awaiting a call or a signal),
suspending it before `inactivity_timeout` expires, in order to free up capacity for other
invocations. Disabling preemption keeps this invocation's resources held while it waits, at the
cost of capacity for other invocations.

### Impact on Users
- Supported only with restate-server >= 1.8.2. With older servers the option is dropped from the
  discovery manifest (those servers never preempt invocations anyway) and a warning is logged.
