---
"self-host": minor
---

Added `--no-console` and `--tailnet-console` to `self-host serve`.
`--no-console` disables the web console, browser passkey login, public
`console.`/`admin.` proxy routes and HTTP `/setup` while keeping published
Applications, the loopback Operator API and tailnet agent access running.
`--tailnet-console` serves the console only on the Host's Tailscale name
(`https://<host>.<tailnet>.ts.net`), disables the public console routes and
HTTP `/setup`, refuses non-tailnet peers on the proxy, and binds passkeys to
the tailnet origin automatically.
