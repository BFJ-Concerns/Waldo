---
title: Cancellation and Abandonment Safety
relevance: Changes to code that alters desktop input, clipboard, lease, session, private desktop or wire-stream state across an await or a cancellation check, or that changes how such work is raced, timed out, cancelled, stopped or shut down
---
Whether work that stops partway leaves the desktop, the controller and its
wire streams in a state the next request can trust.

Waldo acts on a real desktop, so a half-finished operation leaves something
a person can feel: a key or button still held, a clipboard that was
replaced and never put back, a lease that nobody holds and that still
refuses the next driver, a private desktop whose compositor runs with
nothing left to end it, a stream whose next frame begins in the middle of
the last.

Work stops partway in two ways here. An async future is dropped at an
`.await` when it loses a `tokio::select!`, when a `timeout` fires against
it or when its task is aborted. A backend call returns early when it finds
its `ExecutionToken` cancelled by a Stop, a lost connection or shutdown.
Neither is reported: the code compiles, nothing panics, and no test fails
unless it was written to force the stop at that point.

`select!`, `timeout` and token checks are used correctly throughout this
codebase, so their presence is not a finding. The concern is what has
already been changed when the work stops, and whether whatever runs next
knows about it.

## What good looks like

- A read or write that is not cancel-safe is not raced. One task owns the
  read half of a stream and hands over whole messages through a channel,
  whose `recv` is safe to race. A reply abandoned partway closes the write
  half, so the peer sees the stream end and never a truncated frame
  followed by another.
- A running Act is a task of its own. Whoever ends its connection quiesces
  it and does not drop it.
- A Stop withdraws the Acts queued behind the one it overtakes, so none
  runs after the Stop has returned.
- A desktop's backends are restored at the end of its lease and nowhere
  else: held input released, virtual devices torn down, preserved state put
  back, through the one release path that takes the cleanup the controller
  granted for that lease.
- Cleanup that fails with no client left to tell goes to the service log,
  so state a person must restore by hand is never lost silently.

## What to flag

An operation is at risk when three things hold together:

1. It changes more than one piece of state that must agree: two changes to
   the desktop, such as a press and its release or a clipboard replaced and
   then restored; a controller record and the desktop state it describes; a
   session and its lease; the parts of a private desktop; the frames of one
   message.
2. An `.await` or a cancellation check sits between the first of those
   changes and the last.
3. It can stop there, because it is a `select!` arm, is wrapped in a
   `timeout`, runs in a task that is aborted, or carries a token that a
   Stop, a lost connection or shutdown cancels.

For an operation at risk, ask what is left if the work stops at each such
point: whether every later request sees state that agrees with itself, and
whether the cleanup that will run knows about everything left behind. Flag
it when you cannot show both.

The forms it takes in this codebase:

- The desktop changed before Waldo recorded the change, with a stopping
  point between the two. A key that goes down before the record that the
  lease's cleanup reads is made stays down when the work stops in between.
- A controller record that outlives or precedes what it describes: a lease
  released while its Act still runs, a lease kept by a connection that has
  gone, a session that names a private desktop which never finished
  starting.
- A private desktop stood up or ended in several steps, where stopping
  between them leaves a compositor, a session bus or a runtime directory
  that nothing owns.
- A frame read or written directly inside a `select!` arm or under a
  `timeout`, where losing the race leaves the stream partway through a
  message.

The only reliable evidence that an operation at risk is safe is a
deterministic test that stops it at the point in question and asserts what
is left. An operation at risk with no such test is a finding, and a fix
that arrives without one has not been shown to work. The service's own
tests show one way to build it: poll the future once so that it is left
pending at the chosen await, signal the shutdown, then assert on what the
peer and the desktop see.

A remedy you suggest should be one of the shapes under *What good looks
like*.

## Out of scope

- Data races and memory safety. The compiler enforces these.
- A wrong result that would occur even if the work always ran to
  completion.
- Whether an action was grounded on the right observation or sent to the
  right target.

## Severity

State left on the operator's live desktop is the gravest case: a held key
or a replaced clipboard lands in a person's own session, and they may have
to put it right by hand. The same fault on a private desktop is confined to
it and ends with it. A desynchronised stream costs one connection.

A Stop, a lost connection and a restart of the controller are ordinary
events for this service, so a path that stops partway is not a rare one.
What decides the weight is whether the leftover state can escape the
operation and who has to deal with it.
