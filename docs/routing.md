# Application route rules

An Application can route one Hostname to several loopback targets by path.
The proxy reads route changes on the next request, without restarting an
Application. The Application record owns its rules, so deleting or stopping
one Application removes only its routes.

## Configure rules

`POST /apps` and `PUT /apps/id/{id}` accept `route_rules`. Responses include
the saved list. An omitted field preserves the current rules on update;
`[]` removes the explicit rules. Records created before this field existed
read an empty list.

`PUT /apps/id/{id}/routes` changes only `aliases`, `route_rules`,
`redirects` (see [Redirects](#redirects)) and `rewrite_host` (see
[Host header](#host-header)), with the same rules for an omitted field and
`[]`. It never builds, pulls or
restarts, whatever the Application is made from, so a Git Application can
gain a path without a new build. It answers `200` once the proxy serves the
new routes.

```json
{
  "route_rules": [
    {
      "hostname": "blog.example.invalid",
      "path_prefix": "/app",
      "target": "127.0.0.1:20002",
      "strip_prefix": true
    }
  ]
}
```

The Application's Hostname and aliases keep their automatic `/` routes to
its Web Target. An explicit `/` rule replaces the same Application's
automatic root route for that Hostname. A rule can also use another
Application's Hostname when its path key is free. A rule without a
`target` follows its Application's Web Target, so a redeploy that moves the
Host port keeps it working. A set target must be an IPv4 or IPv6 loopback
address with a nonzero port.

An unpublished Application cannot have rules. Native Applications use the
same route contract. The route contract itself
uses socket addresses, so the proxy does not depend on how a target runs.

## Redirects

An Application can answer a request with a redirect instead of serving it.
Each rule is a regular expression over the whole request URL, as the client
asked for it over HTTPS, and the location to send the client to. The rules
are tried in order on every Hostname the Application owns, including aliases
and the Hostnames of its route rules; the first match answers. The proxy
checks them before the Application's target, so a redirect answers even
while the Application is stopped.

```json
{
  "redirects": [
    {
      "pattern": "^https://docs\\.example\\.invalid/api/([a-z-]+)\\.html$",
      "replacement": "https://example.invalid/guide/${1}",
      "permanent": true
    }
  ]
}
```

`${1}` in the replacement inserts the pattern's first group; `$0` is the
whole match. `permanent: true` answers `301 Moved Permanently`, which
browsers cache; `false`, the default, answers `302 Found`. The replacement
must start with `https://`, `http://`, `/` or a group reference, and holds no
spaces. A pattern that does not compile, or more than 50 rules, is refused
with `400`. The query is part of the URL the pattern sees, so a pattern that
ends in `$` without capturing it does not match a request that carries one.

The Application's Routes tab lists its redirects and adds, edits or removes
one in a dialog. Like a route, a redirect applies at once.

## Host header

The proxy forwards the `Host` the client sent, so an Application sees its
Hostname. Some servers refuse any `Host` that is not a loopback name, as a
guard against DNS rebinding. For those, the proxy can send the target's
address, such as `127.0.0.1:8642`, as `Host` on every route of the
Application, including its Hostname and aliases. `X-Forwarded-Host` still
carries the Hostname.

The Operator sets the default with `rewriteHost` on `PUT /settings`. It is off
until turned on, and applies to the next request. An Application overrides it
with `rewrite_host` on `PUT /apps/id/{id}/routes`: `true` or `false` pins its
choice, and `null` follows the setting again. An omitted field keeps the
current choice, and a redeploy keeps it too.

## Client addresses

The proxy replaces `X-Real-IP` and `X-Forwarded-For` with the address of the
connecting peer. If another proxy sits in front of the Host, trust only peers
that overwrite `CF-Connecting-IP` with the client address.

- `self-host serve --trust-cloudflare` trusts the built-in Cloudflare
  [IPv4](https://www.cloudflare.com/ips-v4) and
  [IPv6](https://www.cloudflare.com/ips-v6) ranges. The default is off.
  Set `SELF_HOST_TRUST_CLOUDFLARE=true` for the same effect.
- `--trusted-proxy-cidrs 192.0.2.4/32,2001:db8::4/128` adds specific networks.
  `SELF_HOST_TRUSTED_PROXY_CIDRS` takes the same comma-separated list.

A trusted peer can supply one IP address in `CF-Connecting-IP`. A missing,
invalid or repeated value falls back to the peer address. The proxy removes
`CF-Connecting-IP`, `True-Client-IP` and `Forwarded` before forwarding the
request. Console and setup access checks always use the connecting peer.

## External upstreams

An External Application forwards to a service on the LAN instead of a
loopback port (ADR-0039). Deploy one with `POST /apps`:

```json
{
  "name": "router",
  "hostname": "router.home.lan",
  "runtime": {
    "kind": "external",
    "upstream": "https://192.168.1.1",
    "pin": "FA:99:...:9D"
  }
}
```

The CLI takes `self-host apps add --name router --upstream https://192.168.1.1 --pin <fingerprint>`.
The upstream must be an RFC 1918 or IPv6 ULA address. Get the pin with:

```sh
openssl s_client -connect 192.168.1.1:443 </dev/null 2>/dev/null \
  | openssl x509 -noout -fingerprint -sha256
```

Without a pin, the upstream needs a certificate the system roots trust. A
wrong pin or an untrusted certificate is a `502` with a body that says which.
Route rules, redirects and aliases work as for any Application. Leave
`rewrite_host` off for UniFi: it checks `Origin` against `Host` on
WebSockets.

The pin names one certificate. When the upstream makes a new one, for example
after a reset or a firmware update, the proxy answers `502` until the
Operator saves the new fingerprint with `PUT /apps/id/{id}`.

In the console, open Routes, choose **Add route** and pick **External app** as
the destination. Enter the upstream URL and press **Fetch fingerprint**. The
card shows the fingerprint, the certificate subject and its expiry. Compare it
with the fingerprint the device shows, then tick **It matches the device**.
When you typed a fingerprint first, the card says whether the fetched one
matches it. The console creates a hostname route on `/` that forwards to the
upstream, and names the Application after the subdomain. External apps appear
only on Routes: they have no detail page and are not in the Applications
lists.

The console fetches the fingerprint with `POST /external/fingerprint`. It needs
the `host` scope and applies the same address rules as `POST /apps`:

```json
{ "upstream": "https://192.168.1.1" }
```

It answers `200` with `{"fingerprint", "subject", "not_after"}`, `400` when the
rules refuse the upstream or it is not `https://`, and `502` when the
handshake fails or takes more than 3 seconds. The fetch accepts any
certificate, so only the Operator's comparison with the device makes the pin
trustworthy.

`GET /apps/id/{id}/http-status` for an External app sends `GET /` to the
upstream through the same pin as the proxy. A status below 500 is
`responding`, 500 and above is `error`, and a failed connection or a pin
mismatch is `unreachable`.

## Matching and validation

The longest matching prefix wins. A prefix ends at a path segment boundary:
`/app` matches `/app`, `/app/` and `/app/assets/main.css`, but not `/apple`.
Matching is case-sensitive for paths. Hostnames are stored in lowercase;
requests match Hostnames regardless of case.

Prefixes must start with `/`. Except for `/` itself, they cannot end with a
slash or contain empty segments, `.` or `..` segments, percent escapes,
queries, fragments, backslashes or non-ASCII characters. The query stays
unchanged when the proxy forwards a request.

A duplicate explicit `(hostname, path_prefix)` key is a conflict, even if
both rules name the same target. A key already owned by another Application
is also a conflict. The API returns `409` with the existing
`{error, caused_by}` response shape. Invalid rules return `400`. Neither
case replaces the saved rules.

The management Hostname is reserved for the Platform. The proxy handles
`/.well-known/acme-challenge` and its descendants before Application rules,
management routes and HTTP redirects. An explicit rule for that subtree is
refused. A broader rule such as `/` or `/.well-known` never captures a
challenge request. The reservation also covers percent-encoded spellings
and normalized dot segments that an upstream might otherwise decode.

## Prefix behavior and upstream compatibility

With `strip_prefix: false`, the upstream receives the original path. With
`true`, `/app/assets/main.css?version=2` reaches the target as
`/assets/main.css?version=2`, and `/app` becomes `/`. The proxy sets
`X-Forwarded-Prefix: /app` for a stripped prefix. It removes a caller's
supplied value first.

The proxy forwards response bodies, redirect locations, cookies and asset
links unchanged. Configure the upstream's base URL or prefix support so it
generates Consumer URLs under `/app`. An upstream that always redirects to
`/login` or loads assets from `/assets` cannot run under `/app` without its
own prefix configuration. The fixture suite records this limitation instead
of rewriting arbitrary HTML or redirect responses.

Request and response bodies stream through the proxy. WebSocket handshakes
keep authentication cookies, Origin and subprotocol negotiation, then
forward frames over the upgraded connection.

## Certificate challenge boundary

W2 can install its HTTP-01 handler (DNS-01 orders never reach it) with
`proxy::Bound::with_challenge_router(axum::Router)` before `run`. The router
receives the original request, including its Hostname and full challenge
path, on both HTTP and HTTPS. The default router returns `404` for every
challenge. Missing challenges remain `404`; they cannot fall through
to an Application or an HTTP-to-HTTPS redirect. W2 installs the certificate manager on this boundary. See
[public certificates](public-certificates.md) for issuance and renewal.

## Evidence

The routing tests use synthetic Hostnames and disposable loopback listeners.
They cover longest-prefix and segment matching, preserved queries, assets,
prefix-aware redirects, the root-only redirect limitation, request and response
streaming and authenticated WebSockets. They also exercise hot updates,
shared-Hostname ownership, conflict rollback and both challenge listeners.
