---
"self-host": minor
---

Managed PostgreSQL adds PostgreSQL 19 and makes it the default for new
servers. The backups image and the PostgreSQL custom image template now
install the CA certificates, so pgBackRest can reach S3-compatible storage
over HTTPS. Turning backups on refuses a custom image without them and names
the lines to add.

A new server now runs the Platform image `postgres-<major>-backups` from the
start, and keeps it when backups turn off. The database page says when a
newer build of the server's image exists, and its Update button recreates the
server on it. An existing server on the official image or an old backups
image moves the same way.
