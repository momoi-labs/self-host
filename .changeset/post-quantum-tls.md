---
"self-host": minor
---

TLS now uses the aws-lc-rs crypto provider and prefers the post-quantum
`X25519MLKEM768` key exchange. Clients that offer it get a hybrid
post-quantum handshake. Classical clients still negotiate `X25519`, and
TLS 1.2 clients keep working. Existing P-256 certificates load and serve
unchanged. Linux release binaries now build natively on x86_64 and arm64
Ubuntu 24.04 runners.
