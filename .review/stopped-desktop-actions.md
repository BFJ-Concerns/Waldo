---
title: Stopped Desktop Actions
relevance: Changes to desktop actions or their backends that make more than one change to the desktop or check an action's cancellation token, and changes to what cancels a running action, to how Acts queued behind it are withdrawn, or to how a lease's cleanup runs
---
Whether a desktop action that stops partway leaves the desktop in a state
the next request, and the operator, can trust.

Waldo acts on a real desktop, so a half-finished action leaves something a
person can feel: a key or button still held, a clipboard that was replaced
and never put back, a private desktop whose compositor runs with nothing
left to end it.

A running action stops partway when it finds its `ExecutionToken`
cancelled. Anything that ends the action's lease or its desktop cancels
the token: a Stop, a lost connection, a handover of the desktop to
another client, the end of a private desktop, shutdown. Each check of the
token is a point where the action returns early. That the action stopped
is reported, since its result says it was cancelled; what it had already
changed on the desktop is not, unless the code that returns early says
so.

The action keeps running until it returns, so unlike a dropped future it
can deal with its own changes on the way out. The concern is whether every
early return either puts back what it changed or leaves it where the
cleanup at the end of the lease will find it.

## What good looks like

- An action that completes undoes its own temporary changes before it
  returns: a paste puts the operator's clipboard back, a chord releases
  the keys it pressed.
- An action that returns early either undoes what it changed on the way
  out or leaves it recorded for the lease's cleanup to release, and
  reports as indeterminate a change it may have made and did not put
  back.
- By the time an action returns, every change it may have made to the
  desktop is accounted for: undone, or recorded where the lease's cleanup
  reads it. Recording may follow the change, as when a backend emits
  input and, on finding the token cancelled, records exactly what it had
  emitted before returning; what matters is that nothing the action may
  have changed is missing from the record once it has returned.
- A Stop withdraws the Acts queued behind the one it overtakes, answering
  each as cancelled, so none starts after the Stop has returned.
- What an interrupted action leaves behind is put back at the end of its
  lease: held input released, virtual devices torn down, preserved state
  restored, through the one release path that takes the cleanup the
  controller granted for that lease. That path is the backstop for
  interrupted work, not a substitute for an action undoing its own
  changes.
- Cleanup that fails with no client left to tell goes to the service
  log, so state a person must restore by hand is never lost silently.

## What to flag

An action is at risk when it makes more than one change that must agree
(a press and its release, a clipboard replaced and then restored, a
record and the desktop change it describes, the parts of a private
desktop) and a check of its cancellation token, or a call that makes
one, sits between the first of those changes and the last.

For an action at risk, ask what is left if the token is found cancelled
at each such check: whether the early return undoes it or leaves it recorded
for the lease's cleanup, and whether the result reports it. Flag it when you cannot show
both.

The forms it takes:

- An action that returns with a change it may have made neither undone
  nor recorded. A key that may have gone down but is missing from the
  record that the lease's cleanup reads stays down after the lease ends.
- An early return that skips the undo the completed path performs and
  leaves nothing for the lease's cleanup to find, such as a check after
  the clipboard is replaced that returns without putting it back or
  recording what to restore.
- An early return that reports "not executed" after the desktop has
  changed, so the client retries an action that partly landed.
- A private desktop stood up or ended in several steps, where stopping
  between them leaves a compositor, a session bus or a runtime directory
  that nothing owns.
- A new way to cancel a running action, or to end its lease, that does
  not go through the cleanup the controller grants for that lease.
- A change to how requests queue behind a running Act that lets an Act
  queued before a Stop start after the Stop has returned.

The only reliable evidence that an action at risk is safe is a
deterministic test that cancels the token at the check in question, for
instance from a fake backend at a chosen step, and asserts both what the
desktop or the fake backend is left with and what the result reports. An
action at risk with no such test is a finding, and a fix that arrives
without one has not been shown to work.

A remedy you suggest should be one of the shapes under *What good looks
like*.

## Out of scope

- Async work dropped at an `.await` by a `select!`, a `timeout` or an
  aborted task, and the framing of the wire streams.
- Whether an action was grounded on the right observation or sent to the
  right target.
- A wrong result that would occur even if the action always ran to
  completion.

## Severity

State left on the operator's live desktop is the gravest case: a held key
or a replaced clipboard lands in a person's own session, and they may
have to put it right by hand. An action that reports "not executed" after
changing the desktop comes close behind, since the client's retry
repeats the change. The same faults on a private desktop are confined to
it and end with it.

A Stop, a lost connection, a handover and a restart of the controller
are ordinary events for this service, but they leave an action partway
only when they arrive while it runs, at a point after some of its changes
have landed. Weigh a finding by how readily normal use reaches that
point, whether the leftover state can escape the action, and who has to
deal with it.
