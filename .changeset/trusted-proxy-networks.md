---
"self-host": minor
---

Applications now receive the client address in `X-Real-IP` and
`X-Forwarded-For`. Enable `--trust-cloudflare` or set `--trusted-proxy-cidrs`
to accept `CF-Connecting-IP` from known proxies. On deploy, the Platform sets
`SELF_HOST_PROXY_IP` to the Application's bridge gateway.

New deployments of non-root images drop all capabilities and block privilege
gains. Upgrading the Platform leaves running containers alone. Single-image
deployments now pass Variables through a private temporary file.

The proxy limits header reads to 15 seconds. The Tailscale console checks
node membership in every mode, and public peers cannot open HTTP setup by IP.
