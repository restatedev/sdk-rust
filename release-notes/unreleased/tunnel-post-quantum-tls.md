# Release Notes: Post-quantum TLS for the Restate Cloud tunnel

## Behavioral Change

### What Changed
Tunnel connections now always use rustls' aws-lc-rs provider with
`X25519MLKEM768` as the preferred key exchange group, regardless of whether the
`rust_crypto` or `aws_lc_rs` feature is enabled. `X25519`, `SECP256R1`, and
`SECP384R1` remain available as fallbacks.

### Why This Matters
The ring provider has no ML-KEM support, so tunnels previously negotiated
classical X25519 only. The tunnel now sets its own key exchange
groups with `X25519MLKEM768` first, so every tunnel connection offers
post-quantum key exchange.

### Impact on Users
- No API changes. Servers without `X25519MLKEM768` still connect with one of the
  classical groups above. Restate Cloud's tunnel servers support it.
- The `rust_crypto` / `aws_lc_rs` features still select the crypto backend for
  jsonwebtoken and the shared core; they no longer affect the tunnel's TLS stack.
- The `tunnel` feature now builds `aws-lc-sys`, which needs a C compiler, also
  when `rust_crypto` is selected.
