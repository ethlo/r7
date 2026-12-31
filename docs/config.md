# Configuration: routes.yaml

`routes.yaml` says which requests go where, what happens to them on the way, and what is recorded. Ports,
limits and storage are in [`server.yaml`](server.md), and you can start without one.

```yaml title="routes.yaml"
routes:
  - id: orders
    match:                        # which requests
      - PathPrefix:
          prefix: /api/orders/
    filters:                      # what happens to them
      - StripPathPrefix:
          parts: 1
    upstream:                     # where they go
      targets:
        - url: http://orders:8080
    journal:                      # what is recorded
      request:  { level: HEADERS }
      response: { level: HEADERS }
```

If something is wrong in the file, r7 doesn't start, and says which line it is. You can
[run the same check in CI](server.md#checking-a-configuration-before-it-ships).

**Changes are live when you save.** r7 loads the new file within about two seconds, without dropping a
request. If it has an error or can't be read, the old routes keep serving. The dashboard shows it, and the
reason is in the log. Rate limits and circuit breakers start over on a reload. Set `version` at the top of the
file, and the log and the dashboard show which one is running.

## How a request is handled { #execution-semantics }

1. Routes are tried from the top, and **the first match wins**. If none matches, the answer is `404`.
2. Request filters run in the order you wrote them.
3. The request goes to your service, unless a filter has answered it.
4. Response filters run in the reverse order.
5. The exchange is recorded.

All filters go in one list. r7 knows which of them work on the request and which on the response.

If a filter fails unexpectedly, the client gets a `500`, and your service never sees a half-changed request.

## Share settings between routes { #root-groups-and-routes }

Write a filter, an upstream or a journal setting once, on the whole file or on a group of routes:

```yaml
filters:                          # for every route
  - AddCorrelationId

upstream:
  timeouts:
    read: 10s

routes:
  - group: api
    match:
      - PathPrefix:
          prefix: /api/
    filters:                      # for the routes in this group
      - RateLimiter:
          capacity: 100
          refill_tokens: 100
          refill_period: 1s
    upstream:
      targets:
        - url: http://api:8080
    routes:
      - id: reports
        match:
          - PathPrefix:
              prefix: /api/reports/
        upstream:
          timeouts:
            read: 2m              # only this one is different
      - id: users
        match:
          - PathPrefix:
              prefix: /api/users/
```

- **Matching:** a request must match the group and the route.
- **Filters add up:** first the file's, then the group's, then the route's.
- **Upstream settings are inherited one by one.** A route that sets `timeouts` still gets the group's
  `targets`.
- **A shared filter shares its state.** The `RateLimiter` above is one limit for the whole group. Put it on
  each route if you want one limit per route.

A group can't hold another group.

## Upstream { #4-upstream-configuration }

| Setting | Default | Meaning |
| --- | --- | --- |
| `targets` | | The `url`s of your service, `http` or `https`. With several, requests take turns, and one that refuses the connection is skipped |
| `timeouts.connect` | `5s` | The longest wait for a connection |
| `timeouts.read` | `30s` | The longest wait for the response to start, or for more of it. A slow download is fine as long as it moves |
| `preserve_host` | `false` | Send the client's `Host` instead of the target's, for a server that has several sites |
| `health_check` | | See below |
| `fallback.route_id` | | A route that takes over when every target is down |

A path in the target `url` goes in front of the request's path. `https` certificates are always checked, and you
can [trust your own CA](server.md#upstream-connections).

### Health checks { #health-check-health_check }

r7 can test each target, and stop sending requests to one that is down:

```yaml
upstream:
  targets:
    - url: http://orders-1:8080
    - url: http://orders-2:8080
  health_check:
    path: /health
```

| Setting | Default | Meaning |
| --- | --- | --- |
| `path` | `/health` | Must answer `200` within 2 seconds. It is a path on the target's host, whatever path the `url` has |
| `interval` | `10s` | How often |
| `fall` | `2` | Failures in a row before the target is taken out |
| `rise` | `2` | Successes in a row before it is back |
| `override` | `NONE` | `FORCE_DOWN` or `FORCE_UP`, whatever the check says |

### Fallback { #fallback-fallback }

When the health check has taken out every target, another route can answer:

```yaml
routes:
  - id: orders
    match:
      - PathPrefix:
          prefix: /orders
    upstream:
      targets:
        - url: http://orders:8080
      health_check:
        path: /health
      fallback:
        route_id: orders-down

  - id: orders-down
    match: []                     # never matches a request by itself
    filters:
      - ReturnResponse:
          status: 503
          body: "Orders is down for maintenance"
```

The fallback route's own filters run. Filters of the first route that change what is sent to your service,
such as `InjectBasicAuth`, do not.

## Predicates { #5-predicates }

A predicate is a condition in `match`. All of them must be true, unless you combine them yourself.

| Predicate | Matches | Example |
| --- | --- | --- |
| `Path` | The exact path | `Path: { path: /health }` |
| `PathPrefix` | The start of the path | `PathPrefix: { prefix: /api/ }` |
| `MatchPath` | The path, with a regex | `MatchPath: { regexp: "/users/[0-9]+" }` |
| `Host` | One of the hosts, with any port. [`{name}` takes any label](#host-wildcards) | `Host: { hosts: [api.example.com] }` |
| `Method` | One of the methods | `Method: { include: [GET, HEAD] }` |
| `RemoteAddr` | The client's address | `RemoteAddr: { source: 10.0.0.0/8 }` |
| `RequestHeader` | A header's exact value | `RequestHeader: { name: X-Version, value: "2" }` |
| `HasRequestHeader` | That the header is there | `HasRequestHeader: { name: X-Debug }` |
| `MatchRequestHeader` | A header, with a regex | `MatchRequestHeader: { name: Accept, regexp: ".*json.*" }` |
| `QueryParameter` | A parameter's exact value | `QueryParameter: { name: v, value: "2" }` |
| `HasQueryParameter` | That the parameter is there | `HasQueryParameter: { name: debug }` |
| `MatchQueryParameter` | A parameter, with a regex | `MatchQueryParameter: { name: id, regexp: "[0-9]+" }` |
| `Cookie` | A cookie's exact value | `Cookie: { name: beta, value: "on" }` |
| `HasCookie` | That the cookie is there | `HasCookie: { name: session }` |
| `MatchCookie` | A cookie, with a regex | `MatchCookie: { name: lang, regexp: "[a-z]{2}" }` |
| `Sample` | A random share of the requests | `Sample: { rate: 0.05 }` |

**Combine them** with `and`, `or` and `not`:

```yaml
match:
  - PathPrefix:
      prefix: /admin
  - or:
      - RemoteAddr:
          source: 10.0.0.0/8
      - HasRequestHeader:
          name: X-Internal
  - not:
      Method:
        include: [DELETE]
```

`not` takes one condition. For "none of these", write `not: { or: [...] }`.

- **A regex must match the whole value.** `user` does not match `superuser`, but `.*user.*` does. It is case
  sensitive unless it starts with `(?i)`.
- **The regex syntax** is that of Rust's [`fancy-regex`](https://docs.rs/fancy-regex/latest/fancy_regex/#syntax),
  without calls to a group. `\d`, `\w` and `\s` match ASCII only. Write `\p{L}` for any letter.
- **If a header, parameter or cookie is repeated, every value must match.** Otherwise a client could send
  `?role=user&role=admin` and hope that your service reads the other one.
- **Header names ignore case.** Values don't.
- **`RemoteAddr` behind a proxy** needs the proxy in
  [`trusted_proxies`](server.md#limits-configuration-limits). Without it you match the proxy's address.

### Any host under a domain { #host-wildcards }

Your services answer at `/orders` and `/invoices` on one server, and each should have a host of its own. Name the
part of the host that varies, and put it in the path:

```yaml
routes:
  - id: services
    match:
      - Host:
          hosts: ["{service}.example.com"]
    filters:
      - RewritePath:
          regexp: "^"
          replacement: "/{host.service}"
    upstream:
      targets:
        - url: http://apps:8080
```

`orders.example.com/items/7` goes to `http://apps:8080/orders/items/7`. The next service needs no change here.

- **A wildcard is one whole label.** `{service}.example.com` takes `orders.example.com`, but not `example.com` or
  `a.b.example.com`. Use several for several labels: `{service}.{tenant}.example.com`.
- **It takes letters, digits and `-` only**, so a client can't add a `/` or a `..` to your path. It is lower case
  in the path, however the client wrote it.
- **Every name is sent on.** Your service answers for those it doesn't know. To treat one differently, put its
  route above this one.
- **The name must always be there.** r7 refuses to start if a filter uses `{host.service}` and a request could
  match without it: when an entry in `hosts` has no `{service}`, or the `Host` is under `or` or `not`.
- **Quote it.** YAML reads `{` as the start of a mapping.

### Send a share of the traffic somewhere else { #sample }

```yaml
routes:
  - id: checkout-canary
    match:
      - PathPrefix:
          prefix: /checkout/
      - Sample:
          rate: 0.05              # one in twenty
    upstream:
      targets:
        - url: http://checkout-v2:8080
  - id: checkout
    match:
      - PathPrefix:
          prefix: /checkout/
    upstream:
      targets:
        - url: http://checkout:8080
```

### Paths r7 refuses { #ambiguous-paths }

r7 answers `400` to a path that your service could read differently than r7 does. `/public/../admin` looks like
`/public` to a route, but many servers serve `/admin` for it. The same goes for an encoded slash (`%2F`), a
double slash, a backslash, control characters and double encoding. You can't turn this off.

If your API takes a URL in the path, take it as a query parameter instead.

## Filters { #6-filters }

The name says what a filter does: `Add` keeps what is there, `Set` replaces it, `Remove` removes it, and
`Require` refuses the request.

### Headers, cookies and parameters

| Filter | Does | Example |
| --- | --- | --- |
| `AddRequestHeader` | Adds a header to the request | `AddRequestHeader: { name: X-Source, value: r7 }` |
| `SetRequestHeader` | Sets a header on the request | `SetRequestHeader: { name: X-Env, value: prod }` |
| `RemoveRequestHeader` | Removes a header from the request | `RemoveRequestHeader: { name: X-Debug }` |
| `AddResponseHeader` | Adds a header to the response | `AddResponseHeader: { name: Vary, value: Accept }` |
| `SetResponseHeader` | Sets a header on the response | `SetResponseHeader: { name: Cache-Control, value: no-store }` |
| `RemoveResponseHeader` | Removes a header from the response | `RemoveResponseHeader: { name: Server }` |
| `AddQueryParameter` | Adds a query parameter | `AddQueryParameter: { name: tag, value: new }` |
| `SetQueryParameter` | Sets a query parameter | `SetQueryParameter: { name: v, value: "2" }` |
| `RemoveQueryParameter` | Removes a query parameter | `RemoveQueryParameter: { name: debug }` |
| `SetRequestCookie` | Sets a cookie on the request | `SetRequestCookie: { name: region, value: eu }` |
| `RemoveRequestCookie` | Removes a cookie from the request | `RemoveRequestCookie: { name: tracking }` |
| `SetResponseCookie` | Gives the client a cookie | See below |

Some backends read `X_Tenant` and `X-Tenant` as the same header. If yours does, set or remove both spellings.

The query filters leave the other parameters exactly as the client wrote them, so a signature over them still
holds.

`SetResponseCookie` takes a `name` and a `value`, and optionally `domain`, `path` and `max_age`. It is `secure`,
`http_only` and `same_site: Lax` unless you say otherwise.

### AddCorrelationId

Gives each request an id, in the `X-Correlation-Id` header to your service and to the client. It is the
`request_id` in the [record](journaling.md#find-an-exchange), so a client can quote it to you.

An id from the client is replaced. If something you trust in front of r7 already sets one, keep it with
`trust_incoming: true`. The record's `request_id` is then another id.

### Paths and redirects { #mutation-path-routing }

`StripPathPrefix` removes the first parts of the path. With `parts: 1`, `/api/users` becomes `/users`.

#### RewritePath

Rewrites the path with a regex. It can set the query too:

```yaml
filters:
  - RewritePath:
      regexp: "^/legacy/(?<id>[0-9]+)$"
      replacement: "/items?uid={id}&ref={query.refid}"
```

The client's other parameters are kept. If a parameter you use, such as `refid`, is missing or has several
values, the answer is `400`.

When several rewrites match, the last one wins. They don't build on each other. One that sets the query must be
the only one on the route.

#### TemplateRedirect

Redirects the client. This sends old links to their new place:

```yaml
filters:
  - TemplateRedirect:
      source: "^/old/(.*)$"
      target: "https://www.example.com/new/$1"
      status: 301
```

`status` is `302` if you leave it out. Without `source`, everything on the route is redirected to `target`.
The scheme and the host must be written out in `target`, so a client can't choose where it is sent.

#### Templates

`replacement` and `target` can use:

| Write | To get |
| --- | --- |
| `$1`, `$2` | A numbered group of the regex |
| `{name}` | A named group, `(?<name>...)` |
| `{query.NAME}` | The client's query parameter |
| `{host.NAME}` | A [part of the host](#host-wildcards) that `Host` names |
| `\$`, `\{` | The character itself |

Whatever the client sends is encoded, so it can't add a parameter or change where the URL goes.

### Refuse requests { #security-validation }

| Filter | Refuses the request unless | Example |
| --- | --- | --- |
| `RequireRequestHeader` | the header is there | `RequireRequestHeader: { name: X-Tenant }` |
| `RequireMatchRequestHeader` | the header matches | `RequireMatchRequestHeader: { name: X-Tenant, regexp: "[a-z]+" }` |
| `RequireQueryParameter` | the parameter is there | `RequireQueryParameter: { name: page }` |
| `RequireMatchQueryParameter` | the parameter matches | `RequireMatchQueryParameter: { name: page, regexp: "[0-9]+" }` |
| `RequireCookie` | the cookie is there | `RequireCookie: { name: session }` |
| `RequireMatchCookie` | the cookie matches | `RequireMatchCookie: { name: lang, regexp: "[a-z]{2}" }` |
| `RequestSizeLimit` | the body is small enough | `RequestSizeLimit: { max_size: 500KB }` |

The answer is `400`, or the `reject_status_code` you set. `RequestSizeLimit` answers `413`. It can only be lower
than the server's [`max_entity_size`](server.md#limits-configuration-limits). When a client sends a body without
saying how large it is, r7 closes the connection once it passes the limit.

### BasicAuth

Asks for a user name and password:

```yaml
filters:
  - RateLimiter:                  # slows down anyone who guesses passwords
      capacity: 20
      refill_tokens: 5
      refill_period: 1m
  - BasicAuth:
      realm: Admin API
      users:
        - "alice:${ALICE_HTPASSWD_ENTRY}"
        - "bob:${BOB_HTPASSWD_ENTRY}"
```

Make an entry with `htpasswd -nB -C 12 alice`. Only bcrypt hashes work.

| Setting | Default | Meaning |
| --- | --- | --- |
| `users` | | `name:hash`, one per user |
| `realm` | `Secure Area` | What the browser shows |
| `forward_credentials` | `false` | Send the client's `Authorization` header on to your service |

- **Always put a `RateLimiter` in front**, as above. `BasicAuth` doesn't lock anyone out.
- **Use the same bcrypt cost for every user.** With different costs, the response time shows which users exist.
- **Use it behind TLS only.** The password is readable on the way to r7 otherwise.
- **A `503` means too many logins at once.** Checking a password is slow on purpose. The client can try again.
- **To find failed logins,** journal the `401`s, as in [Journal rules](#journal-rules-on_request-on_response).

### JwtAuth

Lets in requests with a valid `Bearer` token from your identity provider:

```yaml
filters:
  - JwtAuth:
      issuer: https://auth.example.com/realms/tenant-a
      jwks_url: https://auth.example.com/realms/tenant-a/protocol/openid-connect/certs
      audience: billing
      forward_claims_as_headers:
        sub: X-User-Id
        preferred_username: X-User-Name
```

| Setting | Default | Meaning |
| --- | --- | --- |
| `issuer`, `jwks_url` | | Who must have issued the token, and where their keys are |
| `issuers` | | A list of these, see below |
| `audience` | | Must be in the token's `aud`. It is required, because a token made for another service would pass without it |
| `forward_claims_as_headers` | | Claims to send to your service as headers. The client can't set these headers itself |
| `username_claim` | `preferred_username` | The claim recorded as the user name |
| `forward_credentials` | `false` | Send the token on to your service |
| `clock_skew_seconds` | `60` | How much the clocks may differ, up to 300 |
| `jwks_cache_duration` | `5m` | How long keys are kept, at least `1m` |

A bad token gets `401`. If r7 can't fetch the keys, it answers `503`, so you can tell an outage from a bad
token. In Keycloak, add an audience mapper to the client scope, or `aud` won't have your service.

#### Several issuers

This accepts tokens from two tenants, each with its own keys:

```yaml
filters:
  - JwtAuth:
      issuers:
        - issuer: https://auth.example.com/realms/tenant-a
        - issuer: https://auth.example.com/realms/tenant-b
      audience: billing
      forward_claims_as_headers:
        iss: X-User-Issuer
        sub: X-User-Id
```

- **Forward `iss` together with `sub`.** Two tenants can both have an `alice`.
- **List every issuer.** There are no wildcards, because then a test realm on the same server could sign in too.
- **Not Keycloak?** Then give each issuer its `jwks_url`. Without one, r7 looks where Keycloak has it.

### ClientCredentials

For old clients that only know Basic, in front of services that only take tokens. r7 trades the client's id and
secret for an access token at your identity provider, and sends the token to your service:

```yaml
filters:
  - RateLimiter:
      capacity: 20
      refill_tokens: 5
      refill_period: 1m
  - ClientCredentials:
      token_url: https://auth.example.com/realms/tenant-a/protocol/openid-connect/token
      issuer: https://auth.example.com/realms/tenant-a
      audience: billing
      scope: billing.read
```

| Setting | Default | Meaning |
| --- | --- | --- |
| `token_url` | | The token endpoint |
| `issuer`, `audience` | | What the token must have, as in `JwtAuth` |
| `jwks_url` | Keycloak's place for it | Where the keys are |
| `scope` | The client's own | The scopes to ask for |
| `realm` | `Secure Area` | What the client is told when the credentials are wrong |
| `max_concurrent_exchanges` | `16` | How many exchanges can run at once |

- **Give each old client its own id and secret.** Then one leaked secret is one client to disable.
- **Always put a `RateLimiter` in front.** Otherwise someone who guesses can get a working client locked out at
  the identity provider.
- **Keep the tokens short-lived.** r7 reuses one until 30 seconds before it expires, also if you disable the
  client in the meantime.

Wrong credentials get `401`. Anything else that goes wrong gets `503`.

### InjectBasicAuth

Logs in to your service with a fixed user: `InjectBasicAuth: { username: r7, password: "${ORDERS_PASSWORD}" }`.

### Cors

Lets web pages from other origins call your API:

```yaml
filters:
  - Cors:
      allowed_origins: [https://app.example.com, https://admin.example.com]
      allowed_methods: [GET, POST]
      allowed_headers: [Content-Type, Authorization]
      allow_credentials: true
```

`allowed_origins` can be `["*"]`. Otherwise write each origin as the browser sends it, without a `/` at the end. Browsers remember the answer for `max_age`, `30m` unless you set it. r7 answers
the browser's preflight requests itself, and its rules replace any CORS headers from your service that would
allow more.

### RateLimiter

Limits how many requests each client can send. This allows bursts of 100, and 10 per second over time:

```yaml
filters:
  - RateLimiter:
      capacity: 100
      refill_tokens: 10
      refill_period: 1s
```

Over the limit, the answer is `429` with a `Retry-After`. A client is an IPv4 address or an IPv6 `/64`. Behind a
proxy, set [`trusted_proxies`](server.md#limits-configuration-limits), or everyone shares one limit.

| Setting | Default | Meaning |
| --- | --- | --- |
| `max_buckets` | `10000` | How many clients to keep count of. Raise it if you have more at once |
| `ipv6_prefix_length` | `64` | How much of an IPv6 address counts as one client |

### CircuitBreaker

Gives a service that keeps failing a rest. After 5 failures in a row, r7 answers `503` for 30 seconds, and then
lets one request through to see if it works:

```yaml
filters:
  - CircuitBreaker:
      failure_threshold: 5
      cooldown_period: 30s
      slow_call: 10s              # optional: slower than this is a failure too
```

A `5xx`, a timeout and a broken connection are failures. It goes on a route, not on a group or the whole file.

### ReturnResponse and SetStatus { #returnresponse }

`ReturnResponse` answers without asking your service: `ReturnResponse: { status: 200, body: "ok" }`. The content
type is plain text. Use `content_type` to change it.

`SetStatus` replaces the status your service answered with: `SetStatus: { status: 202 }`.

### StaticContent

Serves files from disk:

```yaml
routes:
  - id: app
    match:
      - PathPrefix:
          prefix: /
    filters:
      - StaticContent:
          directories: [/var/www/html/]
          fallback: index.html    # for a single-page app
```

| Setting | Default | Meaning |
| --- | --- | --- |
| `directories` | | Where to look, in order. The first one that has the file wins |
| `fallback` | | The file to send when there is none for the path, instead of `404` |
| `follow_symlinks` | `false` | Follow links in the directories. They can lead anywhere, so know what is there |
| `serve_hidden_files` | `false` | Serve files such as `.env`. `.well-known/` is always served |

- **If the files are under a prefix,** put `StripPathPrefix` before this one.
- **In a container, mount the parent directory.** If you mount the directory itself and replace it on the host,
  the container still has the old one.
- **The files must be readable** for user `65532` in the image: `chmod -R a+rX`. Otherwise the answer is `403`.

A folder is served by its `index.html`, and there are no listings.

### SimpleMetrics

Counts requests and measures response times for the [dashboard and `/metrics`](server.md#metrics). Put it on the
whole file:

```yaml
filters:
  - SimpleMetrics
```

The dashboard shows the last `period`, `2m` unless you set it.

## Journal { #7-journaling-storage }

`journal` sets how much is recorded, on a route, a group or the whole file. What the levels mean is in
[Journaling](journaling.md#choose-how-much-to-record).

### Journal rules { #journal-rules-on_request-on_response }

Rules change the level for some exchanges. This keeps the whole response when something fails, and every failed
login:

```yaml
journal:
  request:
    level: METADATA
  response:
    level: METADATA
  on_request:
    - id: debug
      match:
        - HasRequestHeader:
            name: X-Debug
      request: { level: HEADERS }
  on_response:
    - id: server-errors
      match:
        - Status:
            include: [5xx]
      response: { level: FULL }
    - id: failed-logins
      match:
        - Status:
            include: [401]
      response: { level: HEADERS }
```

- **The first rule that sets a value wins**, separately for `level` and `truncate_body_at`, and for the
  request and the response. A route's rules come before its group's, and `on_response` has the last word.
- **`on_response` can't ask for the request body.** It has already passed.
- **The record says which rule applied**, in the `gateway.journal.rule` attribute.

`on_response` has these predicates, besides the ones for requests:

| Predicate | Matches | Example |
| --- | --- | --- |
| `Status` | Status codes, or a whole class | `Status: { include: [404, 5xx] }` |
| `ResponseHeader` | A header's exact value | `ResponseHeader: { name: X-Cache, value: MISS }` |
| `HasResponseHeader` | That the header is there | `HasResponseHeader: { name: X-Error }` |
| `MatchResponseHeader` | A header, with a regex | `MatchResponseHeader: { name: Content-Type, regexp: ".*json.*" }` |

They look at the response the client got. Add `leg: upstream` to look at what your service sent, for instance to
tell its errors from r7's own.

### Requests that match no route { #unrouted-requests-routesyaml-unrouted }

These are not recorded unless you ask for it. Most come from scanners:

```yaml
unrouted:
  journal:
    request:
      level: HEADERS
    response:
      level: METADATA
```

The record has the route id `<unrouted>` and the reason in the `gateway.unrouted.reason` attribute:

| Reason | Answer | Cause |
| --- | --- | --- |
| `no_route` | `404` | No route matched |
| `ambiguous_path` | `400` | [A path r7 refuses](#ambiguous-paths) |
| `transfer_encoding` | `400`, `501` | A `Transfer-Encoding` other than `chunked` |
| `malformed_request` | `400` | The path, the `Host` or the `Content-Length` isn't valid |
| `too_large` | `413`, `414`, `431` | The headers or the body are over a [limit](server.md#limits-configuration-limits) |
| `trace` | `501` | The `TRACE` method |
| `regex_budget` | `500` | A regex in a route took too long |

What isn't HTTP at all gets `400`, `414` or `431`, and is never recorded.

#### Record only some of them { #rules-for-refusals }

This keeps the misses on your API, so you find the client that calls a route you removed, and drops the rest:

```yaml
unrouted:
  journal:
    request:  { level: HEADERS }
    response: { level: METADATA }
    on_request:
      - id: api-misses
        match:
          - Host: { hosts: [api.example.com] }
        request:  { level: HEADERS }
        response: { level: METADATA }
      - id: other-misses
        match:
          - UnroutedReason: { include: [no_route] }
        request:  { level: NONE }
        response: { level: NONE }
```

Only `no_route` can be matched on what is in the request. For the other reasons, use `UnroutedReason` or `Sample`
alone. Bodies are never recorded here.

## Environment variables { #environment-variable-interpolation }

Use `${NAME}` or `${NAME:default}` in any value, here and in `server.yaml`. Without a default, the variable must
be set. Write `$${NAME}` if you want the text itself.

YAML aliases (`*name`) are refused. Put shared settings on a group instead.
