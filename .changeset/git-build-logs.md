---
"self-host": patch
---

Git builds now show their real output. A container or Compose Git deploy
records its checkout, build and start as stages, and the console's Last
update tab shows each stage's build log. A failed build names Docker's own
error, such as `"/.git": not found`, instead of saying the output was
withheld. Credentials, build secrets, registry auth, secret-named build
arguments and Host paths are cut out before any line is stored.
