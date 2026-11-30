---
"self-host": minor
---

Adopt the Momoi Labs OpenTelemetry-aligned structured logging standard. The
daemon now emits flat NDJSON logs to stdout by default, with a compact
human-readable terminal mode via `--log-format=pretty` or
`SELF_HOST_LOG_FORMAT=pretty`. CLI subcommands send tracing logs to stderr so
command output on stdout stays clean. HTTP API and reverse proxy requests
correlate W3C `traceparent` headers, echo `traceparent` and `x-request-id` on
responses, and log structured completion events without query strings.
