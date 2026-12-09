---
title: Async Cancellation Safety
relevance: Changes to async code that races, times out or aborts work (a `select!`, a `timeout`, a task that is aborted or detached), that reads or writes a wire stream, or that changes controller, lease, session or desktop state across an `.await`
---
Whether async work that is dropped at an `.await` leaves Waldo's streams,
controller records and desktop in a state the next request can trust.

An async future can be dropped at any `.await`: when it loses a
`tokio::select!`, when a `timeout` fires against it, or when its task is
aborted. Nothing after that `.await` runs, including any cleanup the
function meant to do on its way out, and nothing reports it: the code
compiles, nothing panics, and no test fails unless it was written to drop
the future at that point. These constructs are ordinary in an async
service, so their presence is not a finding. The concern is what the
future had already changed when it was dropped, and whether whatever runs
next knows about it.

The state at stake is a frame partly read from or written to a client's
socket, a controller record that no longer matches the work it describes,
a task that runs on with nothing left to wait for it, and a change to the
desktop made by async code that a `timeout` can cut short.

## What good looks like

- One task owns the read half of a stream and hands whole messages over a
  channel, whose `recv` is safe to race.
- A read or write is raced only where losing the race retires the stream:
  the connection is not read again, and a reply abandoned partway closes
  the write half, so the peer sees the stream end and never a truncated
  frame followed by another.
- A running Act is a task of its own. Whoever ends its connection
  quiesces it, cancelling it and waiting for it to finish, and never drops
  or aborts it, so blocking desktop work is not cut off at an arbitrary
  point.
- A controller record and the work it describes change together, with no
  `.await` between them that can be raced.
- A desktop change raced by a `timeout` reports its outcome as
  indeterminate when the timeout wins, since the change may have landed.

## What to flag

An operation is at risk when three things hold together:

1. It changes more than one piece of state that must agree: the frames of
   one message, a controller record and the work it describes, a session
   and its lease, a change to the desktop and the result that reports it.
2. An `.await` sits between the first of those changes and the last.
3. The future can be dropped there: it is a `select!` arm, it is wrapped
   in a `timeout`, or it runs in a task that can be aborted.

For an operation at risk, ask what is left if the future is dropped at
each such point: whether every later request sees state that agrees with
itself, and whether any cleanup that will run knows about everything left
behind. Flag it when you cannot show both.

The forms it takes:

- A stream reused after partial I/O: a frame read or written inside a
  `select!` arm or under a `timeout`, where the code that runs after
  losing the race goes on using the same stream.
- A controller record that outlives or precedes what it describes across
  an `.await`: a lease released while its Act still runs, a lease kept by
  a connection that has gone, a session that names a private desktop that
  never finished starting.
- Desktop work brought within reach of a drop: an Act's task aborted or
  detached instead of quiesced, or a blocking desktop call moved into a
  future that can be raced.
- A desktop change under a `timeout` whose loss is reported as "not
  executed", so the client retries a change that may already have landed.
- Cleanup placed after an `.await` in a future that can be dropped, with
  no guard whose drop runs it.

The only reliable evidence that an operation at risk is safe is a
deterministic test that drops the future at the point in question and
asserts what is left. An operation at risk with no such test is a
finding, and a fix that arrives without one has not been shown to work.
For a stream, poll the future once so that it is left pending at the
chosen `.await`, trigger the stop, then assert on what the peer sees. A
reply cut off partway shows as partial bytes followed by the end of the
stream, never a later frame; a read cut off partway shows as the
connection ending with no reply to the request that was being read.
Such a test proves the stream and says nothing about the desktop; a claim
about desktop state needs a test that asserts on the desktop, or on a
fake backend's record of it.

A remedy you suggest should be one of the shapes under *What good looks
like*.

## Out of scope

- What a desktop action leaves when it finds its cancellation token
  cancelled and returns early. That action runs to its own return and can
  undo its changes on the way out; a dropped future cannot.
- Data races and memory safety. The compiler enforces these.
- A wrong result that would occur even if the work always ran to
  completion.

## Severity

Desktop work brought within reach of a drop is the gravest case: a key
left pressed or a clipboard left replaced lands in the operator's own
session, with no cleanup that knows about it. A controller record that
disagrees with reality comes next: a lease nobody holds still refuses the
next driver, or a desktop is released while work on it still runs. A
desynchronised stream costs the connection it happens on.

A Stop, a lost connection and a restart of the controller are ordinary
events for this service, but most of the paths they take quiesce or join
running work rather than drop it. A future is dropped partway only where
a race or a timeout can win while it is between changes. Weigh a finding
by how readily normal use reaches that point, whether the leftover state
can escape the operation, and who has to deal with it.
