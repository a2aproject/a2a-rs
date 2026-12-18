# The client

The [client quickstart](../quickstart/client.md) connects, sends a message and
streams a response. This page covers what A2A 1.1 adds to the client: the
version it speaks, the fields that carry a task's generation, and the helpers
that wait for a task to change and keep a subscription going. Serving 1.1 needs
the `unstable-1-1` feature on the server, as the [server guide](server.md)
says, and speaking it needs the same feature on the client.

## Turning it on

Everything below is behind the `unstable-1-1` feature of `a2a-client-lf`,
unstable until 1.1 is declared. `a2a-grpc` and `a2a-slimrpc` turn it on with
their own feature of that name, and `a2acli` always has it. Without it the
client speaks 1.0 to every interface, whatever the card declares, and has none
of the methods named below. The 1.1 types in `a2a`, such as
`TaskGenerationMismatch`, are there either way.

## The version

Each interface on an agent card declares a `protocolVersion`.
[`A2AClientFactory`](https://docs.rs/a2a-client-lf/latest/a2a_client/factory/struct.A2AClientFactory.html)
picks the binding as before (the preferred bindings first, then the card's
order) and, for that binding, the newest version it speaks, 1.1 or 1.0. The
client sends that version as `A2A-Version` on every call, over JSON-RPC, REST,
gRPC and SLIM RPC, and
[`A2AClient::version`](https://docs.rs/a2a-client-lf/latest/a2a_client/client/struct.A2AClient.html#method.version)
reports it. A card that lists a binding at 1.1 and 1.0 gets a 1.1 client; a card
with only 1.0 interfaces gets the 1.0 client it always did. A client built with
`A2AClient::new` speaks 1.0 until `with_version` says otherwise.

To refuse a silent fall back to 1.0 (section 3.6.3 of the specification), set a
minimum. The factory skips older interfaces, and fails with
`VersionNotSupportedError` when none is left:

```rust
let factory = A2AClientFactory::builder()
    .minimum_version(A2AVersion::V1_1)
    .build();
let client = factory.create_from_card(&card).await?;
```

`maximum_version` is the other bound, for a caller that signals one version of
its own: the factory skips interfaces above it, and fails the same way when
none is left.

## The fields of 1.1

| Field | On | Does |
| --- | --- | --- |
| `view` | `GetTaskRequest`, `ListTasksRequest` | Asks for the full task or a summary. |
| `task_view` | `SendMessageConfiguration` | The same, for the task a send returns. |
| `current_generation` | `GetTaskRequest` | Holds the read until the task passes that generation. |
| `last_seen_generation` | `SubscribeToTaskRequest` | Names where a resumed stream goes on from. |
| `if_generation_match` | `SendMessageConfiguration` | Refuses the message unless the task is at that generation. |
| `artifact_updates` | `SendMessageRequest` | Artifacts the client writes to the task. |
| `protocol_version` | `TaskPushNotificationConfig` | The version the webhook's notifications use. |

Every one reaches the wire on every binding. A call that goes out as 1.0 leaves
off the five that only hint, since a 1.0 server would reject or ignore them, and
refuses `if_generation_match` and `artifact_updates` with
`UnsupportedOperationError` before anything is sent: dropping either would turn
a guarded write into an unguarded one, or lose the artifacts. The version of
the call decides, so an interceptor that sets `A2A-Version` changes the fields
with it.

## Generation 0 is a 1.0 task

A task whose `generation` is 0 or unset comes from a server that has none, and
so does a stream that sends a 0, or one generation twice in a row. The helpers
below then use no generation: no long-poll, no resume hint. They do the same
for a client that speaks 1.0.

## Waiting for a change

`wait_for_change` returns the task once its generation passes the one you hold,
or the task ends. It asks `GetTask` with `currentGeneration`, and asks again
each time the server returns the task unchanged at its timeout:

```rust
let cancel = CancellationToken::new();
let task = client.get_task(&GetTaskRequest::new(id)).await?;
match client.wait_for_change(id, task.generation, &cancel).await? {
    Some(changed) => println!("now {:?}", changed.status.state),
    None => println!("cancelled"),
}
```

Trigger the token from another task to stop the wait; the call then returns
`Ok(None)`. A server that answers an unchanged task at once is not held on: the
next ask waits as the retry policy says, so the loop does not spin. A read that
fails with an internal error, as a dropped connection does, is asked again after
the same wait. Its error is returned once the retries in a row are used up, and
any other error at once.

The client's own HTTP timeout must be longer than the server's long-poll (30
seconds by default), or every ask ends in a timeout error.

## Resuming a subscription

`subscribe_resuming` is `subscribe_to_task` that goes on after the connection
drops. The first connection is made before it returns, and its error is
returned; SLIM RPC sends the call on the first poll, so there the error is the
stream's first item. After that, each drop is answered with a new `SubscribeToTask` whose
`lastSeenGeneration` is the last generation delivered, and an event already
delivered is skipped. The stream ends after the task's terminal state:

```rust
let mut events = client.subscribe_resuming(id, task.generation).await?;
while let Some(event) = events.next().await {
    println!("{:?}", event?);
}
```

If the task ended while the stream was down, the server refuses the new
subscription, and the stream ends with the task as it is now.

A new subscription opens with a `Task` snapshot, so one can appear in the middle
of the stream after a resume. So can one that stands for a gap: when an update
skips a generation, it was missed or not sent as an event, and the stream reads
the task and delivers it, as the specification asks (section 3.2.7). The update
it covers is not delivered again, and a read that fails leaves the update to be
delivered as it is.

## Retries

`RetryPolicy` sets how many failures in a row a resumed stream or a
`wait_for_change` survives (five by default) and the wait between attempts,
doubling from 200 ms to 5 s. Each wait is cut by up to 20% at random, so
clients that lost the same server do not come back together;
`with_jitter_percent(0)` makes the waits exact. A connection that delivers an
event, or stays open for a second, starts the count again, so a quiet task whose
connection is cut now and then does not use up the retries. Set it with
`A2AClient::with_retry_policy`.

## Dead gRPC connections

A NAT or a firewall can drop a connection without telling either end, and a
stream on it then waits for ever. `GrpcTransport` therefore sends TCP keepalive
probes after 15 seconds of silence, as the JSON-RPC and REST clients do, so the
stream fails in about a minute and `subscribe_resuming` goes on. It sends no
HTTP/2 `PING` by default, because a server may refuse one: Go's gRPC server
answers a client that pings more often than every 5 minutes with `GOAWAY`
(`too_many_pings`). For a proxy that cuts a quiet connection, turn pings on for
a server that allows them, and keep the interval at 5 minutes or more when
unsure:

```rust
let keep_alive = KeepAlive::default()
    .with_ping_interval(Duration::from_secs(300))
    .with_ping_timeout(Duration::from_secs(20));
let transport = GrpcTransport::connect_with(url, keep_alive).await?;
// or: GrpcTransportFactory::new().with_keep_alive(keep_alive)
```

A ping is sent only while a call or stream is open. A channel passed to
`GrpcTransport::from_channel` keeps the settings it was built with.

## Live messaging

`A2AClient::send_live_message` opens an exchange and returns a `LiveSession`.
The session is a `Stream` of the downlink: the task's events, and a
`StreamError` for each later request the agent declined. It ends when the
server ends the call, at a terminal state.

```rust
let first = StreamRequest::new(StreamRequestPayload::Request(request));
let mut session = client.send_live_message(&first).await?;
session.send(StreamRequest::new(StreamRequestPayload::Request(more))).await?;
session.close_uplink(); // half-close: the downlink goes on
while let Some(event) = session.next().await {
    println!("{:?}", event?);
}
```

A later request that names no task goes to the task the first request bound.
On gRPC a first request that the agent declines arrives as one `StreamError`,
and the session then ends. The tenant of the interface the client selected replaces the
tenant of every request. A client that speaks 1.0 is refused with
`UnsupportedOperationError`, and a transport that cannot carry it refuses it
too. A call the server refuses as a whole, such as a `subscribe` to a task that
does not exist, fails `send_live_message` on gRPC and on JSON-RPC and REST.
SLIM RPC has no reply before the first event, so there the session opens and
the failure is the one `Err` it yields before it ends. It needs the
`unstable-1-1` feature.

JSON-RPC and REST have no duplex stream, so the session is made of calls: the
downlink is the response to the call that opens it, and each later request is a
`SendMessage` of its own with `returnImmediately`, sent in order. Every first
request opens the downlink, one that names a task included: its first event is
the task with the request applied. A first request that the server refuses
opens no session, so `send_live_message` fails with the error a unary call
would have, where on gRPC the refusal is a `StreamError`. An accepted later
request is answered by the events it causes. A later request the agent declines
arrives on the downlink as a `StreamError`, as on gRPC, with the code of the
error of the call; a call that fails for what is wrong with it, such as a task
that does not exist, arrives as an `Err`. A later `subscribe`, a request for
another task and one that is not a message are rejected on the session, as they
are on gRPC, with no call. The session reads the downlink whether or not the
caller does, and sends a request only once the downlink has room for the events
it causes, so a caller that sends faster than it reads is slowed down. Once the
downlink has ended, `send` fails, and a request still waiting is not sent.
Interceptors run once, when the session opens: a later request reuses the
params of the opening.

## A refused guard

A message with `if_generation_match` at the wrong generation fails with
`TaskGenerationMismatchError`. `A2AError::generation_mismatch` reads it:

```rust
let error = client.send_message(&guarded).await.unwrap_err();
if let Some(mismatch) = error.generation_mismatch() {
    // Read the task again, and decide whether to resend.
    println!("expected {}, task at {}", mismatch.expected, mismatch.current);
}
```

JSON-RPC, REST and gRPC carry both generations. SLIM RPC carries the error code
alone, so `generation_mismatch` returns `None` there; match
`error_code::TASK_GENERATION_MISMATCH` and read the task.

## API reference

| Type | Crate | Reference |
| --- | --- | --- |
| `A2AClient::wait_for_change`, `subscribe_resuming`, `send_live_message`, `with_version` | `a2a-client-lf` (`unstable-1-1`) | [`a2a_client::client`](https://docs.rs/a2a-client-lf/latest/a2a_client/client/index.html) |
| `A2AClientFactory::builder().minimum_version` | `a2a-client-lf` (`unstable-1-1`) | [`a2a_client::factory`](https://docs.rs/a2a-client-lf/latest/a2a_client/factory/index.html) |
| `LiveSession` | `a2a-client-lf` | [`a2a_client`](https://docs.rs/a2a-client-lf/latest/a2a_client/index.html) |
| `RetryPolicy`, `CancellationToken` | `a2a-client-lf` (`unstable-1-1`) | [`a2a_client`](https://docs.rs/a2a-client-lf/latest/a2a_client/index.html) |
| `TaskGenerationMismatch` | `a2a-lf` | [`a2a::errors`](https://docs.rs/a2a-lf/latest/a2a/errors/index.html) |
| `KeepAlive` | `a2a-grpc` | [`a2a_grpc::client`](https://docs.rs/a2a-grpc/latest/a2a_grpc/client/index.html) |
