# Release Notes: Post-quantum TLS for the Restate Cloud tunnel with `aws_lc_rs`

## Behavioral Change

### What Changed
With the `aws_lc_rs` feature, tunnel connections now offer `X25519MLKEM768` as the preferred key
exchange group, with `X25519`, `SECP256R1` and `SECP384R1` as fallbacks. The SDK enables rustls'
`prefer-post-quantum` feature for this.

With `rust_crypto` (the default), the tunnel's TLS is unchanged from v0.13.0: it uses ring, which
has no ML-KEM, so the key exchange is classical `X25519`.

### Why This Matters
Restate Cloud's tunnel servers support `X25519MLKEM768`, so `aws_lc_rs` tunnels now get
post-quantum key exchange.

### Impact on Users
- No API changes. Servers without `X25519MLKEM768` still connect with a classical group.
- To get post-quantum key exchange, build with `--no-default-features --features
  tunnel,aws_lc_rs` (plus the other features you use). `aws-lc-sys` needs a C compiler.
- If both `rust_crypto` and `aws_lc_rs` are enabled, `rust_crypto` (ring) is selected.
- As in v0.13.0: if rustls ends up with both its ring and aws-lc-rs providers in your build (for
  example `rust_crypto` plus another crate that enables aws-lc-rs), crates that build a rustls
  config without choosing a provider panic at runtime. Install a process-wide default with
  `rustls::crypto::CryptoProvider::install_default`, or use `aws_lc_rs` consistently.
