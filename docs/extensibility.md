# Custom Filters and Predicates

A predicate or filter of your own is a Java class, a config record and one line in a
`META-INF/services` file. Drop the jar on the gateway's classpath and its name works in
`routes.yaml` like a built-in one, with the same validation at startup.

## How a request runs

In the gateway (the container images and the jar, on Helidon Níma), each request runs start to
finish on one virtual thread, the upstream call included. There is no reactive chain, no
callback to register and no handoff to a worker pool. A filter is ordinary blocking code: it can
call a database, a cache or another service directly and return when it is done, and a stack
trace points at the line that failed. Embedded in a servlet container (`r7-servlet`), a request
runs the same way on the container's request thread instead, so give the container virtual
threads or size its pool for your upstream and filter latency.

A filter implements the interface of the stage it works in, and each stage hands it only what
may change at that point:

| Stage | Interface | Can read | Can change |
| --- | --- | --- | --- |
| Client request | `ClientRequestGatewayFilter` | the request as the client sent it | nothing on the request; it can answer the client itself (`shortCircuit`) or cap the body size (`limitRequestBody`) |
| Upstream request | `UpstreamRequestGatewayFilter` | the client's request | the request r7 sends upstream: path, query, headers, cookies, method; or answer the client itself |
| Client response | `ClientResponseGatewayFilter` | the client's request, the upstream request and response | the status and headers the client gets |
| Completed | `CompletedGatewayFilter` | the whole exchange, once the response has been sent | nothing that was sent |

The read-only views are separate types (`GatewayRequest`, `GatewayResponse`) from the writable
ones (`MutableGatewayRequest`, `MutableGatewayResponse`), so the compiler enforces the table: no
filter can change the request as the client sent it, and the journal's record of it is what
arrived. Bodies are streamed through and are not changed by filters. A value one filter hands
to a later one, such as an authenticated user, goes in a typed attachment
(`setAttachment` with a `StateKey`); the exchange's attributes are for telemetry and the journal,
and can appear in its output.

