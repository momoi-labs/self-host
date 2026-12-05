---
"self-host": patch
---

Connecting a database to an Application that keeps restarting no longer
fails on "network sandbox not found". The Application gets the network the
next time it starts. A failed connection that still holds the Variable is
named in the error, with the step to clear it. Disconnect asks you to stop
a restarting consumer first, so the cleanup does not fail halfway.
