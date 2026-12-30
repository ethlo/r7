# Configuration reference

Routes, filters and journal levels are in `routes.yaml`. Ports, limits and storage are in an optional
[`server.yaml`](#9-server-configuration).

## 1. Core Architecture & Semantics

`routes.yaml` says how a request is matched, what is changed on it, where it is sent, and what is
recorded.

### Configuration Validation

r7 checks the whole configuration at startup and **refuses to start** if it finds:

* Unknown filters, predicates, or configuration keys.
* Invalid regular expressions or malformed CIDR blocks.
* Cyclic/recursive `fallback` routing loops.
* Unresolvable environment variables without default values.
* Duplicate ids. Route ids and group ids share one namespace, so `gateway.route.group` and `fallback.route_id` always name one thing: `routes.yaml:12:5: routes[1].id: 'a' is not unique: group and route ids share one namespace`, at the later declaration.
* An entry of `routes` that is neither a route nor a group: `needs 'id' for a route, or 'group' for a group of routes`; one with both, a group inside a group, or a route with `routes` is refused by name too.
* A `null` that would remove an inherited value (`upstream: null`, `targets: null`, `filters: null`): `null cannot remove an inherited upstream; leave the key out to inherit it.`
* A journal rule that cannot be honoured, such as one that changes a request level that can be `FULL` after its body has streamed (see [Journal Rules](#journal-rules-on_request-on_response)).

### Root, Groups and Routes

When several routes share filters, an upstream or a match, write it once. `routes.yaml` has three levels:
the root, groups and routes. You can put `filters` and `upstream` on any of them. A route in a group must
match both the group's `match` and its own:

```yaml
version: "2026-10-13"

filters:                     # every route, one instance each for the gateway
  - SimpleMetrics

upstream:                    # inherited key by key
  timeouts:
    read: 10s
  targets:
    - url: "http://default-backend:8080"

routes:
  - group: api
    match:
      - PathPrefix:
          prefix: /api/
    filters:                 # the group's routes, one instance each for the group
      - RateLimiter:
          capacity: 100
          refill_tokens: 100
          refill_period: 1s
    upstream:
      targets:
        - url: "http://api-backend:8080"
    routes:
      - id: orders
        match:
          - PathPrefix:
              prefix: /api/orders/
        upstream:
          timeouts:
            read: 2s         # targets from the group, connect from the default
      - id: users
        match:
          - PathPrefix:
              prefix: /api/users/

  - id: site                 # the root's targets and timeouts
    match:
      - PathPrefix:
          prefix: /
```

* **Order.** Entries are tried in the order written, a group's routes in place. A group's `match` is tested once; a request it does not match skips the group's routes, and one it matches but none of its routes does goes on to the entry after the group. A group without `match` matches every request. Groups nest one level: a group holds routes, not groups.
* **Filters.** A request runs the root's filters, then its group's, then its route's own, and their response phases in the reverse order. A filter is one instance for everything beneath the level it is declared on: a `RateLimiter` at the root is one set of buckets for the gateway, one in a group is one set for the group's routes. A `CircuitBreaker` guards one upstream, so it is a route's filter only: at the root or on a group it is refused at startup with `[filters[0]] CircuitBreaker can be declared on a route only, not on the root.`, and the editor flags it there.
* **Upstream.** Each key of `upstream` (`targets`, `timeouts`, `health_check`, `strategy`, `fallback`, `preserve_host`) comes from the route if it names it, else its group, else the root. A route with `targets` at no level has no upstream, which suits a route whose filters answer every request (`ReturnResponse`, `StaticContent`); if the route or its group names `upstream` keys but no level names `targets`, the file is refused: `[routes.api.routes.orders.upstream.targets] Upstream configuration must contain at least one target configuration: name targets here, on group 'api' or at the root`. Leaving a key out inherits it; `null` cannot remove an inherited value.
* **Shared upstreams.** An upstream is one connection pool and one health state for every route that takes all of its keys from the same declaration: in the example, `users` shares the group's upstream with any other route of `api` that names no `upstream` key, so a target the health check marks down is down for all of them, and `site` shares the root's with every route where neither the route nor its group names a key. A route that names any key, as `orders` does, has an upstream of its own. A reload builds new upstreams; requests in flight finish on the old ones.
* **Journal.** A route in a group is journaled with `gateway.route.group` next to `gateway.route.id`.

Every load logs the file's `version` and the SHA-256 of the file as it was read, before interpolation: `Configuration routes.yaml successfully loaded 3 routes from version 2026-10-13, source digest sha256:…`. The management API has them as `route_version` and `route_source_digest`, so you can always see which file a running gateway has loaded.

### YAML

Each config file is one YAML document; a second (`---` followed by more) is refused at startup. Anchors (`&name`) are allowed but do nothing, and an alias (`*name`) is refused with its line, `routes.yaml:13:15: *backend is an alias, which r7 does not read; write the value out in full`, rather than read as the text `backend`. Share settings by declaring them on a group or the root. Of YAML's tags only `!!str` is read (`port: !!str 8080` is the text `8080`); any other, such as `!!int` or `!!binary`, is refused with its line. A float is read as the text it was written as, so `id: 1.10` is the route `1.10`, not `1.1`.

A whole-number setting takes a number or text holding one (`port: 8080`, `port: '8080'`, `port: ${PORT:8080}`), and refuses `8080.5` and a number out of its range rather than truncating it. A true/false setting takes `true` or `false` (as text, in any case) and refuses a number. An enum such as a journal `level` takes its name as the reference writes it (`METADATA`), never a number. An empty value (`''`) is refused for any setting that is not text.

### Environment Variable Interpolation

Configuration values support environment variable injection using the `${VAR_NAME:default_value}` syntax.

* The file is parsed as YAML first, then each individual scalar value is interpolated - not the
  raw file text. An environment value can therefore never add, remove, or restructure YAML nodes
  (e.g. by containing a colon or a newline); it can only become part of the text of the value it
  was substituted into.
* Values are injected prior to type-casting.
* If a variable is missing and no default is provided, configuration validation fails.
* `$${...}` is not interpolated: it stands for the literal text `${...}`. Use it where a value
  needs `${` for its own syntax. The `RewritePath` and `TemplateRedirect` templates do not: they
  write a named group as `{name}`, so `${...}` there is always an environment variable.

### Header Case Sensitivity

**Header names are never case sensitive in r7**, as RFC 9110 requires. That goes for predicates (`RequestHeader`), filters (`SetRequestHeader`) and CORS. Only ASCII letters are folded, whatever the locale.

---

## 2. Operational Guarantees

### Deterministic Behavior

The order never changes from one request to the next:

* Routes are tried in the order you wrote them.
* Request filters run in the order you wrote them, one at a time. Response filters run in the reverse order.
* The upstream target is chosen by the load-balancing strategy and nothing else.

### Failure Boundaries (Fail-Closed)

A filter that refuses a request is normal. A filter that fails unexpectedly is not, and then r7 **fails closed**: it stops there, runs no more filters, response filters included, and answers `500 Internal Server Error`. A request that is only half changed is never sent upstream.

### Hot Reloads & State

Save `routes.yaml`, and r7 loads it without dropping a request.

* A change is live within about two seconds. If it has an error, it is rejected and the running routes stay in place.
* The routes are swapped in one step. No request sees half of each.
* r7 checks the file every second, and loads a change when two checks at least half a second apart see the same content. That covers an ordinary save. To be certain that a half-written file is never loaded, write a temporary file and `mv` it over `routes.yaml`.
* Requests in flight finish on the configuration they started with.
* State in filters is reset on a reload, such as a tripped `CircuitBreaker` or the buckets of a `RateLimiter`. This is by design and can't be configured: the new settings apply at once.
* There is **one instance per declaration**, shared by every route beneath it. A `RateLimiter` at the root is one limit for the whole gateway, and one on a group is one limit for the group. If you declare it on several routes, each route has a limit of its own.

---

## 3. Execution Semantics

A request always goes through these steps, in this order:

0. **Request validation.** A request that is malformed or too large, or has a bad [Transfer-Encoding](#transfer-encoding) or an [ambiguous path](#ambiguous-paths), is refused before anything else runs. [Unrouted Requests](#unrouted-requests-routesyaml-unrouted) lists the refusals and their statuses.
1. **Matching.** Routes are tried in the order they are declared. A group's `match` is tested once, before its routes' own (see [Root, Groups and Routes](#root-groups-and-routes)).
2. **The first match wins**, and no other routes are tried. If nothing matches, the answer is `404 Not Found`.
3. **Root request filters**, in the order they are declared.
4. **Group and route request filters:** the group's, then the route's own.
5. **Upstream.** The request is sent to the target.
6. **Route and group response filters:** the route's own, then its group's.
7. **Root response filters**, last.
8. **Journal.** The exchange is recorded.

When a filter answers the request itself (`ReturnResponse`, a refusal, a redirect, `StaticContent`), step 5 is skipped and the rest is the same. The response filters run once, just before the response head is written, and the client gets the headers they set.

### Ambiguous Paths

r7 matches routes on the decoded path, but the upstream gets the raw one and normalises it in its own way. If the two disagree, a request can match an open route and reach something that another route protects. `/public/../admin` matches `PathPrefix: /public`, and most upstreams serve it as `/admin`.

So r7 answers `400 Bad Request` when the decoded path has:

* a `.` or `..` segment, including with path parameters (`..;x`, which Tomcat and Spring treat as `..`);
* an empty segment (`/a//b`), including one with only path parameters (`/a/;x/b`), which many servers read as `/a/b`. A trailing `/` is not an empty segment;
* a backslash (`\`), which some servers treat as `/`;
* a control character (for example from `%00` or `%0a`);
* percent-encoding of `.`, `/`, `\` or `%` that is still present after decoding, such as an encoded slash (`%2F`) or a double-encoded `%252e`;
* percent-encoded bytes that are not UTF-8 (`%FF`), or a double-encoded byte from `%80` to `%FF`.

The check always runs and can't be configured. No route is tried and no filter runs for such a request, and it is journaled only if you set up [Unrouted Requests](#unrouted-requests-routesyaml-unrouted).

Some of these are valid URIs. `/a/../b` is legal on the wire, but it is also exactly what makes a gateway and an upstream disagree. Browsers and most HTTP libraries resolve dot segments before they send (RFC 3986 §5.2.4), so they are not affected. A client that sends them literally must normalise its paths first.

Clients don't resolve empty segments. If your API takes a URL in its path (`/proxy/https://example.com/x`), take it as an encoded query value instead (`/proxy?url=https%3A%2F%2Fexample.com%2Fx`).

### HTTP/1.0

r7 serves HTTP/1.0 requests too. The connection always closes after the answer, and an `Upgrade` is ignored. The request needs exactly one `Host`, like any other, because routes are found by it. A `Transfer-Encoding` in it is refused with `400`.

### Transfer-Encoding

r7 only accepts `Transfer-Encoding: chunked`. Anything else, such as `chunked, identity` or the header twice, is answered with `400 Bad Request` before routing, and the connection is closed. The status is `501 Not Implemented` for `gzip, chunked`, where only the coding under `chunked` is the problem. If r7 and the upstream read the list differently, they would disagree on where the body ends, and that is how requests are smuggled. RFC 9112 §6.3 requires the refusal when the last coding is not `chunked`.

### Phase-Aware Filters

You write all filters in one `filters` list, and each one runs in the phase where it has something to do. `AddRequestHeader` runs in step 3 or 4. `SetResponseHeader` waits for step 6 or 7, when there is a response.

### Short-Circuiting Flow

A filter that answers the request itself, such as a failed `Require*` or a `ReturnResponse`, ends the request phase. The remaining request filters and the upstream are **skipped**. Then the response phases run on that answer, innermost first, for the filters whose request phase ran.

---

## 4. Upstream Configuration

`upstream` says where r7 sends the request, how it spreads the load, and what happens when a target is down. You can write it on a route, a group or the root, and each key is inherited separately: see [Root, Groups and Routes](#root-groups-and-routes).

| Parameter | Type | Default | Description |
| --- | --- | --- | --- |
| `strategy` | Enum | `ROUND_ROBIN` | How requests are spread across the available targets. `ROUND_ROBIN` is currently the only strategy: each request starts at the next target in turn, passing over targets that are down or whose connection pool is full. |
| `targets` | List | Required, at some level | A list of downstream nodes (`url`) capable of handling the request. Inherited from the group or the root when the route does not name it. |
| `health_check` | Object | None | Active background health monitoring. |
| `timeouts` | Object | None | Networking timeouts for this upstream. |
| `fallback` | Object | None | Alternate routing logic if primary targets fail. |
| `preserve_host` | Boolean | `false` | Sends the client's `Host` header to the target instead of the target's own, for an upstream that serves several sites by name. A request without a `Host` gets the target's. TLS server name indication and the certificate check still use the target's host. `X-Forwarded-Host` carries the client's `Host` either way. |

### Targets

The upstream needs at least one target.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `url` | String | Yes | The fully qualified URL (must begin with `http://` or `https://`). The host is a name such as `api.example.com` or `my_service`, an IPv4 address written as four numbers from 0 to 255 without leading zeros, or a bracketed IPv6 address without a zone: a bare number such as `123` or `0x7f`, and `010.0.0.1`, are refused, since resolvers read them as IPv4 addresses in different ways. A port is 1 to 65535. The URL holds no query or fragment (each request carries the client's query) and is ASCII: percent-encode other characters in the path. Its path is prepended to every forwarded request path. User info (`user:password@`) is refused, and not repeated in the message: r7 never sends it, so set credentials with `InjectBasicAuth`. For `https`, the certificate chain is checked against the root certificates r7 trusts (see [Proxy Client](#proxy-client-proxy)), and the certificate must name the target's host. |

### Health Check (`health_check`)

r7 probes each target in the background, takes it out when it fails and puts it back when it recovers.

| Parameter | Type | Default | Description |
| --- | --- | --- | --- |
| `path` | String | `/health` | The URI path appended to the target URL for the ping request. |
| `interval` | Duration | `10s` | The frequency of background HTTP probes. |
| `rise` | Integer | `2` | Consecutive successes required to mark an offline node healthy. |
| `fall` | Integer | `2` | Consecutive failures required to evict a healthy node. |
| `override` | Enum | `NONE` | **Warning:** `FORCE_DOWN` evicts the target regardless of probe success. `FORCE_UP` routes to the target regardless of probe failure. |

A probe is a `GET` of `path` on the target's host and port, in place of the target URL's own path. It must answer `200` within 2 seconds.

Probing starts when the routes are loaded, so a dead target is found before the traffic reaches it. Targets start out healthy, the first probe goes out at once, and a target is taken out after `fall` failed probes in a row. A reload starts over, with new monitors and new health state.

### Timeouts (`timeouts`)

| Parameter | Type | Default | Description |
| --- | --- | --- | --- |
| `read` | Duration | `30s` | The longest wait for any one read from the upstream: the response head, or the next bytes of its body. A slow body that keeps sending bytes is not cut off by it, and neither is it cut off by the proxy's `max_request_time`, which ends once the response head is in: a large download takes as long as it keeps arriving. A wait is checked every 250 ms, so it ends at most 250 ms past `read`. At least `1ms` and at most `24d` (2147483647 ms, the proxy client's int millisecond limit). |
| `connect` | Duration | `5s` | Maximum time to wait for a connection to a target, including the TLS handshake for `https` targets. A target that does not answer in time counts as unreachable, and nothing has been sent to it, so the request can go to another target. Connecting never runs past the proxy's `max_request_time`: once that is used up the request is answered `504`. At least `1ms` and at most `24d`. |

### Fallback (`fallback`)

A fallback is another route that takes over when none of the targets is available, which means that `health_check` has marked them all as down. A chain `a -> b -> c` is allowed, and each route falls back only when its own targets are down. **A cycle (`a -> b -> a`) is refused at startup.**

The request is then handled as if it had matched the fallback route: its filters, its upstream (or its own fallback) and its response filters. What happens to the first route's filters depends on their phase:

* **Upstream-phase filters don't run.** The fallback's upstream never gets what `InjectBasicAuth`, `SetRequestHeader` or a rewrite on the first route would have set.
* **Request filters that already ran are not run again**, such as `Cors` or `RateLimiter` on the root, the group or the route. They still get their later phases (upstream, response and completion) on the same instances, so their state stays right.
* **The fallback's group filters run** if it is in another group. Root filters run once per request.

The exchange is journaled at the first route's levels and tagged with `gateway.fallback.id`.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `route_id` | String | Yes | The `id` of another route to execute (e.g., a stubbed mock route). A group's id is refused: a fallback names a route. |

A `fallback` on a group is inherited by every route in it, also by the fallback route if it is there. A route that would fall back to itself is refused: `Route 'spare' inherits fallback.route_id 'spare' from group 'api', which names the route itself.` Put the fallback route outside the group, or set `fallback` on the routes that use it. At the root, `fallback` is always refused, because it always names a route beneath it.

---

## 5. Predicates

A predicate is a condition. Routes use them to match requests, and so do [journal rules](#journal-rules-on_request-on_response).

* **Regex Semantics:** All regex predicates and `RequireMatch*` filters take the syntax of Rust's [`fancy-regex`](https://docs.rs/fancy-regex/latest/fancy_regex/#syntax): that of the [`regex`](https://docs.rs/regex/latest/regex/#syntax) crate, with look-around, back-references and atomic groups, but without calls to a group (`\g<1>`). They must match the **whole value**, as if anchored with `^` and `$`: `user` does not match `superuser`. Use `.*user.*` to match anywhere in the value. Matching is **case-sensitive** unless the inline flag `(?i)` is used. `\d`, `\w` and `\s` match **ASCII only**, where the engine's own documentation says Unicode: a pattern often decides what gets through. Write `\p{Nd}` for any digit and `\p{L}` for any letter. `\b` and `(?i)` do know letters outside ASCII.
* **Repeated Values:** When a query parameter, header or cookie occurs more than once, a value check (`QueryParameter`, `MatchQueryParameter`, `RequestHeader`, `MatchRequestHeader`, `Cookie`, `MatchCookie`, and the `RequireMatch*` filters) passes only if **every** occurrence passes. Upstream frameworks disagree about which occurrence wins (the first, the last, or all of them combined), so `?role=user&role=admin` must not satisfy a check on `role` that the upstream then reads as `admin`. A header value that is a comma-separated list on one line is matched as one value. Presence checks (`Has*`, `Require*` without a pattern) are unaffected.
* **Regex Cost:** A pattern without look-around, back-references and atomic or possessive groups runs in time linear in its input, whatever it is matched against. Any other is given up on once one match has stepped back 250,000 times, a few milliseconds of work, and a match that exceeds the limit answers the request with `500` instead of keeping a core busy. In a filter this is an ordinary refusal: response filters still run and the exchange is journaled. A normal, linear pattern never comes close; if requests fail this way, rewrite the pattern.
* **Exact or Regex:** `Path`, `PathPrefix`, `Host`, `RequestHeader`, `QueryParameter` and `Cookie` compare values literally; their `Match*` siblings take a regex. A literal value that looks like a regex (`/api/.*`, `^Bearer .+$`, `[a-f0-9]{32}`), or a path or host with Spring Cloud Gateway wildcards or templates (`/api/**`, `/users/{id}`, `*.example.com`), is logged as a warning when the routes load, with its path and line, because it would only match a client that sends those exact characters.
* **The client's request:** A request predicate tests the request as the client sent it, wherever it is used: in a route's `match` and in journal rules alike, so a `RewritePath` or `SetRequestHeader` never changes what it matches. It takes no `leg`; only [response predicates](#response-matching) do, and one written on a request predicate is refused: `[routes.x.match[0].PathPrefix.leg] PathPrefix tests the request as the client sent it and has no leg; leg applies to response predicates.`
* **Empty Matches:** An empty match block (`match: []`) never evaluates to true. This behavior is intentional to prevent accidental catch-all routes caused by omitted predicates. It is the standard pattern for defining fallback-only routes. Only that list form is fallback-only: any other empty condition, at the top of a match or inside it (`match: {}`, `match: { or: [] }`, `match: { and: [] }`, `- {}`, `not: {}`), is refused at startup.

### Logical Meta-Predicates

* `and`: True if **all** child predicates are true. Short-circuits on first failure.
* `or`: True if **at least one** child predicate is true. Short-circuits on first success.
* `not`: Inverts the result of a **single** child condition, written as a mapping (`not: { Method: { methods: [GET] } }`). A list is refused at startup, since `not: [A, B]` reads both as "not all of" and "none of": write `not: { or: [...] }` for none of several, `not: { and: [...] }` for not all of them.

### Sample

`Sample` picks requests at random. Use it in a route's `match` to send a share of the traffic to a new version:

```yaml
routes:
  - id: checkout-canary
    match:
      - PathPrefix:
          prefix: /checkout/
      - Sample:
          rate: 0.05        # one exchange in twenty
    upstream:
      targets:
        - url: "http://checkout-v2:8080"
  - id: checkout
    match:
      - PathPrefix:
          prefix: /checkout/
    upstream:
      targets:
        - url: "http://checkout:8080"
```

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `rate` | Number | Yes | The share of exchanges to match: greater than `0`, at most `1`. |

Routing makes one draw per request, so every `Sample` in the routes tests the same number. The requests that `Sample: { rate: 0.05 }` matches are also among those that `Sample: { rate: 0.1 }` matches, never a separate 5%. Journal rules make a draw of their own, shared by every `Sample` in them, so what is journaled does not follow the canary.

`Sample` tests the exchange and not a request, so it has no `leg`, and one is refused: `[routes.x.match[0].Sample.leg] Sample draws once per exchange and has no leg.`

---

### URI & Path Matching

#### Path

Matches the incoming request against an exact, fully qualified URI path.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `path` | String | Yes | The exact URI string (e.g., `/_internal/health`) to match against the request path. |

#### PathPrefix

Matches if the request path begins with a specific string prefix.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `prefix` | String | Yes | The exact string prefix (e.g., `/api/v1/`) to match against the request path. |

#### MatchPath

Evaluates the request path against a regular expression pattern.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `regexp` | String | Yes | A regex pattern the path must match. |

---

### Header Matching

#### RequestHeader

Matches if a specific HTTP header exists and its value exactly matches the provided string.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the HTTP header. |
| `value` | String | Yes | The exact value the header must contain. |

#### HasRequestHeader

Matches if a specific HTTP header exists in the request, ignoring its value entirely.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the HTTP header to check for. |

#### MatchRequestHeader

Matches if a specific HTTP header exists and its value matches a regular expression.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the HTTP header. |
| `regexp` | String | Yes | A regex pattern the header value must match. |

---

### Query Parameter Matching

#### QueryParameter

Matches if a specific query parameter exists in the URL and its value exactly matches the provided string.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the query parameter. |
| `value` | String | Yes | The exact value the query parameter must contain. |

#### HasQueryParameter

Matches if a specific query parameter exists in the URL. This will match even if the parameter is used as a flag with no value (e.g., `?debug`).

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the query parameter to check for. |

#### MatchQueryParameter

Matches if a specific query parameter exists and its value matches a regular expression.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the query parameter. |
| `regexp` | String | Yes | A regex pattern the parameter value must match. |

---

### Cookie Matching

#### Cookie

Matches if a specific cookie exists in the request and its value exactly matches the provided string.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the cookie. |
| `value` | String | Yes | The exact value the cookie must contain. |

#### HasCookie

Matches if a specific cookie exists in the request, ignoring its value entirely.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the cookie to check for. |

#### MatchCookie

Matches if a specific cookie exists and its value matches a regular expression.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the cookie. |
| `regexp` | String | Yes | A regex pattern the cookie value must match. |

---

### Network & Environment Matching

#### Host

Matches the incoming request against a list of allowed `Host` headers, ignoring case and any port. An IPv6 literal matches with or without its brackets (`[::1]:8080` matches `::1` and `[::1]`), and a trailing dot names the same host (`example.com.` matches `example.com`).

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `hosts` | List of Strings | Yes | A list of acceptable hostnames (e.g., `["api.example.com", "v2.example.com"]`). An entry may hold several, separated by commas, so `hosts: ["${HOST_LIST}"]` works for a comma-separated variable. |

#### Method

Matches the HTTP method of the incoming request against a list of allowed methods.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `include` | List of Strings | Yes | A list of allowed HTTP methods (e.g., `["GET", "POST"]`). |

#### RemoteAddr

Matches the client's IP address against a specific IP or a CIDR subnet block. It supports both IPv4 and IPv6. **Evaluates the resolved client address**: the TCP peer, or the client behind a peer listed in [`limits.trusted_proxies`](#limits-configuration-limits). By default no proxy is trusted, so a spoofed `X-Forwarded-For` cannot get past it.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `source` | String | Yes | The IP address or CIDR notation (e.g., `192.168.1.5` or `10.0.0.0/24`). An IPv4 address is four numbers from 0 to 255 (`10.0.0/8` and `010.0.0.1` are refused), also at the end of an IPv6 address (`2001:db8::10.0.0.1`); an IPv4-mapped IPv6 address (`::ffff:10.0.0.1`) is refused in favour of the IPv4 address it maps, and an IPv6 address is written without brackets or a zone (`fe80::1`, not `[fe80::1]` or `fe80::1%eth0`). The same holds for `trusted_proxies`. |

### Response Matching

Response predicates only work where there is a response: in a journal rule's [`on_response`](#journal-rules-on_request-on_response). In a route's `match` or in `on_request` they are refused: `[routes.x.match[0].Status] Status tests a response, which does not exist yet when a route is chosen; use it in on_response.`

Each one takes a `leg`: `client`, the default, is the response the client gets, and `upstream` is the one the upstream sent. They differ when r7 answers itself, as with its own `502` or `504`, and when a filter changes the status or headers. If no upstream answered, the upstream leg has no response and the predicate does not match. So `Status: { include: [5xx], leg: upstream }` finds the upstream's errors and not r7's.

#### Status

Matches if the response status is one of the listed codes or classes.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `include` | List | Yes | Codes (`404`) and classes (`5xx`, case-insensitive), from `100` to `599`. |

#### ResponseHeader

Matches if every occurrence of a response header exactly matches the provided string.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the header. |
| `value` | String | Yes | The exact value the header must contain. |

#### HasResponseHeader

Matches if the response has the header, ignoring its value.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the header to check for. |

#### MatchResponseHeader

Matches if every occurrence of a response header matches a regular expression, within the regex budget.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the header. |
| `regexp` | String | Yes | A regex pattern the header value must match. |

---

## 6. Filters

Filters change the request or the response, limit traffic, or refuse a request, once a route has matched. The name says what they do:

* **`Add*`** adds a value and keeps the ones that are there.
* **`Set*`** replaces the ones that are there.
* **`Remove*`** removes them.
* **`Require*`** refuses the request when something is missing or doesn't match.

### Mutation: Headers, Cookies, and Parameters

#### AddRequestHeader

Appends an HTTP header before forwarding the request to the upstream target.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The name of the HTTP header. |
| `value` | String | Yes | The value to append to the header. |

#### SetRequestHeader

Replaces an existing HTTP header before forwarding the request upstream.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The name of the HTTP header. |
| `value` | String | Yes | The value to assign to the header. |

#### AddResponseHeader

Appends an HTTP header on the client response before it is returned to the client.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The name of the HTTP header. |
| `value` | String | Yes | The value to append to the header. |

#### SetResponseHeader

Replaces an existing HTTP header on the client response.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The name of the HTTP header. |
| `value` | String | Yes | The value to assign to the header. |

#### RemoveRequestHeader

Deletes a specified HTTP header from the client request before it is forwarded.

`SetRequestHeader` and `RemoveRequestHeader` act on exactly the name you write, in any case: `X-Tenant` and `X_Tenant` are two headers. Some backends, mostly CGI and WSGI ones, read both as `HTTP_X_TENANT`. In front of one of those, remove the `X_Tenant` spelling as well.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the header to remove. |

#### RemoveResponseHeader

Deletes a specified HTTP header from the upstream response before it is returned.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the header to remove. |

#### SetRequestCookie

Injects or replaces a cookie directly in the `Cookie` header of the incoming request.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the cookie. |
| `value` | String | Yes | The value of the cookie. |

#### SetResponseCookie

Injects a `Set-Cookie` response header instructing the client to create or overwrite the cookie.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The name of the cookie. |
| `value` | String | Yes | The value of the cookie. |
| `domain` | String | No | The domain scope for the cookie. |
| `path` | String | No | The path scope for the cookie. |
| `max_age` | Duration | No | The time-to-live for the cookie. |
| `secure` | Boolean | No | Requires HTTPS. Defaults to `true` if omitted. |
| `http_only` | Boolean | No | Prevents client-side script access. Defaults to `true` if omitted. |
| `same_site` | Enum | No | Cross-site request forgery protection (`Strict`, `Lax`, `None`). Defaults to `Lax`. |

#### RemoveRequestCookie

Deletes a specific cookie from the `Cookie` header before the request is routed upstream.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the cookie to remove. |

#### AddQueryParameter

Appends a new query parameter to the request URL. Multiple parameters with the same name are supported.

The three query parameter filters leave every other parameter as the client wrote it, so a signature over them still holds. An added name or value is percent-encoded, a space as `%20`.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The name of the query parameter to add. |
| `value` | String | Yes | The value of the query parameter. |

#### SetQueryParameter

Replaces any existing query parameter with the specified name.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The name of the query parameter to set. |
| `value` | String | Yes | The value of the query parameter. |

#### RemoveQueryParameter

Deletes a specific query parameter from the URL before forwarding.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the query parameter to remove. |

#### AddCorrelationId

Sends r7's own request id as `X-Correlation-Id`, both to the upstream and to the client. It is the same id as `request_id` in the journal. If the client sent an `X-Correlation-Id`, it is **replaced**. Otherwise a client could put any value it liked in your upstream's logs. With `trust_incoming: true` the client's id is kept, and it is then not the `request_id` in the journal.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `trust_incoming` | Boolean | No | If `true`, an `X-Correlation-Id` already present on the incoming request is kept (and echoed back to the client) instead of being replaced with r7's own request ID. Defaults to `false`. Only enable this behind a trusted edge that itself controls or strips the header before it reaches r7. |

---

### Mutation: Path & Routing

#### StripPathPrefix

Removes a specified number of structural path segments from the beginning of the request path.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `parts` | Integer | Yes | The number of path segments (separated by `/`) to strip (e.g., `1` removes `/api` from `/api/v1`). Must be greater than 0. |

#### RewritePath

Rewrites the path that is sent upstream, with a regular expression. Every match of `regexp` is replaced, unless `replacement` sets the query. Then only the first is (see below). See [Templates](#templates) for the syntax. A literal `?` in `replacement` starts the query.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `regexp` | String | Yes | The regular expression pattern to match against the request path. |
| `replacement` | String | Yes | The replacement applied to each match: `$1` for a numbered group, `{name}` for a named one. |

`StripPathPrefix` and `RewritePath` both work on the **decoded** path, and r7 percent-encodes the result before it is sent. So a character the client encoded as data never turns into URI syntax: `/api/a%3Fb` with one part stripped reaches the upstream as `/a%3Fb`, never as `/a?b`. Encoding that wasn't needed is normalised (`%41` is sent as `A`). Write the `replacement` decoded too: a literal `%20` in it is sent as `%2520`.

A rewritten path gets the same check as the client's path: one with a `.` or `..` segment, an empty segment, a backslash or leftover percent-encoding is answered with `400` and never forwarded. Write `^/api/(.*)$` with `/$1`, not `^/api(.*)$`, whose result for `/api/users` is `//users`. With `replacement: /files/{query.name}`, `?name=../admin` is refused rather than sent as `/files/../admin`.

#### Templates

`RewritePath` `replacement` and `TemplateRedirect` `target` share one syntax:

| Write | For |
| --- | --- |
| `$1`, `$2`, ... | the numbered group of the regular expression |
| `{name}` | the group `(?<name>...)` |
| `{query.NAME}` | the value of the client's query parameter `NAME` |
| `\x` | the character `x` literally: `\$` a dollar sign and `\{` a brace. In `RewritePath`, `\?` keeps a question mark in the path, and after the `?`, `\&` and `\=` are characters of a name or value (`?q=a\&b` sets `q` to `a&b`); a `TemplateRedirect` target is already wire-encoded, so write `%3F` there. |

A brace that is not escaped starts a placeholder, and one that names no group, or is never closed, is refused at startup: `[routes.x.filters[0].RewritePath.replacement] {b} needs a source pattern with that named group (write \{ for a literal brace).` The old `$${name}` form is refused too, with `Write a named group as {name}, not $${name}.` In YAML, `\{` is written as is in a plain or single-quoted string, and as `"\\{"` in a double-quoted one.

A literal brace is a character of the result, not URI syntax, so it is sent percent-encoded like any character RFC 3986 does not allow: `target: /a\{b` answers `Location: /a%7Bb`, and a `RewritePath` `replacement` of `/a\{b` reaches the upstream as `/a%7Bb`. r7 never sends a raw brace in a URI.

A `RewritePath` `replacement` with a `?` sets the query the upstream receives:

```yaml
routes:
  - id: legacy-items
    match:
      - PathPrefix:
          prefix: /legacy
    filters:
      - RewritePath:
          regexp: "^/legacy/(?<id>[0-9]+)$"
          replacement: "/items?uid={id}&ref={query.refid}"
    upstream:
      targets:
        - url: "http://127.0.0.1:8081"
```

**A client can't add a parameter or name one.** Each capture and each `{query.NAME}` after the `?` is one parameter value, so `/legacy/1%26admin%3Dtrue` sets `uid=1&admin=true` as one value. These are refused at startup:

* a capture or `{query.NAME}` where a name goes: `A capture or {query.NAME} after the ? must be in a parameter value (name=$1), so a request can not name a parameter.`
* a query that ends in a name, where the rest of the path would go: `The query of the replacement must end in a parameter value (name=...), where the rest of the path goes.`
* a parameter with an empty name, since upstreams disagree about whether it exists: `Every parameter after the ? needs a name: ?=x, ?&a=1 and ?a=1&&b=2 each have an empty one.`

**The client's own parameters are kept.** A name that the rewrite sets replaces every occurrence the client sent: `?uid=123&uid=456` rewritten to `?uid={query.refid}` reaches the upstream as one `uid`. All other parameters keep their value, their occurrences and their order, and the query is form-encoded as UTF-8.

**A `{query.NAME}` must have one value.** If the client left it out, or repeated it with different values, the answer is `400`.

A replacement with a `?` rewrites the first match only. What follows the match in the path goes on the end of the last value. Write it decoded, as for the path.

Write `\?` to keep a question mark in the path (`"/a\\?b"` in a double-quoted YAML string).

**Rewrites don't build on each other.** Each one tests the path the client sent. When several match, the last one declared wins, so a route's rewrite wins over its group's. A rewrite that sets the query must be the only `RewritePath` that runs for the route, counting the root's and the group's: `[routes.r.filters] A RewritePath that sets the query (a ? in its replacement) must be the only RewritePath on the route, counting the root's and the group's: give each rewrite a route of its own.`

#### TemplateRedirect

Answers with a redirect. The location is a template, filled in from a regex match of the path.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `source` | String | No | The regular expression pattern to match against the request path. Left out, the filter answers every request it sees, with no captures; `target` then holds literal text and `{query.NAME}` placeholders only, and a `$1` or `{name}` is refused at startup (`$1 needs a source pattern with that many groups.`). |
| `target` | String | Yes | The destination URL template. A numbered group is `$1`, `$2`, ...; a named group is `{name}`; a query parameter's value is `{query.NAME}`; `\$` is a literal `$` and `\{` a literal brace (see [Templates](#templates)). |
| `status` | Integer | No | The HTTP redirect status code: `301`, `302`, `303`, `307` or `308`. Defaults to `302` (Found). Any other code is refused at startup: a client follows a `Location` only on a redirect. |

**Redirect everything on a route.** Leave out `source`: `target: "/?uid=urn:example:{query.refid}"` sends every request to `/` with the client's `refid` as `uid`. The parameter must be there, and if it is repeated, the values must be the same. Otherwise the answer is `400`, because there is no single value to redirect with.

**A client can't choose where it is sent.** The template is checked at startup, and the finished location before it is sent:

* An absolute `target` must be `http://host...`, `https://host...` or `//host...`, with the scheme and host written out. A capture group or a query value is only allowed after the host's `/`, `?` or `#`. Any other scheme is refused at startup (`javascript:`, `data:`, even with `//`), and so is a scheme without `//`, and whitespace at either end.
* A path `target` (`/new/$1`) must end up as a path. A location that starts with `//`, `/\`, `\`, a scheme or whitespace is answered with `400`, because a browser would leave the site for it. Otherwise `/go//evil.example` would redirect to `//evil.example`.

**A client can't add to the location either.** Captured text and query values are percent-encoded for the part of the URL they land in. Before the target's first literal `?` or `#` that is as a path, as in `RewritePath`. After it, it is as a single query or fragment value, which also encodes `&`, `=`, `+` and `;`. With `target: /new/$1`, a request for `/old/a%3Fadmin=true` redirects to `/new/a%3Fadmin=true`, not to `/new/a?admin=true`.

The part of the path that `source` doesn't match is carried over, encoded the same way. Write `target` itself in encoded form. It is sent as you wrote it.

---

### Security & Validation

The `RequireMatch*` filters follow the same regex and repeated-value rules as the predicates (see [Predicates](#5-predicates)): the whole value must match, and so must every occurrence.

#### RequireRequestHeader

Validates an HTTP header is present. Short-circuits the request if the header is missing.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the required header. |
| `reject_status_code` | Integer | No | The HTTP status code to return if validation fails. Defaults to `400`. |

#### RequireMatchRequestHeader

Validates an HTTP header is present and its value matches a specified regular expression.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the required header. |
| `regexp` | String | Yes | The regex pattern the header value must match. |
| `reject_status_code` | Integer | No | The HTTP status code to return if validation fails. Defaults to `400`. |

#### RequireQueryParameter

Validates a specific query parameter is present in the request URL.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the required query parameter. |
| `reject_status_code` | Integer | No | The HTTP status code to return if validation fails. Defaults to `400`. |

#### RequireMatchQueryParameter

Validates a query parameter is present and its value matches a specified regular expression.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the required query parameter. |
| `regexp` | String | Yes | The regex pattern the parameter value must match. |
| `reject_status_code` | Integer | No | The HTTP status code to return if validation fails. Defaults to `400`. |

#### RequireCookie

Validates a specific cookie is present in the request.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the required cookie. |
| `reject_status_code` | Integer | No | The HTTP status code to return if validation fails. Defaults to `400`. |

#### RequireMatchCookie

Validates a cookie is present and its value matches a specified regular expression.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `name` | String | Yes | The exact name of the required cookie. |
| `regexp` | String | Yes | The regex pattern the cookie value must match. |
| `reject_status_code` | Integer | No | The HTTP status code to return if validation fails. Defaults to `400`. |

#### BasicAuth

Checks HTTP Basic credentials against a list of bcrypt hashes. If they are missing or wrong, the answer is `401 Unauthorized` with a `WWW-Authenticate` challenge. If they are right, the caller's [identity](journaling.md#the-callers-identity) is journaled in plain text, with scheme `basic` and the username as subject.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `users` | List | Yes | Entries in htpasswd format, `username:bcrypt-hash`; see the cost advice below. |
| `realm` | String | No | The authentication realm presented to the client. Defaults to `Secure Area`. |
| `forward_credentials` | Boolean | No | Whether the client's verified `Authorization` header is passed on to the upstream. Defaults to `false`. A header another filter set in its place (such as `InjectBasicAuth`) is always kept. |

r7's listener is plaintext HTTP, so anyone on the network path between the client and r7 can read the credentials. Only use this filter on a network you trust.

Only bcrypt hashes are accepted (`$2a$`, `$2b$`, `$2x$` or `$2y$`, cost 4-31). htpasswd's MD5, SHA-1 and crypt formats are refused at startup, and so are duplicate usernames and malformed entries. A request with more than one `Authorization` value is answered with `401`, because only one of them could be checked.

```yaml
filters:
  - BasicAuth:
      realm: "Admin API"
      users:
        - "alice:$2y$12$agcM9nDVmZGTJPT.ldejs.zoYitvQGSKw4FIG2Bt9bpsYf89eaeLG"
        - "bob:${BOB_HTPASSWD_ENTRY}"
```

**Wrong passwords can't starve the gateway.** bcrypt is slow on purpose, so all the `BasicAuth` filters together use at most half the CPU cores (at least one). A request that has to wait more than 250 ms for its turn is answered with `503 Service Unavailable` and `Retry-After: 1`. Credentials that have been verified are cached and skip bcrypt.

**Password guessing.** `BasicAuth` has no lockout. bcrypt slows each guess down, but nothing limits how many guesses a client gets over time. On any route that untrusted clients can reach, put a `RateLimiter` in front, so that a client is refused before its guess costs a bcrypt:

```yaml
filters:
  - RateLimiter:
      capacity: 20
      refill_tokens: 5
      refill_period: 1m
  - BasicAuth:
      users:
        - "alice:${ALICE_HTPASSWD_ENTRY}"
journal:
  on_response:
    - id: failed-logins     # every failed login is journaled, even when nothing else is
      match:
        - Status:
            include: [401]
      request: { level: METADATA }
```

The limiter counts per client address (an IPv6 /64 by default), so it slows down a single source. Guessing spread over many addresses needs a limit in front of r7 as well.

**Choosing a cost.** Use at least 10. `htpasswd -B` defaults to 5, so create entries with `htpasswd -nB -C 12 <user>`. It asks for the password, which keeps it out of the shell history and the process list. Each step doubles the cost of a check, and of a guess.

**Failed logins are in the journal, not in the log.** The record has the request id, the client address and the time. The `failed-logins` rule above records them even on a route that otherwise journals nothing, and names itself in `gateway.journal.rule`.

**Use the same cost for every user.** A failed check always costs a full bcrypt, whether the username exists or not, so the response time does not show which usernames exist. With mixed costs it does, because a faster answer points to a cheaper user.

#### JwtAuth

Checks a `Bearer` JWT against the signing keys of its issuer. If the token is missing or invalid, the answer is `401 Unauthorized` with a `WWW-Authenticate: Bearer` challenge. If it is valid, the caller's [identity](journaling.md#the-callers-identity) is journaled in plain text: the issuer, the subject (`sub`) and the username.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `issuer` | String | One of `issuer` or `issuers` | The `iss` a token must carry, for a single issuer. |
| `jwks_url` | String | With `issuer` | The JWKS endpoint the issuer's signing keys are fetched from. Must be `https`; plain `http` is accepted only for a loopback host (`localhost`, `127.0.0.1`, `[::1]`), since whoever can alter the keys in transit can sign in as anyone. Its host follows the same rules as a target `url`. |
| `issuers` | List | One of `issuer` or `issuers` | The issuers whose tokens are accepted, each with its own keys, in place of `issuer` and `jwks_url`. Each entry has an `issuer` and an optional `jwks_url`; see [several issuers](#several-issuers). |
| `audience` | String | Yes | A value the token's `aud` must contain. |
| `username_claim` | String | No | The claim journaled as the caller's username. Defaults to `preferred_username`. |
| `clock_skew_seconds` | Integer | No | Clock skew allowed on `exp` and `nbf`, 0-300. Defaults to `60`. |
| `jwks_cache_duration` | Duration | No | How long fetched keys are cached, at least `1m`; they are refreshed in the background shortly before they expire. Defaults to `5m`. |
| `forward_credentials` | Boolean | No | Whether the client's verified `Authorization` header is passed on to the upstream. Defaults to `false`. A header another filter set in its place (such as `InjectBasicAuth`) is always kept. |
| `forward_claims_as_headers` | Map | No | Claim name to upstream header name. Each listed string claim is set on the upstream request under that header; a value that cannot be a header (a character beyond ISO-8859-1, or a control character) is left out, and the gateway logs a warning naming the claim, never its value, at most once a minute per filter. Every listed header is removed from the client's own request first, in any spelling a backend could read as it (`X_User_Id` as well as `x-user-id`), so a client can never supply one itself. |

```yaml
filters:
  - JwtAuth:
      jwks_url: "https://auth.example.com/realms/tenant-a/protocol/openid-connect/certs"
      issuer: "https://auth.example.com/realms/tenant-a"
      audience: "billing"
      forward_claims_as_headers:
        sub: X-User-Id
        preferred_username: X-User-Name
```

**What a token needs.** An asymmetric signature (RS, PS or ES, 256 to 512 bits), a numeric `exp`, a `sub`, and the type `JWT`, `at+jwt` or none.

**Why `audience` is required.** An identity provider signs the tokens of all its clients with the same keys. Without an audience, a token issued to any client of the realm would pass. Keycloak only adds the client to `aud` if you set up an audience mapper on the client scope.

**What the client is told.** A `401` never says why the token was refused. A request with more than one `Authorization` value also gets `401`. If the keys can't be fetched, the answer is `503 Service Unavailable` with `Retry-After: 5`, so nobody mistakes an outage at the identity provider for bad credentials.

**Unknown key ids.** If a token names a key that is not in the cache, r7 fetches the keys again, at most twice per 30 seconds. If it can't, the token is refused with `401`. So a token with a made-up key id never looks like an outage.

##### Several issuers

One route can accept tokens from several issuers, for example a Keycloak with one realm per tenant. Each realm has its own keys and its own `iss`. List every issuer you trust:

```yaml
filters:
  - JwtAuth:
      issuers:
        - issuer: "https://auth.example.com/realms/tenant-a"
        - issuer: "https://auth.example.com/realms/tenant-b"
        - issuer: "https://login.example.org/oauth2"
          jwks_url: "https://login.example.org/oauth2/keys"
      audience: "billing"
      forward_claims_as_headers:
        iss: X-User-Issuer
        sub: X-User-Id
```

* **Only listed issuers are trusted.** The token's `iss` must be exactly one of them. It is checked before any key is looked up, so a token from someone else gets `401` and causes no network call. There is no prefix or wildcard, on purpose: every realm of a Keycloak can mint tokens with any username and audience, so if you trust the host, you also trust the test realm.
* **Each issuer has its own keys.** A token is only checked with the keys of the issuer it names. Without `jwks_url`, r7 fetches them from the issuer followed by `/protocol/openid-connect/certs`, which is where Keycloak has them. For any other identity provider, set `jwks_url`.
* **One issuer's outage is its own.** Keys are cached per issuer and refreshed in the background. If they can't be fetched, only that issuer's tokens get `503`.
* **Identify users by issuer and subject.** `sub` is only unique within its issuer, and usernames are worse: two tenants can both have an `alice`. Forward `iss` together with `sub`, as above, so the upstream can tell them apart. The journal always has the issuer.

`issuers` replaces `issuer` and `jwks_url`; setting both forms is refused. So are an empty list, an issuer listed twice, a malformed or plain-`http` `jwks_url`, and an entry without `jwks_url` whose issuer is not an `https` URL to derive it from (`http` only for a loopback host).

#### ClientCredentials

Old clients often only speak Basic, while your services only accept JWTs from the identity provider. `ClientCredentials` takes the client's Basic pair as an OAuth client id and secret and exchanges it for an access token (the client credentials grant, RFC 6749 §4.4). The upstream gets `Authorization: Bearer <token>` in its place. So the upstream trusts one issuer, whichever way the caller came in.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `token_url` | String | Yes | The token endpoint. `https`, or `http` on a loopback host only, without credentials or any `@` in it, and without a query or fragment: the client's secret is sent to it. |
| `issuer` | String | Yes | The `iss` the returned token must carry. |
| `audience` | String | Yes | A value the returned token's `aud` must contain. |
| `jwks_url` | String | No | The JWKS endpoint the returned token is verified against, with the same rules as `JwtAuth`'s. Defaults to the issuer followed by `/protocol/openid-connect/certs`, where Keycloak publishes a realm's keys. |
| `scope` | String | No | Space-separated scopes requested with each exchange. Without it, the identity provider grants the client's default scopes. |
| `realm` | String | No | The realm in the `WWW-Authenticate: Basic` challenge. Defaults to `Secure Area`. |
| `max_concurrent_exchanges` | Integer | No | Exchanges this filter runs at once, 1-1024. A request that cannot start one within 250 ms is answered with `503` and `Retry-After: 1`. Defaults to `16`. |

```yaml
filters:
  - RateLimiter:
      capacity: 20
      refill_tokens: 5
      refill_period: 1m
  - ClientCredentials:
      token_url: "https://auth.example.com/realms/tenant-a/protocol/openid-connect/token"
      issuer: "https://auth.example.com/realms/tenant-a"
      audience: "billing"
      scope: "billing.read"
```

**Where the credentials are checked.** The token endpoint and the issuer are fixed for the filter. A client never chooses where its credentials are checked. If you have several tenants, give each one its own route, by host or path, with its own `ClientCredentials`. r7 sends the id and secret form-encoded (`client_secret_basic`, RFC 6749 §2.3.1) and follows no redirect from the token endpoint. The password grant is not supported, because OAuth 2.1 removes it.

**What the upstream receives.** The token is checked by the same rules as in [`JwtAuth`](#jwtauth) before it is used, so a token for another audience never reaches an upstream. The client's own `Authorization` header is always removed. The [identity](journaling.md#the-callers-identity) is journaled with scheme `client_credentials` and the token's issuer and subject. The username is the token's `client_id` claim (Keycloak's), else `azp`, else the Basic client id.

**What the client is told:**

* `401` with a Basic challenge when the identity provider refuses the credentials (`401`, or `400` with `invalid_client`, `unauthorized_client` or `invalid_grant`), and when the request has more than one `Authorization` value.
* `503` with `Retry-After: 1` for everything else, because then the credentials were not the problem. That is an endpoint or keys that can't be reached, a response that takes more than 7 seconds or is larger than 64 KB, any other status or error, or a token that fails the check. The first one after a load is logged as a warning with the reason, and later ones at debug.

**Caching.** A token is reused for the same credentials until 30 seconds before it expires, so the identity provider sees one exchange per client per token lifetime. Requests with the same credentials at the same time share one exchange, which carries on for the others if the client that started it goes away. Failed exchanges are never cached, and a reload starts with an empty cache.

* **Keep access tokens short-lived.** A client you disable at the identity provider keeps its cached token until 30 seconds before it expires. Keycloak's default lifetime is 5 minutes.
* **Treat a memory dump of the gateway as a secret.** The cache has the tokens. The credentials are only there as a SHA-256 digest.

**Setting up the old clients.** Give each installation its own confidential client at the identity provider, with only the scopes it needs. Then one leaked secret is one client to disable. Put a `RateLimiter` in front, as in the example. Every wrong secret is an exchange that the identity provider has to hash, and it locks out clients that fail too often. So anyone who can reach the route could lock out a working installation. Prefer a temporary lockout for these clients.

#### InjectBasicAuth

Logs in to the upstream with Basic credentials: r7 sets the `Authorization` header for you.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `username` | String | Yes | The authentication username. |
| `password` | String | Yes | The authentication password. |

#### RequestSizeLimit

Limits the size of request bodies.

* **Declared length** (`Content-Length`): a request declaring more than `max_size` is refused with `413 Payload Too Large` before anything is sent upstream; a malformed or negative length is refused with `400`.
* **Undeclared length** (chunked): the body is counted as it streams. Once it is larger than `max_size`, r7 closes both the client connection and the upstream connection, so the upstream never gets the request as complete. By then it may be too late to send a response, and the client sees the connection close instead of a `413`.

The server-wide `limits.max_entity_size` applies on top of this and cannot be raised by it.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `max_size` | Size | Yes | The maximum allowed request size formatted with a size suffix (e.g., `10MB`, `500KB`). |

#### Cors

Answers CORS preflights (`OPTIONS` with both `Origin` and `Access-Control-Request-Method`) with `204 No Content`, and adds the Access-Control headers to other responses. Any other `OPTIONS` request goes to the upstream.

* A preflight from an origin that is not allowed gets `204` with no Access-Control headers at all, so it learns nothing about the policy.
* When `allowed_origins` is a list rather than `*`, every response carries `Vary: Origin` (added to any existing `Vary`), so a shared cache never serves one origin's answer to another.
* The filter's policy is authoritative: if the upstream sends `Access-Control-Allow-Origin` or `Access-Control-Allow-Credentials` for an origin the filter does not allow, they are removed, and with `allow_credentials` off an upstream `Access-Control-Allow-Credentials` is removed for allowed origins too.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `allowed_origins` | String | Yes | Comma-separated list of permitted origins, or `*` to allow any origin. |
| `allowed_methods` | String | No | Value mapped to `Access-Control-Allow-Methods`. |
| `allowed_headers` | String | No | Value mapped to `Access-Control-Allow-Headers`. |
| `max_age` | Duration | No | How long a browser may cache the preflight answer, sent as `Access-Control-Max-Age` in whole seconds. Defaults to `30m`. A bare number is refused: write `max_age: 600s`, not `max_age: 600`. |
| `allow_credentials` | Boolean | No | If `true`, sets `Access-Control-Allow-Credentials` to `true`. |

---

### Traffic Shaping & Reliability

#### RateLimiter

Limits how many requests a client may send, with a token bucket. Over the limit, the answer is `429 Too Many Requests`. The `X-RateLimit-Limit`, `X-RateLimit-Remaining` and `Retry-After` headers are set for you.

**Each client address has its own bucket** (see [`trusted_proxies`](#limits-configuration-limits)). An IPv4 address counts as it is, and an IPv6 address by its first `ipv6_prefix_length` bits. A filter can set the `rate_limit_key` attachment to use something else.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `capacity` | Long | Yes | Maximum number of tokens the bucket can hold, at most `4294967295`. An empty bucket must refill to `capacity` within 292 years (`capacity / refill_tokens` refill periods). |
| `refill_tokens` | Long | Yes | Number of tokens added to the bucket per refill period. |
| `refill_period` | Duration | Yes | The time interval (e.g., `2s`) for the token refill. |
| `max_buckets` | Long | No | Maximum number of unique identities/buckets to track. Defaults to `10000`. A bucket is dropped once it has refilled, since a fresh one is the same; when `max_buckets` clients with tokens spent are tracked, a new client's bucket replaces the one used longest ago. |
| `ipv6_prefix_length` | Integer | No | How many leading bits identify one IPv6 client (1-128). Defaults to `64`: a subscriber is typically assigned a whole `/64` and can use any address in it, so limiting per full address would give one client unlimited buckets. IPv4 clients are keyed by their full address. |

#### CircuitBreaker

Stops sending requests to an upstream that keeps failing. After `failure_threshold` failures in a row it opens, and r7 answers `503 Service Unavailable` **for the whole route**. After `cooldown_period` it lets one request through to see if the upstream is back. It is declared on a route, never at the root or on a group (see [Root, Groups and Routes](#root-groups-and-routes)).

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `failure_threshold` | Integer | Yes | The number of consecutive failures required to trip the circuit open. |
| `cooldown_period` | Duration | Yes | The time to wait (e.g., `12s`) before transitioning to a half-open state to probe upstream health. |
| `slow_call` | Duration | No | An upstream that takes longer than this to start its response (measured from when r7 began proxying) counts as a failure, whatever its status. Must be greater than zero. |

* **A failure:** an upstream `5xx`, no response (refused, reset, timed out), a response body that broke off, an answer slower than `slow_call`, or a request that fell back to another route.
* **A success:** any other answer from the upstream.
* **Neither**, and the count stays as it is: a request r7 answered without asking the upstream (a `ReturnResponse` with `5xx`, or another filter that refused it), and a client that disconnected.

If the one request that is let through proves nothing, the circuit opens again. If it has no result after another `cooldown_period`, for example because the upstream hangs, r7 gives up on it and tries with the next request.

---

### Short-Circuiting & Overrides

#### ReturnResponse

Answers with a fixed response, without calling an upstream. The content type is `text/plain; charset=utf-8` unless a `SetResponseHeader` sets it. Response filters still run on the answer, also those declared after `ReturnResponse`.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `status` | Integer | Yes | The HTTP status code to return (e.g., `200`, `418`). |
| `body` | String | Yes | The plain text or JSON payload to return in the response body. |

#### StaticContent

Serves static files from disk.

* **Only `GET` and `HEAD`.** Anything else gets `405`. Conditional requests get `304` or `412`, by `Last-Modified` and `ETag`, and a `GET` can ask for a single byte `Range`.
* **No directory listings.** A directory is served by its welcome file (`index.html`, `index.htm`, `default.html` or `default.htm`), or answered with `403 Forbidden`. Without its trailing slash it is redirected to the path the client sent plus `/`, whatever `StripPathPrefix` did to the path.
* **A path can't climb out of the directories.** One with a `..` segment is refused. Symbolic links are not followed unless you set `follow_symlinks`, and then they may lead anywhere.
* **The gateway's user must be able to read the files.** Otherwise the answer is `403`, and r7 logs a warning with the path, once per directory. The images run as uid `65532`, so a bind-mounted folder needs `chmod -R a+rX`.
* **`X-Content-Type-Options: nosniff`** is on every answer. Response filters run after that and have the last word, so they can remove it.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `directories` | List of Strings | Yes | The directories to serve from, in order (e.g. `[/var/www/html/]`). Each must exist when the routes load. |
| `follow_symlinks` | Boolean | No (default `false`) | Follow symbolic links found under a directory. The directory itself may be a symlink either way (e.g. an atomically swapped `current` release symlink); this is only needed for links inside it. |
| `serve_hidden_files` | Boolean | No (default `false`) | Serve files and directories whose name starts with `.` (e.g. `.env`, `.git/`, `.htpasswd`). When disabled, such a request is answered `404 Not Found`; `.well-known/` is always served. |
| `fallback` | String | No | A file path relative to the directories, such as `index.html` (no leading `/`), served with `200` for a path none of them has, instead of `404`. It is looked up in the directories' order and must exist in one when the routes load. |

With several directories, the first one that can answer does. That is the first with the file, or for a directory with its trailing slash, the first with a welcome file in it. So you can override a few files of a shared set without copying the rest:

```yaml
routes:
  - id: assets
    match:
      - PathPrefix:
          prefix: /assets/
    filters:
      - StripPathPrefix:
          parts: 1
      - StaticContent:
          directories: [/srv/site/assets/, /srv/common/assets/]
```

Nothing is merged: a file always comes whole from one directory. A directory that is missing at run time is skipped, for example in the middle of a swap or on a volume that isn't mounted. If they are all missing, the answer is `404`. To serve several folders, give each its own route.

**Single-page apps.** The app handles its routes in the browser, so there is no file for a path like `/orders/42`. With `fallback: index.html` it gets the app's `index.html` with `200`, like nginx's `try_files $uri /index.html`. That goes for every path that no directory has, a missing `app.js` too. Hidden files still get `404`, and a directory without a welcome file still gets `403`.

**In a container, mount the parent of each directory, not the directory itself.** A mount holds on to the directory it was given. If you replace that directory on the host, the container keeps the deleted one. r7 then logs a warning and skips it until it restarts, and answers `503` when no other directory is left. With the parent mounted, a replaced directory or a swapped `current` symlink is picked up on the next request.

#### SetStatus

Sets the status code the client gets, whatever the upstream answered.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `status` | Integer | Yes | The valid HTTP status code (100-599) to enforce on the response. |

---

## 7. Journaling & Storage

This is where you set how much is recorded. What the record looks like, and how to read it, is in [Journaling](journaling.md).

### Storage Configuration (`server.yaml -> storage`)

Where and how journals are written on disk is set in `server.yaml`; see [Storage & Journaling](#storage-journaling-storage).

### Logging Levels (`routes.yaml -> journal`)

The request and the response each have a level. Set `journal` at the root, on a group or on a route. The innermost one that names a direction decides, and a direction that nothing names is `NONE`.

| Level | Captured Data | Notes |
| --- | --- | --- |
| `NONE` | None | Disables logging completely for the route/status. |
| `METADATA` | URI, Method, Status, Timing, IP | Highly performant, minimal storage footprint. |
| `HEADERS` | Metadata + Headers | Captures both request and response headers. |
| `FULL` | Headers + Bodies | Captures bodies as they stream: whole, or their first `truncate_body_at` bytes (below). |

Header and query values that may be secrets are stored as fingerprints: see [redacted values](journaling.md#redacted-header-and-query-parameter-values).

If the request is at `NONE` and the response is journaled, the request is still recorded at `METADATA` (start line, client address and timing). A response without its request would tell you nothing.

If the levels are `NONE` and no rule can change that, the route is *silent*. Its exchanges skip the journal entirely, and no rules are evaluated for it.

#### Body cap (`truncate_body_at`)

Set `truncate_body_at` (`64KB`, `1MB`) to keep only the first bytes of each body at `FULL`. The record says that the body was cut. The body itself still streams whole. Below `FULL` the setting does nothing. When to use it is in [Capping bodies](journaling.md#capping-bodies).

```yaml
journal:
  request:  { level: METADATA, truncate_body_at: 64KB }
  response: { level: METADATA, truncate_body_at: 64KB }
  on_request:
    - id: writes
      match:
        - not:
            Method: { include: [GET] }
      request: { level: FULL }               # captured up to 64KB
```

`level` and `truncate_body_at` are inherited separately: `response: { truncate_body_at: 8KB }` on a route replaces the cap and keeps the inherited level, and a cap set at the root is the default for every `FULL` beneath it, including one a rule sets. A rule that names `truncate_body_at` replaces it, with a larger or a smaller size.

### Journal Rules (`on_request`, `on_response`)

A failed login or a `5xx` is worth more than the thousandth `200`. Rules change the level for the exchanges they match:

```yaml
journal:
  request:
    level: METADATA
  response:
    level: METADATA
  on_request:
    - id: debug-traffic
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
    - id: teapots
      match:
        - Status:
            include: [418]
      request: { level: NONE }
      response: { level: NONE }
```

* **When they run.** `on_request` is checked once the route is chosen, before its filters, against the request as the client sent it. `on_response` is checked once the response head is final, proxied or answered by r7, before a byte of it is written, and may use [response predicates](#response-matching). In both lists a request predicate tests the request as the client sent it, so a `RewritePath` or `SetRequestHeader` never changes what a rule matches.
* **Which rule wins.** For each key of each direction (`level`, `truncate_body_at`), the first matching rule that names it wins; a rule naming only `response` leaves the request to the rules after it, and one naming only a direction's `truncate_body_at` leaves its `level` to them. `on_response` overrides what `on_request` resolved. A route's rules are checked first, then its group's, then the root's.
* **Recorded.** Each rule that fires is journaled in the `gateway.journal.rule` attribute, by its `id`, or its path (`routes.orders.journal.on_response[0]`) when it has none. Ids are unique across the file.
* **Failures.** A rule whose predicate fails (a regex over its budget) does not fire, under `not` as well, and the exchange carries on: its label is journaled in `gateway.journal.rule_error`. A failing rule is often one meant to raise the level, so its failures are also counted when the exchange ends at `NONE` and leaves no record: the management view and the dashboard show a `rule_errors` count beside each rule, by its id or path. The first failure of each rule after a load is logged as a warning, with the rule's path and the exception; later ones are only counted.

The request body has already streamed when `on_response` runs, so some rules can't work. They are refused at startup, together with those that are incomplete:

| Rule | Refused with |
| --- | --- |
| `on_response` sets `request: FULL` | `[routes.orders.journal.on_response[0].request] FULL cannot be set in on_response: the request body has already streamed. Set it in on_request or as the base level.` |
| `on_response` names `request` while the base or an `on_request` rule can make it `FULL` | `[routes.orders.journal.on_response[0].request] cannot change the request level: journal.on_request[0] can make it FULL, and a request body that was journaled cannot be un-written.` |
| `on_response` names `request.truncate_body_at` | `[routes.orders.journal.on_response[0].request.truncate_body_at] the request body has already streamed; set it in on_request or as the base.` |
| A rule without `match` | `[routes.orders.journal.on_request[0]] match is required` |
| A rule with `match: []` | `[routes.orders.journal.on_request[0].match] Empty list: name at least one predicate, or remove it` |
| A rule naming neither direction | `[routes.orders.journal.on_request[0]] sets no level; name request, response or both` |
| Two rules with one `id` | `[routes.orders.journal.on_request[1].id] 'debug-traffic' is already the id of journal.on_request[0]` |

The response body is captured from its first byte, whatever `on_response` decides, because the rules run before it is written.

### Unrouted Requests (`routes.yaml -> unrouted`)

Some requests are refused before a route is chosen, so no route's journal settings apply to them:

| Reason (`gateway.unrouted.reason`) | Status | Cause |
| --- | --- | --- |
| `no_route` | `404` | No route matched. None ever matches `CONNECT`: r7 is not a forward proxy. |
| `ambiguous_path` | `400` | See [Ambiguous Paths](#ambiguous-paths). |
| `transfer_encoding` | `400`, `501` | See [Transfer-Encoding](#transfer-encoding). |
| `malformed_request` | `400` | The request target, the `Host` or the `Content-Length` is not valid. A request has exactly one `Host`, also in HTTP/1.0. |
| `too_large` | `413`, `414`, `431` | The head, or the body its `Content-Length` declares, is over a [limit](#limits-configuration-limits). |
| `trace` | `501` | TRACE is never forwarded. |
| `regex_budget` | `500` | A route predicate's pattern exhausted its regex budget. |

A request r7 cannot read as HTTP at all, such as one with a header line without a colon, is answered with `400` or `431` and is never journaled.

The others are not journaled by default. Most of them come from scanners, so record them if you need an audit trail. The top-level `unrouted` section journals them with the route id `<unrouted>`, and the reason in the `gateway.unrouted.reason` attribute. No route may use that id.

```yaml
unrouted:
  journal:
    request:
      level: HEADERS
    response:
      level: METADATA
```

Levels work as for a route, with these differences:

* **`FULL` and `truncate_body_at` are refused at startup.** r7 never reads the body of a request it refuses, and after a bad `Transfer-Encoding` it can't know where the body ends.
* **The root's `journal` does not apply here.** Otherwise the levels you chose for real routes would also record the scanners.

You can leave out either direction. As on a route, a journaled response always brings its request along at `METADATA`. The dashboard's system view shows the unrouted journal on its own. Scanners can send a lot of these, so think of the journal's retention when you choose the levels.

#### Rules for refusals

`on_request` rules work as on a route. One predicate only exists here: `UnroutedReason` matches the reason in the table above. It has no `leg`, like `Sample`, and it is refused anywhere else.

```yaml
unrouted:
  journal:
    request:  { level: HEADERS }         # every refusal
    response: { level: METADATA }
    on_request:
      - id: api-misses                   # first match wins: shields these from the next rule
        match:                           # reads the request: checked on no_route only
          - Host: { hosts: [api.example.com] }
        request:  { level: HEADERS }
        response: { level: METADATA }
      - id: skip-other-misses
        match:
          - UnroutedReason: { include: [no_route] }
        request:  { level: NONE }
        response: { level: NONE }
```

With this, a `404` on `api.example.com` has its request headers in the journal, so you can find the client that still calls a route you removed. Other misses, mostly scanners, are not journaled. `TRACE`, `/%2e%2e/` and smuggling attempts are journaled at `HEADERS`.

**A rule with any other predicate in it is only checked on `no_route`.** On every other refusal it is skipped. They happen before r7 has interpreted the request, while a miss has passed every check: an unambiguous path, valid framing and an allowed method. The whole rule is skipped, not each predicate. Otherwise `not: { Host: ... }`, written for misses, would also match a smuggling attempt and could set it to `NONE`. A rule with only `UnroutedReason` and `Sample` is checked on every refusal.

`on_response` is refused, because the reason already decides what r7 answers.

---

## 8. Complete Example Configuration

This example has most of it: path routing, method restrictions, filters, static files, conditional journaling, unrouted requests, fallback and health checks.

```yaml title="routes.yaml"
version: '{{git.rev.abbr}}'

# Filters applied to all routes, one instance each for the gateway
filters:
  - SimpleMetrics
  - AddCorrelationId

# Journal requests refused before routing: route misses, ambiguous paths, TRACE
unrouted:
  journal:
    request:
      level: HEADERS
    response:
      level: METADATA

routes:
  # Internal health loopback (Short-circuiting proxy)
  - id: internal-health-proxy
    match:
      - Path:
          path: /_internal/health
    filters:
      - RewritePath:
          regexp: "^/_internal/health$"
          replacement: "/health"
    upstream:
      targets:
        - url: "http://127.0.0.1:18888"

  # Static content handoff (Short-circuits upstream phase)
  - id: static-web-assets
    match:
      - PathPrefix:
          prefix: /assets/
    filters:
      - StripPathPrefix:
          parts: 1
      - SetResponseHeader:
          name: X-Content-Type-Options
          value: nosniff
      - StaticContent:
          directories: [/var/www/html/]

  # Complex routing with nested logical predicates
  - id: protected-admin-api
    match:
      - and:
          - PathPrefix:
              prefix: /api/admin
          - or:
              - RemoteAddr:
                  source: 10.0.0.0/8
              - HasRequestHeader:
                  name: X-Internal-VPN
          - not:
              MatchQueryParameter:
                name: debug
                regexp: "true|1"
    upstream:
      strategy: ROUND_ROBIN
      health_check:
        interval: 5s
        rise: 2
        fall: 3
        path: /system/health
      timeouts:
        read: 15s
      fallback:
        route_id: fallback-stub
      targets:
        - url: https://admin-1.internal
        - url: https://admin-2.internal
    filters:
      - RateLimiter:
          capacity: 100
          refill_tokens: 10
          refill_period: 1s
      - CircuitBreaker:
          failure_threshold: 5
          cooldown_period: 30s
    journal:
      request:
        level: METADATA
      response:
        level: METADATA
      on_response:
        - match:
            - Status:
                include: [5xx, 401, 403]
          request: { level: HEADERS }

  - id: fallback-stub
    match: [] # Empty match blocks are never hit naturally; used only via fallback
    filters:
      - ReturnResponse:
          status: 503
          body: '{"error": "Admin services currently offline"}'
      - SetResponseHeader:
          name: Content-Type
          value: application/json

```

---

## 9. Server Configuration

`server.yaml` has what belongs to the process and not to a route: ports, limits, upstream connections and journal storage. You only need it for the settings you want to change.

Without the file, r7 uses the defaults in the tables below, and says so in the startup log:

* the gateway listens on `0.0.0.0:8888`, and the management port on `127.0.0.1:18888`
* journals go to `./journals`, or to `R7_JOURNAL_DIR`
* `X-Forwarded-For` is never trusted

**The fingerprint key is the one thing you must set.** Without the file, set the `R7_FINGERPRINT_KEY` environment variable (see [`fingerprint_key`](#journal-redaction-storagejournal_security)).

**Where the files are.** r7 reads `routes.yaml` and `server.yaml` from the directory you start it in, which is `/app/config` in the images. `R7_ROUTES_CONFIG` and `R7_SERVER_CONFIG` name other paths. `routes.yaml` must exist. If you name a `server.yaml`, it must exist too, because falling back to the defaults would quietly drop your limits and trusted proxies.

### Checking a configuration before it ships

Run `--validate-only` in CI. It loads `routes.yaml` and `server.yaml` exactly as a start does, builds every route, filter and predicate, and exits. It binds no port, creates no journal directory and contacts no upstream. A JSON Schema can't replace it, because it doesn't see a duplicate route id, a fallback loop, or two settings of a filter that contradict each other.

```bash
r7 --validate-only
```

```bash
docker run --rm --env-file .env \
  -v "$PWD/routes.yaml:/app/config/routes.yaml:ro" \
  ghcr.io/ethlo/r7:1.0.0-beta.5 --validate-only
```

A valid configuration prints one line on stdout and exits `0`:

```text
routes.yaml OK, with the built-in server defaults (no server.yaml)
```

An invalid one prints the errors startup would on stderr, one per line, and exits `1`. Each line
is `file:line:column: path: message`, the form editors and terminals jump to; the path names routes
and groups by their id and every other list entry by its index. A last line counts the errors:

```text
routes.yaml:11:7: routes.api.filters[0].AddRequestHeader.name: 'name' is required
routes.yaml:11:7: routes.api.filters[0].AddRequestHeader.value: 'value' is required
routes.yaml: 2 errors
```

Any other argument exits `2`.

**If you have plug-ins, run the check with your own image.** The published one doesn't know their names, and reports them as unknown.

**Set the environment variables too.** Every `${VAR}` without a default must have a value, and so must `R7_FINGERPRINT_KEY` when there is no `server.yaml`. Placeholders are fine in a CI job without the production secrets, because the check looks at the form and not at the value.

### Server Configuration (`server`)

Where the gateway listens, and how many connections it holds.

| Parameter | Type | Description |
| --- | --- | --- |
| `host` | String | The IP address or interface the primary gateway binds to (e.g., `0.0.0.0` for all interfaces). |
| `port` | Integer | The primary port the gateway listens on for incoming traffic. |
| `max_connections` | Integer | When this many client connections are open, the gateway stops accepting new ones; they wait in the accept backlog. Defaults to `20000`. Keep it below the process's open-file limit, less what upstream connections and journals need. |
| `idle_timeout` | Duration | Closes a connection that sits between requests for this long, and a WebSocket that carries nothing either way for this long - a client that keeps a quiet WebSocket open must ping more often. A client that takes nothing of what r7 is sending it for this long (at most `15m`) is disconnected too: its side of the connection acknowledges no data and makes no room for more. A slow download that keeps moving is not. Defaults to `30s`; at most `24d`. |
| `backlog` | Integer | Length of the kernel's accept backlog. Defaults to `1000`. |

`max_connections`, `idle_timeout` and `backlog` can't be turned off. Without them, a client could hold connections until r7 has no file descriptors left and stops accepting traffic.

Each connection stays on the worker thread that accepted it. There is one worker per core, and each serves many connections. Slow work in r7 itself, such as `BasicAuth`'s bcrypt, runs on other threads, so it doesn't hold up anyone else.

### Management Configuration (`management`)

The management port has the dashboard, the health checks and the metrics.

| Parameter | Type | Description |
| --- | --- | --- |
| `host` | String | The interface for the internal management server. Defaults to `127.0.0.1`, or to the `R7_MANAGEMENT_HOST` environment variable when set; the container images set it to `0.0.0.0` so the published status port works. The endpoint has no authentication: publish it only on a private network. |
| `port` | Integer | The port for the internal management server. |
| `request_parse_timeout` | Duration | Time allowed to receive a complete request head. Defaults to `2s`. |
| `idle_timeout` | Duration | Closes a connection that sits between requests, or whose client takes nothing of its answer, for this long. Defaults to `30s`. |
| `max_connections` | Integer | Connections the management port accepts at once; more wait in the accept backlog until one closes. Defaults to `64`. |
| `allowed_hosts` | List of Strings | Host names, besides `localhost` and `host`, that a request's `Host` header may name. Empty by default. |

The timeouts can't be turned off (each must be positive and at most `24d`), and the connections are capped. The management port uses the same file descriptors as the gateway, so a client that opens connections and never finishes a request could otherwise stop the gateway from accepting traffic.

**Reaching it by a DNS name.** A request whose `Host` is not `localhost`, the configured `host`, an IP address or an entry in `allowed_hosts` gets `421`. So add the name you use to `allowed_hosts`. This stops DNS rebinding, where a web page makes its own name point to `127.0.0.1` and reads your dashboard through your browser.

**Reaching it from another machine.** Put something in front that authenticates. Don't route a path on the gateway port to it, because then every client of the gateway can read it.

**It is read-only.** Only `GET` and `HEAD` work, and anything else gets `405`. The answers have `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, and a `Content-Security-Policy` that only allows the dashboard's own script (by hash) and requests back to the same origin.

**Secrets are masked.** These are shown as `******`, also in the summaries of filters and predicates:

* `InjectBasicAuth` passwords and `BasicAuth` user hashes
* cookie values and query parameter values that filters set
* header values that filters set, unless the journal records that header as safe in that direction (see `journal_security`)
* credentials in upstream target URLs (`http://user:pass@host`)
* the patterns of `RequireMatch*` filters, and the values that predicates compare with

Besides the configuration, the dashboard shows:

* **Traffic** per route over the `SimpleMetrics` window: the answers of each `interval`, by status class from `1xx` to `5xx`, so redirects and the `101` that opens a WebSocket count as traffic too.
* **Response time** per route as p50/p95/p99 over the `SimpleMetrics` window (`period`, default 2 minutes), alongside the lifetime average. Percentiles come from a fixed histogram with four buckets per power of two and are reported as the bucket's upper bound, so they read at most 25% high; the window starts empty after a restart.
* **Reload status** of `routes.yaml`: when the running routes were loaded, and when the most recent edit was rejected. A rejected edit leaves the previous routes running; the dashboard says so but not why, since validation messages can quote configured values - the reason is in the gateway log.
* **Upstream target health** for routes with a `health_check`, from the moment routes are loaded (see [Health Check](#health-check-health_check)); a hot reload resets it.
* **Requests no route matched**, which are answered `404` and are not part of any route's figures.
* **`server.yaml` as in effect**, with every value that differs from the built-in default marked and its default beside it.
* **Gateway health** in the header: the worst status any component reports, with each component that is not `OK` listed under it and linked to its route. This is the roll-up `/health` and `/ready` carry. The header shows `STALE` once the data has stopped changing for 10 seconds.
* **Component status**: what a route's filters and its upstream report about themselves, as `OK`, `WARN` or `ERROR`. A route with a component in `WARN` or `ERROR` says so in the route list, and the route's page shows each filter's status with its detail and values. `CircuitBreaker` is `ERROR` while open and `WARN` while half-open; `RateLimiter` is `WARN` once it tracks `max_buckets` clients, since it then evicts buckets early and the limit holds less tightly; a health-checked upstream is `WARN` while some of its targets are down and `ERROR` while all are. A custom filter can report its own (`status()`, see [Writing a plug-in](extensibility.md#writing-a-plug-in)).

#### Paths

| Path | Answers |
| --- | --- |
| `/metrics` | Prometheus metrics, in the text format (`text/plain; version=0.0.4`). |
| `/health` | `200` with the gateway's health (below), or `503` with `{"status":"DOWN"}` once the status snapshot is more than 10 seconds old. For liveness probes. |
| `/ready` | The same, and also `503` while the gateway's health is `ERROR`. For load balancers that should stop sending traffic to a gateway with a broken component. |
| any other | The dashboard, or with `Accept: application/json` the data behind it. |

The JSON and the metrics are rendered together every 2 seconds, so they always agree, and it costs the gateway the same however many dashboards and scrapers you have. `rendered_at` in the JSON says when the data was read.

`/health` fails when that snapshot is too old, because the same scheduler runs the health checks and reloads `routes.yaml`. If it has stopped, the gateway needs a restart. An open circuit breaker or an upstream that is down never makes `/health` fail, since a restart wouldn't help.

Otherwise both paths answer with the gateway's health, so one request shows its state:

```json
{"status":"UP","health":"ERROR","problems":[
  {"route":"orders","component":"CircuitBreaker","position":2,"health":"ERROR","detail":"Open since 2026-10-08T10:40:12Z"},
  {"route":null,"component":"routes.yaml","position":null,"health":"WARN","detail":"Rejected at 2026-10-08T10:41:03Z: the previous routes still run; the reason is in the gateway log"}]}
```

`health` is the worst that any filter or upstream reports (see Component status above), and `problems` lists each one that is not `OK`. `route` is the group's id for a group's filter, and null for a root filter, for `routes.yaml` and for `journal`. These count too:

* **`WARN`:** the last edit of `routes.yaml` was rejected.
* **`WARN`:** the journal's disk has less free space than two more segments per shard (2 × `shard_count` × `shard_size`; component `journal`).
* **`ERROR`:** a journal shard has stopped because it could not write, usually because the disk is full (component `journal`). It lasts until the gateway restarts.

**When a shard has stopped**, r7 refuses what it can't record. A request that would be journaled is answered with `503` before the upstream is asked. The level it has at that point decides, so an `on_response` rule that would have lowered it to `NONE` comes too late. If a request is only journaled because of an `on_response` rule, the upstream has already answered, and the client gets `500` instead of that answer.

**Use `/ready` as a readiness probe only when the replicas don't share what fails.** If they all have the same upstream and it goes down, they all turn `503` together, and the load balancer has nowhere to send the traffic.

#### Metrics

| Metric | Type | Labels | What it counts |
| --- | --- | --- | --- |
| `r7_info` | gauge | `version` | Always `1`; carries the running version. |
| `r7_start_time_seconds` | gauge | | When the process started, in seconds since the epoch. |
| `r7_gateway_health` | gauge | | The gateway's health, as `/health` reports it: `0` OK, `1` WARN, `2` ERROR. The one series to alert on. |
| `r7_routes_config_rejected` | gauge | | `1` while the latest edit of `routes.yaml` was rejected and the previous routes still run. |
| `r7_unrouted_requests_total` | counter | | Requests no route matched. |
| `r7_connections_active` | gauge | | Open client connections to the gateway port. |
| `r7_journal_available_bytes` | gauge | | Free space for journals in `work_dir`. |
| `r7_journal_bytes_total` | counter | `shard` | Bytes the journal placed in its segments, after compression. |
| `r7_journal_segments_deleted_total` | counter | | Segments `storage.retention` deleted since the gateway started. |
| `r7_route_requests_total` | counter | `route`, `code` | Responses sent to clients. |
| `r7_route_upstream_responses_total` | counter | `route`, `code` | Responses received from upstreams. A proxied request no upstream answered is not counted here; its `502`, `503` or `504` is r7's, in `r7_route_requests_total`. |
| `r7_route_active_requests` | gauge | `route` | Requests in progress. |
| `r7_route_active_websockets` | gauge | `route` | Open WebSocket tunnels. |
| `r7_route_journal_plain_bytes_total` | counter | `route` | Bytes journaled, before compression. A compressed batch mixes routes, so what each route takes on disk is not known; `r7_journal_bytes_total` counts that per shard. |
| `r7_route_request_duration_seconds` | histogram | `route` | Time from request to response. Bucket bounds are powers of two from 256µs to about 16.8s. |
| `r7_component_health` | gauge | `route`, `component`, `position` | A filter's or upstream's status: `0` OK, `1` WARN, `2` ERROR. |
| `r7_component_value` | gauge | `route`, `component`, `position`, `name` | A number a filter or upstream reports, such as a circuit breaker's `rejected_requests`. |
| `r7_extension_blocked_total` | counter | `extension`, `stage` | Once there is one: calls into an extension that held their worker thread 10 ms or longer (see [Never block a worker](extensibility.md#never-block-a-worker)). |
| `r7_process_resident_bytes` | gauge | | The process's resident memory. |
| `r7_process_open_fds`, `r7_process_max_fds` | gauge | | Open file descriptors, and the limit. |

**The `route_*` metrics need the `SimpleMetrics` filter** on the route. The counts are saved in `work_dir` and carry on after a restart, except for the duration histogram.

**Labels.** `component` is the filter's name, or `upstream`. `position` is the filter's place in the route's pipeline, root filters first, and `0` for the upstream. That keeps two filters of the same kind apart. A root filter is one instance for all routes, so it is reported once, without a `route` label. A group's filter is reported once, with the group's id as `route`.

### HTTP Options (`http`)

The HTTP protocol towards the clients.

| Parameter | Type | Description |
| --- | --- | --- |
| `enable_http2` | Boolean | Must be `false`, the default: r7 speaks HTTP/1.1 to clients and upstreams, and `true` is refused at startup. A TLS-terminating proxy in front of r7 can speak HTTP/2 to clients. |
| `request_parse_timeout` | Duration | The timeout (e.g., `2s`) for parsing an incoming HTTP request. At most `24d` (2147483647 ms). |

### Limits Configuration (`limits`)

What r7 accepts from a client:

* **Too many or too large headers** are refused before any filter runs, with `431`, or `414` when the request line alone is too long.
* **A body over `max_entity_size`** is refused with `413` when its `Content-Length` says so. A chunked body is stopped when it passes the limit.
* **A chunked body that is cut short** never reaches the upstream as a complete request, whether it was this limit, a client that disconnected or a malformed chunk. The upstream connection is closed instead.

| Parameter | Type | Description |
| --- | --- | --- |
| `max_header_size` | Size | The maximum size of the request line and all request headers combined (e.g., `8KB`), not of each header separately. At most 62500 bytes, the longest input configured regular expressions are budgeted for. |
| `max_header_count` | Integer | The maximum number of HTTP headers allowed per request. |
| `max_entity_size` | Size | The maximum allowed request payload/entity size (e.g., `2MB`). |
| `trusted_proxies` | List of Strings | CIDR ranges (e.g., `["10.0.0.0/8"]`) of reverse proxies allowed to set `X-Forwarded-For`/`X-Real-IP`. Empty by default: the socket peer address is always used, so a direct client cannot spoof its own address. When `X-Forwarded-For` is a multi-hop chain, it is walked from right to left, trusting only the hops that are themselves in `trusted_proxies`; the resolved address is the first (rightmost-to-leftmost) entry that isn't. This stops a client from spoofing the header by prepending a forged entry before the value a trusted proxy appended. If that entry is not an IP address (`unknown`, or an address with a port), or the proxy sends no `X-Forwarded-For` and an `X-Real-IP` that is not one address, the client's address is unknown: no `RemoteAddr` matches it, unknown clients share one rate limit, and the log says which proxy sent it. |

#### Invalid `Host`

A request needs exactly one `Host`, and its value must be a host name or address with an optional port, or empty. Anything else, such as user info (`user@example.com`), a path, a space or characters outside ASCII, is answered `400` before it is routed or journaled. The same goes for the host in an absolute request target (`GET http://example.com/ HTTP/1.1`), which cannot be empty.

#### Headers forwarded to the upstream

Some headers must not reach the upstream the way the client wrote them, and r7 removes them. Filters and the journal still see what the client sent.

* **Hop-by-hop headers** (RFC 9110 §7.6.1): `Connection`, `Keep-Alive`, `Proxy-Connection`, `Proxy-Authorization`, `Upgrade`, `TE` (`TE: trailers` too, since the relay does not pass response trailers on), and every header named in `Connection`. A WebSocket upgrade keeps `Upgrade: websocket` and is sent with `Connection: Upgrade`: one whose own `Connection` lists `Upgrade`, and without a body. `Host`, `Content-Length` and `Transfer-Encoding` are never removed because a client named them in `Connection`.
* **Forwarding and identity claims**: `Forwarded`, `X-Real-IP`, `X-Client-IP`, `True-Client-IP`, `X-Cluster-Client-IP`, every `X-Forwarded-*`, and the path overrides `X-Original-URL` and `X-Rewrite-URL`, whoever the peer is. From a peer in `trusted_proxies`, `X-Forwarded-For` and `X-Forwarded-Proto` stay, in that exact spelling: a CDN or tunnel appends to the first and a TLS-terminating proxy sets the second, but either passes the end client's other forwarding headers through untouched. Names match on their letters, not their separators: `X_Original_URL`, `X_Forwarded_For` and other underscore or mixed spellings are stripped too, since CGI-derived backends (classic CGI, FastCGI, and frameworks that read headers out of a CGI-style environment) fold every `-` in a header name to `_` before their application code sees it.

r7 then sets `X-Forwarded-For`, `-Proto`, `-Host`, `-Port` and `-Server` itself, so your upstreams can trust them. From a trusted proxy, it adds the proxy's address to the `X-Forwarded-For` it got and keeps the `X-Forwarded-Proto`. The rest always describe the request as r7 received it.

r7 sends the target's own `Host` (its host, and its port when the target URL names one), or the client's with [`preserve_host`](#4-upstream-configuration).

### Proxy Client (`proxy`)

The client that talks to your upstreams. It speaks HTTP/1.1 and keeps a pool of connections per target.

| Parameter | Type | Description |
| --- | --- | --- |
| `max_connections_per_target` | Integer | Requests in flight to one upstream target, each on a connection of its own. Defaults to `4096`. |
| `max_queue_size` | Integer | Requests that may wait for one of those to finish; past it a request is answered `503`. Defaults to `1000`. |
| `max_request_time` | Duration | The longest a proxied exchange may take to get the upstream's response head, waiting for a connection and sending the request body included, before it is answered `504`. The response body is not bounded by it: it is relayed for as long as it keeps arriving, each wait bounded by the upstream's `read` timeout. Defaults to `60s`; at most `24d` (2147483647 ms). |
| `ttl` | Duration | How long an idle pooled connection is kept (e.g., `30s`): below the upstream's own keep-alive timeout, since a request that fails on a connection the upstream already closed is retried only when it is idempotent. At most `24d` (2147483647 ms). |

* **Bad framing from an upstream is answered with `502`**, and the connection is not reused. That is conflicting `Content-Length`s, folded headers, malformed chunks, and transfer codings other than `chunked`.
* **A target that refuses the connection** is skipped, and the next one is tried.
* **`https` targets are verified**, host name included, against the Mozilla root certificates that are built into r7. Set `SSL_CERT_FILE` or `SSL_CERT_DIR` to use your own instead.
* **WebSocket.** When the upstream accepts the handshake (`101`), r7 carries bytes both ways until either side closes. See `idle_timeout` above.

### Storage & Journaling (`storage`)

Where and how the journals are written.

| Parameter | Type | Description |
| --- | --- | --- |
| `work_dir` | String | The directory path where the journal files are stored. Defaults to `journals` (relative to the working directory), or to the `R7_JOURNAL_DIR` environment variable when set; the container images set it to `/journals`. Created with mode `0750`, and journal segments with `0640` (owner read-write, group read): a sidecar tailer running as another user needs to share the gateway's group. The umask can only narrow these; an existing directory or file keeps its mode. One gateway to a directory: it holds a lock on `gateway.lock` in it, and a second one refuses to start. A file system without locks (some network ones) cannot tell: the gateway logs an error and starts, and keeping others out is up to you. |
| `shard_size` | Size | The target size limit for a single journal shard (e.g., `200MB`). Must be a whole number of 32KB journal blocks, from 64KB to just under 2GB; any whole number of megabytes qualifies. |
| `shard_count` | Integer | The number of shards (files) to split the journal across. Defaults to one per CPU, rounded down to a power of two, from `2` to `16`; must be a power of two. See [Performance tuning](performance_tuning.md#journal-storage-shard_count-pre_fault-and-where-segments-live). |
| `pre_fault` | Boolean | Allocate the disk blocks of each segment when it is created, so a full disk shows then and not halfway through. Defaults to `false`. See [Performance tuning](performance_tuning.md#journal-storage-shard_count-pre_fault-and-where-segments-live). |
| `compression` | String | `zstd` (the default) or `none`. See [Performance tuning](performance_tuning.md#journal-compression-compression-and-compression_level). |
| `compression_level` | Integer | zstd level, `1` to `19`. Defaults to `1`. Ignored when `compression` is `none`. |
| `retention` | Object | When the gateway deletes journal segments. Unless set, it deletes none. See [Retention](journaling.md#4-retention). |
| `journal_security` | Object | Which header and query parameter values are journaled in plain text, and the fingerprint key. See below. |

#### Journal Redaction (`storage.journal_security`)

Which header and query values the journal keeps in plain text. Everything else is stored as a fingerprint. What that is, and how the key is used, is in
[Journaling: redacted header and query parameter values](journaling.md#redacted-header-and-query-parameter-values).

| Parameter | Type | Description |
| --- | --- | --- |
| `additional_safe_request_headers` | List of Strings | Request header names to add on top of the built-in safe list, so their values are journaled in plain text. |
| `additional_safe_response_headers` | List of Strings | Response header names to add on top of the built-in safe list. |
| `safe_request_headers` | List of Strings | If non-empty, replaces the built-in request safe list entirely: the effective list is exactly this one. |
| `safe_response_headers` | List of Strings | If non-empty, replaces the built-in response safe list entirely. |
| `safe_query_parameters` | List of Strings | Query parameter names whose values are journaled in plain text. Empty by default. Write names decoded; a name containing a percent-escape is refused at startup. |
| `safe_query_parameters_case_sensitive` | Boolean | Match `safe_query_parameters` exactly, case included. Defaults to `false`: `page` on the list also covers `Page` and `PAGE`. |
| `fingerprint_key` | String | **Required**, at least 32 characters. The secret key behind every fingerprint. Defaults to the `R7_FINGERPRINT_KEY` environment variable; r7 does not start without one or the other. |

Header names are not case sensitive. You can't take a single header off the built-in list. If you need
exact control, replace the list with `safe_*_headers`. Setting both `additional_safe_*_headers` and
`safe_*_headers` for the same direction is refused, because they contradict each other.

```yaml title="server.yaml"
storage:
  journal_security:
    # Add a couple of names to the built-in defaults. Only ever add headers whose values
    # are not secrets or credentials - anything on this list is journaled in plain text.
    additional_safe_request_headers:
      - x-tenant-id
    additional_safe_response_headers:
      - x-internal-build-id

    # ...or replace the response safe list entirely (mutually exclusive with
    # additional_safe_response_headers above):
    # safe_response_headers:
    #   - content-type
    #   - etag

    # Query parameters journaled in plain text; every other value is fingerprinted.
    safe_query_parameters:
      - page
      - sort
```