One class can implement several of these interfaces when it acts in more than one stage, as the
built-in `RateLimiter` and `CircuitBreaker` do. When each stage runs, and in which order root,
group and route filters run in it, is in [Execution Semantics](config.md#3-execution-semantics).

A filter that needs to know the request is being retried on a fallback route implements
`FallbackAwareGatewayFilter`; `onFallback` is called on the request-phase filters the fallback
inherits (the root's, the first route's group's and its own), before the fallback's own filters run. A `CompletedGatewayFilter`
can read `CompletedGatewayExchange.upstreamOutcome()`: `NOT_ASKED`, `ANSWERED`, `NO_RESPONSE`,
`BODY_FAILED` or `CLIENT_ABORTED`, with the time to the response head. That is what `CircuitBreaker` judges by.

## 1. Implementing a Custom Predicate

A Predicate evaluates an incoming `GatewayRequest` and returns a boolean indicating whether the route should match.

To create a custom predicate, you must implement the `GatewayPredicateFactory` interface. This factory handles configuration validation and instantiates the actual `GatewayPredicate`.

Here is an example of a simple custom predicate that checks if a specific HTTP header is present:

```java
package com.example.r7.predicates;

import com.ethlo.r7.api.GatewayPredicate;
import com.ethlo.r7.api.GatewayRequest;
import com.ethlo.r7.api.ShortInfo;
import com.ethlo.r7.spi.GatewayPredicateFactory;
import com.ethlo.r7.util.ValidatorUtils;
import com.ethlo.r7.validation.ValidatableConfig;
import com.ethlo.r7.validation.ValidationResult;

public final class HasHeaderFactory implements GatewayPredicateFactory<HasHeaderFactory.Config> {
    
    private static final String PREDICATE_NAME = "HasHeader";

    @Override
    public String name() {
        return PREDICATE_NAME;
    }

    @Override
    public Class<Config> configClass() {
        return Config.class;
    }

    @Override
    public GatewayPredicate create(final Config config) {
        return new GP(config);
    }

    // 1. Define the Configuration Record
    public record Config(String headerName) implements ValidatableConfig {
        @Override
        public void validate(final ValidationResult result) {
            new ValidatorUtils(result).required("header_name", this.headerName());
        }
    }

    // 2. Define the execution logic
    private static final class GP implements GatewayPredicate, ShortInfo {
        private final String headerName;

        public GP(final Config config) {
            this.headerName = config.headerName();
        }

        @Override
        public boolean test(final GatewayRequest request) {
            final String headerValue = request.headers().getFirst(this.headerName);
            if (headerValue != null) {
                return true;
            }
            return false;
        }

        @Override
        public String name() {
            return PREDICATE_NAME;
        }

        @Override
        public String summary() {
            return PREDICATE_NAME + ": " + this.headerName;
        }
    }
}

```

**YAML Usage:**

<!-- docs-check: skip, the predicate and filter only exist with this page's plugin on the classpath -->
```yaml
match:
  - HasHeader:
      header_name: X-My-Custom-Header

```

### The predicate contract

r7 may test a predicate more than once per exchange, and when routes share a group, once for all of them. A predicate therefore has no side effects and gives the same answer for the same request every time: no counters, no random draws, no calls out. Sampling is `Sample`'s, a node r7 evaluates over the exchange (see [Sample](config.md#sample)).

A request predicate is always handed the request as the client sent it. A config record with a component named `leg` is refused when the gateway starts, since r7 reserves it for response predicates, as is a predicate named `and`, `or`, `not` or `Sample`.

### Response predicates

A predicate that tests a response implements `GatewayResponsePredicate` (`boolean test(GatewayResponse response)`) and is created by a `GatewayResponsePredicateFactory`, with the same `name`, `configClass` and `create` as a request predicate's factory. Request and response predicates share one namespace: a name registered as both is refused when the gateway starts. A route's `match` refuses a response predicate, since no response exists when a route is chosen: `[routes.x.match[0].HasStatus] HasStatus tests a response, which does not exist yet when a route is chosen; use it in on_response.`

---

## 2. Implementing a Custom Filter

To create a custom filter, implement `GatewayFilterFactory`. The filter it creates implements the interface of each stage it works in, from the table above.

Here is an example of an advanced filter that blocks traffic based on a custom token and short-circuits the connection with a `403 Forbidden` if validation fails:

```java
package com.example.r7.filters;

import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;

import com.ethlo.r7.api.ClientRequestGatewayExchange;
import com.ethlo.r7.api.ClientRequestGatewayFilter;
import com.ethlo.r7.api.ShortInfo;
import com.ethlo.r7.spi.FilterCreationContext;
import com.ethlo.r7.spi.GatewayFilterFactory;
import com.ethlo.r7.util.ShortCircuitGatewayResponse;
import com.ethlo.r7.util.ValidatorUtils;
import com.ethlo.r7.util.constants.HttpStatuses;
import com.ethlo.r7.util.constants.MediaTypes;
import com.ethlo.r7.validation.ValidatableConfig;
import com.ethlo.r7.validation.ValidationResult;

public final class BlockTokenFilterFactory implements GatewayFilterFactory<BlockTokenFilterFactory.Config> {
    
    private static final String FILTER_NAME = "BlockToken";
    private static final byte[] REJECT_PAYLOAD = "Access Denied".getBytes(StandardCharsets.UTF_8);

    @Override
    public String name() {
        return FILTER_NAME;
    }

    @Override
    public Class<Config> configClass() {
        return Config.class;
    }

    @Override
    public ClientRequestGatewayFilter create(final Config config, final FilterCreationContext filterCreationContext) {
        return new GF(config);
    }

    // 1. Configuration
    public record Config(String tokenHeader, String blockedToken) implements ValidatableConfig {
        @Override
        public void validate(final ValidationResult result) {
            new ValidatorUtils(result)
                    .required("token_header", this.tokenHeader())
                    .required("blocked_token", this.blockedToken());
        }
    }

    // 2. Execution Logic
    private static final class GF implements ClientRequestGatewayFilter, ShortInfo {
        private final String tokenHeader;
        private final String blockedToken;

        public GF(final Config config) {
            this.tokenHeader = config.tokenHeader();
            this.blockedToken = config.blockedToken();
        }

        @Override
        public void onClientRequest(final ClientRequestGatewayExchange exchange) {
            final String incomingToken = exchange.clientRequest().headers().getFirst(this.tokenHeader);

            if (incomingToken != null) {
                if (incomingToken.toString().equals(this.blockedToken)) {
                    // Short-circuit the request immediately. Do not route upstream.
                    exchange.shortCircuit(new ShortCircuitGatewayResponse(
                            HttpStatuses.FORBIDDEN,
                            MediaTypes.TEXT_PLAIN_UTF8,
                            ByteBuffer.wrap(REJECT_PAYLOAD)
                    ));
                }
            }
        }

        @Override
        public String name() {
            return FILTER_NAME;
        }

        @Override
        public String summary() {
            return FILTER_NAME + " blocking " + this.blockedToken;
        }
    }
}

```

**YAML Usage:**

<!-- docs-check: skip, the predicate and filter only exist with this page's plugin on the classpath -->
```yaml
filters:
  - BlockToken:
      token_header: X-Security-Token
      blocked_token: "malicious-token-123"

```

### Where a filter may be declared

A filter declared in the root's or a group's `filters` is one instance for every route beneath it. When that is wrong for your filter, because its state belongs to one upstream as a `CircuitBreaker`'s does, override `levels()` on the factory:

```java
@Override
public Set<DeclarationLevel> levels() {
    return Set.of(DeclarationLevel.ROUTE);
}
```

The routes then refuse to load with it anywhere else (`[filters[0]] BlockToken can be declared on a route only, not on the root.`). Left out, a filter may be declared on every level.

### Reporting a filter's status

A filter that keeps state an operator should see, such as a breaker that trips or a quota that runs out, can implement `StatusReporting`. Its status then shows on the dashboard, in the management JSON and as the `r7_component_health` and `r7_component_value` metrics (see [Management Configuration](config.md#management-configuration-management)).

```java
import java.util.Map;
import java.util.concurrent.atomic.LongAdder;

import com.ethlo.r7.api.ComponentStatus;
import com.ethlo.r7.api.StatusReporting;

private static final class QuotaFilter implements ClientRequestGatewayFilter, ShortInfo, StatusReporting
{
    private final LongAdder refused = new LongAdder();
    private volatile boolean exhausted;

    // onClientRequest, name() and summary() as above

    @Override
    public ComponentStatus status()
    {
        return new ComponentStatus(
                exhausted ? ComponentStatus.Health.ERROR : ComponentStatus.Health.OK,
                exhausted ? "Quota used up until midnight" : null,
                Map.of("refused_requests", refused.sum()));
    }
}
```

`status()` is called every 2 seconds from the management snapshot, never on a request, and must not block: read the state the filter already keeps. Health is `OK`, `WARN` or `ERROR`; the detail is a short line for the dashboard, never a metric. Value names are lower-case `snake_case`, and each becomes a series, so a name must never carry data such as a client address. A `status()` that throws is reported as `ERROR` with the exception as its detail.

---

## 3. Registering the Extensions (ServiceLoader SPI)

For the r7 engine to discover your custom implementations, you must declare them in the `META-INF/services` directory of your compiled JAR file. The filename must exactly match the fully qualified name of the SPI interface, and the content must be the fully qualified name of your implementation class.

**File 1: Predicate Registration**
Create the file: `src/main/resources/META-INF/services/com.ethlo.r7.spi.GatewayPredicateFactory`

**Content:**

```text
com.example.r7.predicates.HasHeaderFactory

```

A response predicate's factory is listed in `META-INF/services/com.ethlo.r7.spi.GatewayResponsePredicateFactory` instead.

**File 2: Filter Registration**
Create the file: `src/main/resources/META-INF/services/com.ethlo.r7.spi.GatewayFilterFactory`

**Content:**

```text
com.example.r7.filters.BlockTokenFilterFactory

```

---

## 4. Packaging and Deployment

Once your code is written and registered via the SPI files, compile it into a standard Java JAR file (e.g., `my-custom-r7-extensions-1.0.jar`).

r7 finds extensions in its plugins directory: `plugins/` in the working directory, or the directory
`R7_PLUGINS_DIR` names. A plugin is a directory in it, holding the plugin's jar and the libraries
the plugin brings. Jars directly in `plugins/` count as one more plugin. A missing directory means
no extensions, and one that exists but cannot be read stops the start.

```text
plugins/
  auth/auth-plugin-1.2.jar            # one directory per plugin
  auth/some-library-4.0.jar           # a library only the auth plugin uses
  geo/geo-plugin-2.0.jar
  my-custom-r7-extensions-1.0.jar     # jars directly in plugins/ share a plugin
```

Each plugin runs in a class loader of its own. Two plugins can carry different versions of the same
library and cannot see each other's classes, and there is no need to build an uber-jar. The loader
is parent-first: the r7 API and the gateway's own libraries are the gateway's, so a plugin cannot
replace them.

A plugin is code the gateway runs with all of its own rights: it sees every request, every
header and the journal. Treat the plugins directory like the gateway's own binaries: owned by
another user than the one the gateway runs as, and read-only to it, as the `:ro` mounts below are.

### Docker Compose Example

The image reads `/app/plugins`, so mounting your jars there is all it takes, and the image's AOT
cache applies as it is.

```yaml title="docker-compose.yaml"
services:
  r7-api:
    image: ghcr.io/ethlo/r7-gateway:1.0.0-beta.2
    container_name: ethlo-r7-gateway
    ports:
      - "9999:8888"
    volumes:
      - ./config:/app/config:ro
      - ./plugins:/app/plugins:ro   # your extension jars
```

With `docker run`, add `-v "$PWD/plugins:/app/plugins:ro"`.

Mount a directory per plugin to take each one from a source of its own, such as an image that holds
only the plugin's jars:

```yaml title="docker-compose.yaml"
    volumes:
      - { type: image, source: ghcr.io/you/auth-plugin:1.2, target: /app/plugins/auth, read_only: true }
      - { type: image, source: ghcr.io/you/geo-plugin:2.0, target: /app/plugins/geo, read_only: true }
```

The gateway will boot, the ServiceLoader will scan the plugins directory, and your custom YAML keys (`HasHeader` and `BlockToken`) will be fully operational alongside the native r7 filters.

---

## 5. The Rust Gateway

The Rust gateway, published as `ghcr.io/ethlo/r7:main`, runs the
same `routes.yaml` and has the same stages, but a program in Rust loads no code at run time. An
extension is a crate, compiled into a gateway of your own; the builder image does that without a
Rust toolchain on your machine.

Start in an empty folder: the builder image writes a plug-in crate with a filter and its tests,
`plugins.toml`, a Dockerfile, a route to try it on, and an `AGENTS.md` with the rules below for you
and your coding agent.

```bash
docker run --rm --user "$(id -u):$(id -g)" -v "$PWD:/plugins" ghcr.io/ethlo/r7-builder:main r7-build new tenant-gate
docker build --target test --output type=cacheonly .    # its tests
docker build -t my-r7 .          # the image
```

Every type and method is in the [reference of the `r7` crate](https://r7.ethlo.com/rust/api/r7/),
built from the source on each change. A filter implements `Filter`, and of its stages those it works in:

| Stage | Method | Can change |
| --- | --- | --- |
| Client request | `async fn on_client_request(&self, &mut ClientRequest)` | nothing on the request; it can answer the client itself (`Err(Answer)`), cap the body size, or say who the client is |
| Upstream request | `async fn on_upstream_request(&self, &mut UpstreamRequest)` | path, query, headers and cookies of the request r7 sends; or answer the client itself |
| Client response | `fn on_client_response(&self, &mut ClientResponse)` | the status and headers the client gets |
| Completed | `fn on_completed(&self, &Completed)` | nothing |

```rust title="src/lib.rs"
use r7::{Answer, ClientRequest, Filter, Gateway};
use serde::Deserialize;

/// What the builder calls: everything this crate adds
pub fn register(gateway: &mut Gateway) {
    gateway.filter::<BlockToken>();
}

pub struct BlockToken(BlockTokenConfig);

#[derive(Deserialize)]
pub struct BlockTokenConfig {
    token_header: String,
    blocked_token: String,
}

impl Filter for BlockToken {
    const NAME: &'static str = "BlockToken";
    type Config = BlockTokenConfig;

    fn new(config: BlockTokenConfig) -> Result<Self, String> {
        if config.blocked_token.is_empty() {
            return Err("blocked_token must not be empty".to_owned());
        }
        Ok(Self(config))
    }

    async fn on_client_request(&self, exchange: &mut ClientRequest<'_>) -> Result<(), Answer> {
        match exchange.request().header(&self.0.token_header) {
            Some(token) if token == self.0.blocked_token => Err(Answer::text(403, "Access Denied")),
            _ => Ok(()),
        }
    }
}
```

The settings are a struct that derives `Deserialize`. A missing setting that is not an `Option`,
one the struct does not have, and an `Err` from `new` refuse the configuration with the line in
the file. Declare the crate's dependency on r7 as `r7 = { git = "https://github.com/ethlo/r7" }`;
the builder uses its own version of r7 for it, whatever the branch or tag.

`register` only names what the crate adds. It runs at every start of the program, `r7 tail` and
`--validate-only` included, so anything that needs a setting or a file belongs in `new`.

`exchange.request().path()` is decoded, without the query, and has passed the
[ambiguous path](config.md#ambiguous-paths) check: a request with a `..` segment, `%2e%2e` or an
encoded slash is refused with 400 before any route or filter sees it. In `on_upstream_request`,
`exchange.path()` is the path r7 will send, percent-encoded, with the changes of the filters before
it, such as `StripPathPrefix`. That stage runs on a route without `targets` too, so a filter that
answers from it serves the rewritten path. An `Answer` to `HEAD` carries the body it would give
`GET`: r7 sends its `Content-Length` and no body.

A condition implements `Predicate`, or `ResponsePredicate` for the journal's `on_response` rules,
and is registered with `gateway.predicate::<HasHeader>()` or `gateway.response_predicate::<…>()`.
A filter that sets a header the upstream trusts, such as the tenant or the user it found, first
calls `exchange.remove_header_in_every_spelling("X-Tenant")`: many backends read `X_Tenant` as
`X-Tenant`, so removing one spelling lets a client send the other. Values go from one stage or filter to the next in `exchange.attachments()`, by their type. A filter
declares where it may be used in `LEVELS` and reports its health in `status()`.

A filter that panics costs that one
request, which is answered with 500 and journaled. A predicate that panics while a route is sought
does the same, under the `unrouted` section with the reason `failed`; in a journal rule it only
keeps that rule from firing.

### Never block a worker

The gateway runs one worker thread per core, and each serves many connections at once. Every stage
and every predicate runs on that thread, so a call that blocks stalls every connection on it, not
only its own request.

These block: `std::fs` and `std::net`, `std::thread::sleep`, a synchronous HTTP or database
client (`reqwest::blocking`, `postgres`), a `std::sync::Mutex` held across slow work, and work
that keeps a core busy, such as hashing a password. Waiting at an `.await` does not block: the
worker serves other connections until the answer is there.

- `await` an async client, and `tokio::fs` for files;
- put what has no async form, and long computations, in `tokio::task::spawn_blocking` and `await` it.

`r7` does not re-export tokio: add `tokio = { version = "1", features = ["rt"] }` (and `"fs"` for
`tokio::fs`) to the crate's dependencies, and the builder compiles it against the gateway's own.

```rust
let matches = tokio::task::spawn_blocking(move || bcrypt::verify(password, &hash).unwrap_or(false))
    .await
    .unwrap_or(false);
```

r7 times each call into an extension, each `poll` of an `async` stage on its own. A call that
holds its thread 10 ms or longer is logged with the extension's name and stage:

```text
2026-12-28T06:40:00.123Z  WARN r7_server::held: BlockToken held thread r7-worker-2 for 48 ms in on_client_request: work that blocks belongs in tokio::task::spawn_blocking
```

After that, the same extension and stage gets at most one line a minute, counting the calls since
and the longest. A call that has held its thread for a second and still does is reported while it
lasts, and again when it ends. Each such call is counted in `r7_extension_blocked_total`, by
`extension` and `stage`. r7's own filters are not timed.

The dashboard lists the names of an extension's settings and never their values, since only its
author knows which are secrets. `summary()` is the line to show there instead.

Log with `r7::tracing::warn!("…")`. `R7_LOG` sets what is logged: `info` unless set, or by crate as
in `info,block_token=debug`.

### Testing a plug-in

`r7::testing` runs the gateway in the test's process, with your filters registered and a
`routes.yaml` given as text, and sends it requests over HTTP. A test sees what a client gets,
through the same checks, filter order and journal as production. Add it under
`[dev-dependencies]`:

```toml title="Cargo.toml"
[dev-dependencies]
r7 = { git = "https://github.com/ethlo/r7", features = ["testing"] }
```

```rust title="tests/block_token.rs"
use r7::testing::TestGateway;

#[test]
fn the_blocked_token_is_refused() {
    let routes = format!(
        "routes:\n  - id: api\n    match:\n      - PathPrefix:\n          prefix: /\n    filters:\n      - BlockToken:\n          token_header: X-Key\n          blocked_token: stolen\n    upstream:\n      targets:\n        - url: {}\n",
        TestGateway::upstream()
    );
    let gateway = TestGateway::new().filter::<my_plugin::BlockToken>().start(&routes).expect("routes.yaml");
    let request = r7::http::Request::get("/").header("Host", "app.example.com").header("X-Key", "stolen").body(Vec::new()).unwrap();
    assert_eq!(gateway.request(request).status(), 403);
}
```

`start` returns what `--validate-only` would print when the routes are refused, so a test can
check an `Err` from `new` with its line. `TestGateway::upstream()` answers with the request head it
got, which shows what `on_upstream_request` changed, and `journal()` stops the gateway and returns
its record as the tailer's JSON lines. A test binary registers one set of filters and predicates,
as the gateway does. Run the tests against the r7 the builder compiles with a `test` stage, as the
example's Dockerfile has it: `docker build --target test --output type=cacheonly .` runs `r7-build test`, which tests each
plug-in that `plugins.toml` lists by `path`. Each joins r7's workspace for its run, so a plug-in
there is one crate, without a `[workspace]` of its own.

### Building the image

List the crates in `plugins.toml`, each as Cargo's `[dependencies]` names one:

```toml title="plugins.toml"
block-token = { path = "block-token" }
geo = { git = "https://github.com/you/r7-geo", tag = "1.2.0" }
```

Beside it, a Dockerfile that builds them into r7 and puts the result in the published
image:

```dockerfile title="Dockerfile"
FROM ghcr.io/ethlo/r7-builder:main AS build
COPY . /plugins
RUN r7-build

FROM ghcr.io/ethlo/r7:main
COPY --from=build /out/r7 /app/r7
```

`docker build -t my-r7 .` makes an image that runs as the published one does, `tail` included, with the names
`BlockToken` and whatever `geo` registers known to `routes.yaml`. Check a `routes.yaml` with it as with the published
image; without a `server.yaml`, r7 needs [`R7_FINGERPRINT_KEY`](config.md#journal-redaction-storagejournal_security)
for that too:

```bash
docker run --rm -v "$PWD/config:/app/config:ro" -e R7_FINGERPRINT_KEY my-r7 --validate-only
```

An error names the file and line, also for a setting your plug-in's `new` refused. Use one version for both images. A
complete example is in
[`rust/crates/example-plugin`](https://github.com/ethlo/r7/tree/main/rust/crates/example-plugin).
