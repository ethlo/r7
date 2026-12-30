# The upstream client

**Status:** current. The settings are in `docs/config.md` ("Upstream") and
`docs/server.md` ("Upstream connections"). The code is `rust/crates/r7-server/src/upstream.rs` and the relay in
`pipeline.rs`.

## Shape

hyper reads and writes HTTP/1.1 on the connection. r7 decides everything around it: which target,
which connection, what the request head says, what of the response head goes on, how long to wait and
when to try again.

A request stays on the thread that accepted it. Each worker has a single-threaded tokio runtime, and
each target has a pool of idle connections per worker, because a connection's own task runs on the
worker that opened it. Nothing crosses threads on the way to an upstream and back.

What a target shares between the workers is its limit: a semaphore with
`max_connections_per_target` slots, and a count of the requests waiting for one.

## One exchange

1. **Target.** Those that are up take requests in turn. With none up, a route with a `fallback`
   uses it, and any other answers `503`.
2. **Slot.** One request is one connection. When all are taken, at most `max_queue_size` requests
   wait; the next one is answered `503`.
3. **Connection.** The most recently used idle one that is younger than `ttl`, else a new one. One
   timer for each pool closes the others as they expire, so a quiet target is not left with sockets
   that the upstream has given up on.
4. **Head.** r7 writes the framing itself. It also writes `Host` and the forwarding headers, and
   drops the client's, with two exceptions: `preserve_host` keeps the client's `Host`, and a peer in
   `trusted_proxies` may have set `X-Forwarded-For` and `X-Forwarded-Proto`. A request that cannot be written as HTTP/1.1 is answered `400`.
5. **Body.** It is relayed as it arrives, counted against the route's limit and journaled on the way.
   It is never collected first.
6. **Response.** The head is checked and cleaned (below), then the body is relayed as it arrives. The
   connection goes back to its pool once the body has all been read. If the client leaves first, it
   is closed.

## Rules it keeps

**The upstream's framing is not trusted.** hyper refuses what is not HTTP. On top of that, r7 answers
`502` to conflicting `Content-Length` values, to any transfer coding but one `chunked`, and to a
control character in a header. A coding r7 would strip without undoing it, such as `gzip`, must not
reach the client as plain bytes. A response head may be 64 KB and 200 lines, whatever the client's
own limit is.

**Hop-by-hop headers stop here**, and so does every header the upstream's `Connection` names.
Trailers are not relayed.

**A body that breaks off stays broken.** If the upstream fails after its head, the client's connection
is closed. A chunked body from the client that ends too early never reaches the upstream as a complete
one. Neither side can take half a body for a whole.

**A request is never done twice.** Two failures are tried again:

- A target that refuses the connection, or does not accept it in time, was never asked. The next one
  is, until each has had its turn.
- A pooled connection may have been closed by the upstream just before the request reached it. It is
  tried once more on a new connection, but only if hyper still has the whole request, or if the
  request has no body and its method is idempotent (RFC 9110 §9.2.2).

A request that no target took is answered `503`: each one refused the connection or did not accept it
in time, or no slot came free. When the time below runs out while it connects or waits
for an answer, that is `504`. Anything else that fails is `502`.

**Waiting is bounded.** `max_request_time` covers the time up to the response head: the slot, the
connection, the retries and the client's body. The `read` timeout covers each silence of the upstream
after the request is sent. It does not run while the client is still sending, or while the client is
slow to read, because neither is the upstream's fault. The response body has no limit in total. A
long download is not an error.

**`https` is verified**, chain and host name, by rustls. The authorities are Mozilla's, built into the
program, or those that `SSL_CERT_FILE` and `SSL_CERT_DIR` name in their place. There is no setting
that turns it off.

**A failure is told once, and to the right side.** The client hears a status and a general text. The
log has the request's id, the target and the cause, at most one line a second for each target.

## WebSocket

A `101` is relayed only to a client that asked for that protocol; otherwise it is a `502`. After it,
r7 copies bytes both ways until either side ends or nothing has moved for `idle_timeout`. The tunnel
keeps both its places while it is open, at the upstream and among the client connections, so tunnels
cannot outgrow the limits. The request timeouts no longer apply.

An upstream that refuses the upgrade answers like any other, but its connection is not reused. It may
still read what follows as the other protocol.

## Health checks

With a `health_check`, each target is asked for its `path` every `interval`. A `200` within two
seconds counts as a success. `rise` successes in a row put a target in, and `fall` failures take it
out and close its idle connections. How ordinary requests fare does not count. A route that should
react to that has the `CircuitBreaker` filter.

## What it does not do

HTTP/2, client certificates, and any balancing but taking turns. See
[`limitations.md`](limitations.md).
