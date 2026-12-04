---
"self-host": minor
---

New LAN CAs, LAN certificates and public ACME certificates use ECDSA P-384
keys. Existing P-256 certificates keep loading and serving until you rotate
them or they renew on schedule. Nothing rotates on boot.

`self-host certificates rotate-lan` issues a new LAN certificate under the
same CA while the Platform is stopped, and `--include-ca` also replaces the
LAN CA. Both copy the previous files aside first, build and check the new set
in a staging directory, and print the old and new CA fingerprints. If the
swap fails, the previous set is restored. If that fails too, the error and
the boot check name the backup directory to copy back by hand. The daemon
refuses to start while a rotation is unfinished or the LAN files do not
match. The backup holds the previous private keys, so remove it once the new
certificates work. `--dry-run` checks the current set and writes nothing.
Symlinked LAN certificate files are refused.

`self-host certificates renew [--hostname <name>]` and
`POST /certificates/renew` ask the daemon to renew public certificates on its
next reconcile. The request survives a daemon restart and is recorded in the
event history. The current certificate keeps serving if the renewal fails. A
name still backing off after a failed attempt is refused with `429` when asked
for by name, and left out when every name is renewed. A name that no
Application or setting manages any more is refused with `404`.
