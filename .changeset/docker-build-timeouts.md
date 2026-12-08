---
"self-host": minor
---

Docker builds of Git Applications no longer stop after a fixed 10 minutes.
Settings > General > Docker build timeouts sets how long `docker build` may
run, 15 minutes by default, and how long an image pull or inspect may run,
10 minutes by default. Each accepts 1 minute to 6 hours. The
`--build-timeout` and `--image-timeout` flags pin either value. An
Application can set its own build timeout in its build settings, the API's
`git.build_timeout` field, or the MCP `update_source` tool. A build that
runs out of time names the limit it reached.
