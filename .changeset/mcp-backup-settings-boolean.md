---
"self-host": patch
---

The MCP `backup_settings` tool now declares `enabled` as a boolean and
`keep_days` as an integer, so an agent can turn backups on or off. Before,
the schema listed only `id`, and clients sent `enabled` as a string that the
API rejected.
