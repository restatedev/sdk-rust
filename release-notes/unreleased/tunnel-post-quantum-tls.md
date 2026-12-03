# Release Notes: Post-quantum TLS for the Restate Cloud tunnel

## Behavioral Change

### What Changed
Tunnel connections now always use rustls' aws-lc-rs provider with
`X25519MLKEM768` as the preferred key exchange group, regardless of whether the
`rust_crypto` or `aws_lc_rs` feature is enabled. `X25519`, `SECP256R1`, and
`SECP384R1` remain available as fallbacks.

### Why This Matters
The ring provider has no ML-KEM support, so tunnels previously negotiated
classical X25519 only. Enabling the `tunnel` feature now turns on
`rustls/aws_lc_rs` and `rustls/prefer-post-quantum`, ensuring every tunnel
connection offers post-quantum key exchange.

### Impact on Users
- No API changes. Servers without `X25519MLKEM768` still connect with one of the
  classical groups above. Restate Cloud's tunnel servers support it.
- The `rust_crypto` / `aws_lc_rs` features still select the crypto backend for
  jsonwebtoken and the shared core; they no longer affect the tunnel's TLS stack.
- The `tunnel` feature now builds `aws-lc-sys`, which needs a C compiler, also
  when `rust_crypto` is selected.
- With `rust_crypto` and `tunnel` together, rustls has both the ring and the
  aws-lc-rs backends enabled and can no longer choose a process-wide default
  provider by itself. Code in your application that relies on that automatic
  choice must install one explicitly, for example
  `rustls::crypto::aws_lc_rs::default_provider().install_default()`.
