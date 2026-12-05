---
"self-host": patch
---

A PostgreSQL server with consumers can back up again. Its only network was
the internal one shared with its consumers, so pgBackRest could not resolve
or reach the bucket and failed with error [049]. While backups are on, or
while they are turning on, the server also joins its own bridge network. No
other Application joins it, and the server still publishes no port. The
Summary tab says "Private, outbound for backups" when this applies.
