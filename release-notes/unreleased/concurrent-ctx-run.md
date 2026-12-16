# Release Notes: Concurrent `ctx.run` through Restate combinators

## New Feature

### What Changed
The future returned by `ctx.run()` is now a `DurableFuture`, so it can be used with the Restate
combinators `select!` and `DurableFuturesUnordered`. While awaiting the combinator, the closures of
all the combined `ctx.run()` futures are executed concurrently:

```rust
let mut runs = DurableFuturesUnordered::new();
for url in ["https://example.com/a", "https://example.com/b"] {
    runs.push(ctx.run(move || fetch(url)).name(url));
}
while let Some((index, result)) = runs.next().await? {
    // ...
}
```

`ctx.run()` closures are executed lazily, only when their future is awaited (directly or through a
combinator). The closure is owned by its future: dropping the future drops the closure. A
`ctx.run()` future kept in a `DurableFuturesUnordered` is paused while not awaited, and continues
on the next `next()` call.

## Behavioral Change

### What Changed
User code can await only one Restate future at a time. Awaiting several Restate futures
concurrently with generic combinators such as `tokio::join!`, `futures::future::join_all`,
`futures::stream::FuturesUnordered` or buffered streams now fails the invocation with an error
explaining to use `select!` or `DurableFuturesUnordered` instead.

### Why This Matters
Awaiting several Restate futures with generic combinators was never supported: it could hang
forever, with one of the futures never woken up (#143, #89), or fail with a journal mismatch on
replay (#134). It now fails loudly instead.

### Impact on Users
- Replace `tokio::join!`/`join_all`/`FuturesUnordered` over Restate futures (including `ctx.run()`)
  with `select!` or `DurableFuturesUnordered`.
- Sequential code (awaiting one Restate future at a time) is unaffected. A Restate future that was
  polled by a non-Restate combinator (e.g. `tokio::time::timeout(d, &mut fut)`) and then kept
  without completing still counts as being awaited: await it to completion or drop it, before
  awaiting other Restate futures.
- `ctx.run()` now also implements `DurableFuture`. If both `restate_sdk::context::DurableFuture`
  and `futures::FutureExt`/`TryFutureExt` are in scope (including inside `select!` arms, where the
  macro imports `DurableFuture`), calls such as `ctx.run(..).map_ok(..)` become ambiguous (E0034).
  Use fully qualified syntax, e.g. `TryFutureExt::map_ok(ctx.run(..), ..)`.
- The internal `ContextInternal::select` method was removed: it couldn't execute `ctx.run()`
  closures. Use `select!` or `DurableFuturesUnordered`. The internal
  `context::macro_support::SealedDurableFuture` trait is now sealed, and can't be named anymore.
- `restate-sdk-shared-core` is bumped to `8.7.4`.
