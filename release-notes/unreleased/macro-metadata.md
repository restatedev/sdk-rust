# Release Notes: `metadata(..)` service/handler macro argument

## New Feature

### What Changed
Custom metadata can now be set directly on the `#[service]` / `#[object]` / `#[workflow]` and
`#[handler]` attributes, as `key = "value"` string literals. Keys that aren't valid identifiers
are written as string literals:

```rust
#[restate_sdk::service(metadata(team = "payments", "owner.email" = "payments@example.com"))]
impl MyService {
    #[handler(metadata("x-feature" = "beta"))]
    async fn my_handler(&self, ctx: Context<'_>) -> HandlerResult<()> { Ok(()) }
}
```

Previously metadata could only be set programmatically through `ServiceOptions::metadata` /
`HandlerOptions::metadata`. Metadata is shown on the Admin API when querying the service / handler
definition.

### Impact on Users
- Additive, no changes to existing code.
- `ServiceOptions::metadata` / `HandlerOptions::metadata` applied at bind time are merged on top
  of the macro metadata, overriding keys set in both.
- Setting the same key twice in one `metadata(..)` group is a compile error.
