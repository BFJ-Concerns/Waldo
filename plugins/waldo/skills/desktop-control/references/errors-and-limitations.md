# Errors and limitations

An error is a `code`, a `message` that gives the cause in a sentence, and
`retryable`. Where the error stands says what ran, and its code says what to
do next. `retryable` true means the cause can pass, not that the same
request is right.

## Where an error stands

- **The call fails with an error and no receipts.** The request was refused
  whole and nothing ran. The one exception is a `backend_failure` whose
  message says the action may have executed: the reply to an Act was lost,
  so observe before deciding what to send.
- **A receipt's `error`.** That action stopped the batch. A `failed` receipt
  means the action was not carried out, and an `indeterminate` one that it
  may have been. The actions before it ran and are not undone, and those
  after it are `not_executed`. The call is marked as an error, and its
  receipts and observation still stand.
- **`completion_error`.** The actions ran, and something after them failed.
  Either the result's observation could not be taken, in which case the
  result has no `observation` and `stop_reason` is `execution_failed` though
  every receipt is `executed`: Observe to see what the batch did. Or
  `verification` could not be measured or was false, which
  `references/outcome-and-frame-evidence.md` covers.

## What a code asks of you

- `invalid_request`: the request asks for something Waldo does not do, and
  the message says what. Sent again unchanged it is refused again. Three
  cases that the shape of a batch brings on: a pointer action after a
  `wait`; a pointer position outside the pixels the cited observation
  shows; and a scroll, a button press or a relative movement where nothing
  places the pointer, neither the cited observation nor a pointer action
  earlier in the batch. Put an absolute pointer movement before it.
- `unsupported_capability`: the desktop, the source or the route cannot do
  what was asked, and a limitation in Query gives the same reason. Sending
  it again cannot help: use another route, or tell the operator. A drag
  from one output to another is refused this way.
- `focus_changed`, `geometry_changed`, `target_lost`: the desktop is no
  longer as the cited observation recorded it. The focused window is
  another one; the observed window or its output moved or changed size; or
  a window, workspace or output the batch names has gone. Observe again and
  plan the batch from that observation, with coordinates taken from it. A
  batch brings these on itself where a pointer, key, text or accessibility
  action follows a window or workspace action.
- `stale_observation`: Waldo does not hold the observation the batch cites,
  or one a `frame_changed` names, for you on that desktop. Observe again.
  Where the Observe answers `unknown_desktop`, the desktop has ended, which
  `SKILL.md` covers.
- `stale_accessibility_target`: an element handle no longer resolves to the
  element it was issued for. Observe with `include_accessibility` true and
  take the element's handle from that observation. From a text action the
  code means something else, which `references/text-entry.md` gives.
- `lease_held`: another connection is driving the desktop, or a lease on it
  is still being released. `SKILL.md` says what to do.
- `cancelled`: as the whole answer to an Act, none of its actions ran. A
  Stop of yours withdrew it before it began, as the message then says, or
  Waldo is shutting down. A batch cut short while it ran returns a result
  instead, with `stop_reason` `cancelled`, which does not say what ended
  it: your own Stop does this, and so does the desktop ending. Its receipts
  say how far it got, so observe before deciding what to send again.
- `wait_failed`: a wait's timeout passed with its predicate still false.
  `references/long-gestures-and-waits.md` says how the wait is repeated.
- `backend_failure`: something Waldo drives the desktop through failed.
  `retryable` says whether the same request can succeed if sent again.

For any other code the message says what happened.

## Limitations

A limitation is a sentence saying why something is unavailable, partial or
not put back. Read the one that applies instead of inferring the cause.

- **`limitation` on a backend under `capabilities` in a Query.** Beside
  `available` false it says why the desktop lacks that backend, and so why
  the actions that need it are refused. Beside `available` true it names a
  limit on a backend that otherwise works.
- **`limitation` on a window's `capture` in a Query.** Why that window
  cannot be observed on its own, which
  `references/observation-sources.md` covers.
- **`accessibility_limitation` on an observation.** What is missing from
  the element list and why, which `references/accessibility-elements.md`
  covers.
- **`cleanup_limitation` on a Stop's result.** The Stop took effect, and
  something could not be put back as it was, such as the clipboard. The
  call is marked as an error for that reason alone: tell the operator what
  it says.
- **`presentation_error` on an Observe or Act result.** The image could not
  be delivered. An Act's receipts stand and its actions ran, so send
  nothing again on that account: Observe for an image.
