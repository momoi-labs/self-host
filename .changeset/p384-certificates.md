---
"self-host": minor
---

New LAN CAs, LAN certificates and public ACME certificates use ECDSA P-384
keys. Existing P-256 certificates keep loading and serving until you rotate
them or they renew on schedule. Nothing rotates on boot.

`self-host certificates rotate-lan` issues a new LAN certificate under the
same CA while the Platform is stopped, and `--include-ca` also replaces the
LAN CA. Both copy the previous files aside first and print the old and new
CA fingerprints. `--dry-run` writes nothing.

`self-host certificates renew [--hostname <name>]` and
`POST /certificates/renew` ask the daemon to renew public certificates on its
next reconcile. The current certificate keeps serving if the renewal fails.
