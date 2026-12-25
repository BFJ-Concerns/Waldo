# What an Act's outcome and frame evidence rest on

`SKILL.md` says which condition a batch declares, what each
`application_outcome` means and what a frame state never shows. This file
gives the rest: how the condition is measured, what to do with an outcome
that is not `completed`, what each frame state compared, what the result
of a batch that an action stopped rests on, and how a `frame_changed`
predicate is measured and refused.

## How the declared condition is measured

The predicates in `verification` are measured once, when Waldo has
finished watching the screen after the last action, and not all on the same
evidence. `frame_changed` and the element predicates are measured on the
result's observation. `window_exists` and `focused_window` are measured on
a look at the desktop's windows taken just after that observation, and
`process_exited` on the process itself at that moment. The result's
`verification` array gives what each one measured, in the order you
declared them. A `wait` is measured again and again until its predicate
holds or its timeout passes, and its receipt carries the result as
`predicate_result`.

Declare the predicate that would be false had the step gone wrong.
`window_exists` shows that a window is open, not that its content has
loaded, and `process_exited` that a program ended, not that it saved first.
A `completed` outcome is as strong as that choice, so read the image beside
it.

## A `failed` outcome

`stop_reason` is `verification_failed` and `completion_error` says the same.
The actions were sent all the same and are not undone, and the effect may
only be late: a single measurement shortly after the last action cannot
tell a slow application from a step that did nothing.

So send no action again on this result alone. Read the returned image.
Where it shows the effect still on its way, wait for it in a new batch,
with the same predicate inside a `wait`. Where it shows the step did
nothing, plan the step again from that observation.

## An `inconclusive` outcome from a batch that ran to its end

A batch that declared a condition and whose every action ran is
`inconclusive` where the evidence does not settle the condition either way.
It does not say the task failed, though with `stop_reason`
`verification_failed` or `execution_failed` the tool result is marked as an
error. Which of these applies says what to do:

- **`frame_state` is `changing`.** The screen was still moving when Waldo
  stopped watching, so nothing measured on it is relied on, whether the
  predicates held or not. Observe again, or put the condition in a `wait`.
- **`frames_compared` is 0 after a batch holding an action that can change
  the screen.** Waldo could not tell whether the screen was still moving,
  and the same applies.
- **`verification_agreement` is `contradictory`.** Some predicates held and
  others did not. The `verification` array says which.
- **`stop_reason` is `verification_failed`.** With this outcome it means
  the predicates could not be measured, and `completion_error` says why.
- **`stop_reason` is `execution_failed` though every receipt is
  `executed`.** The result's observation could not be taken, so nothing was
  measured, and `completion_error` says why. Observe.

## What each frame state compared

`completion_evidence.frame_state` describes one source, the one the result's
observation shows: the source of the observation the batch cited or, where
the batch held a `capture` action, the source its last `capture` named.
After a batch holding an action that can change the screen, which is any
pointer, key, text, accessibility, window or workspace action, Waldo
captures that source repeatedly for a bounded time and compares each frame
with the one before it. Waldo starts no capture once that time has passed,
though the last one may end after it. The time is a second, and it does
not pass before one frame has been compared. Once the application's pixels
have changed it lasts as long as four of the slowest captures where that
is longer, and always long enough for two more captures after the first
change, so the change can be seen to hold still however slow capturing
is. `frames_compared` is how many frames it compared so.
It does this after a batch that ran to its end and after one that stopped
with `wait_failed`, and not after one that stopped with any other code
(*A batch that an action stopped*).

- `settled`: the application's pixels changed and then held still.
- `changing`: they were still changing when Waldo stopped sampling, so the
  image shows a change under way. Sampling stops when its time runs out,
  and sooner where a Stop or a capture that failed ends it.
- `cursor_only`: only the pointer's own image changed.
- `unchanged`: no difference between frames was taken for a change: none
  differed from the one it was compared with, or only as a caret or a
  terminal's block cursor does and never shown to be a change.

A text caret's blink is not counted as a change. A field with the focus
blinks its caret for some seconds after its last input, so a difference
between two frames that lies within a strip no wider than a caret and no
taller than a line of large text is not taken for a change at once: it is a blink once its pixels have turned back
the way they came, as a caret's do, and a change where they are still
going one way a second after the first such difference, and at least six
differences have gone so if any two frames since came more than 250 ms
apart, as a fill that
grows, text drawn a sliver at a time or a thin line whose colour keeps
moving are. Until then the frame is not `settled`, and Waldo goes on
starting captures until a second and one capture after the first such
difference, or up to five captures after it where frames come that far apart and go
on differing, to see which it is, and the last of them may end later. A batch that types into a
field is therefore `settled` once the text holds still, and one after
which only the caret blinked is `unchanged`. A terminal's block cursor
that blinks in an empty cell, turning the whole cell from one flat colour
to another, is judged in the same way, but one such cell that changes and
then holds still is a change once a second has passed. Where the first
frame compared does not show the cursor and a later one does, it may have
blinked there or have come there, as it does when a space is typed: the frame is `changing`,
or `unchanged` where `frames_compared` is 0, and the outcome `inconclusive`. Anything else wider
that goes on changing still counts: a spinner, a clock or a block cursor
blinking over a character keeps the frame `changing`, and the outcome
`inconclusive`, unless it holds each look for long enough to be `settled`
between two changes. A thin
element that changes once and then holds still is never shown to be either
and keeps the frame from `settled`; one that pulses in place is taken for a
blink.

`settle_deadline_reached` is true where sampling ended because that time
had passed without a change settling, and false where it ended for any
other reason.

What `unchanged` tells you depends on what was compared:

- **`frames_compared` is 0.** This is the count after a batch holding no
  action that can change the screen, only waits, clipboard actions and
  captures, for which Waldo takes one frame; after a batch that stopped
  with any code but `wait_failed`, for which it also takes one, or none
  where a Stop cut the batch short; and
  in a result whose first capture failed, so that it carries no
  observation. A capture that fails later also leaves the result with
  no observation, but keeps the count and the `frame_state` of the frames
  before it.
- **The result shows the source the batch cited.** The comparison starts
  from the cited observation, so `unchanged` says that at each sample the
  application's pixels in that source were as that observation showed
  them. Three things leave them so: the batch changed nothing visible
  there, its effect has yet to appear, or its effect came and went between
  samples, as a menu that opened and closed again does. `unchanged`
  therefore does not show that nothing happened. Where Waldo no longer
  keeps the cited observation's pixels (*`frame_changed` predicates* says how
  long it does), a caret or a terminal's cursor that has blinked since then
  can count as a change: `settled` then does not show that the batch changed
  anything, so go by the image.
- **A `capture` made the result show another source.** The cited
  observation is no frame of that source, so the comparison starts from the
  first frame taken after the batch. `unchanged` then says only that the
  source held still while Waldo watched it afterwards, and `settled` that
  it was still changing after the batch and has stopped. Neither says what
  the batch changed there: a change finished before that first frame is in
  none of the frames compared. Judge that from the returned image, from a
  non-visual check, or from a `frame_changed` predicate in `verification`
  that names an earlier observation of that same source, where you hold
  one. With observation 52 taken of window 16 and the batch planned from
  observation 55 of the output, that is
  `{"observation_id":55,"actions":[{"type":"pointer_click","position":{"x":3600,"y":250},"button":"primary","count":1},{"type":"capture","source":{"type":"window","window_id":"16"}}],"verification":[{"type":"frame_changed","from":52}]}`.

## A batch that an action stopped

A batch stops at the first action whose receipt is `failed` or
`indeterminate`. What Waldo does next depends on that receipt's code.

- **`wait_failed`**, from a `wait` whose timeout passed or from text refused
  because the input before it was not seen to be handled. The actions before
  it were sent, so Waldo watches the screen as it does after a batch that ran
  to its end, and the frame state reports on them.
- **Any other code.** Waldo does not watch the screen. It takes one frame
  at once and returns it with the receipts, so `frames_compared` is 0,
  `frame_state` is `unchanged` and `settle_deadline_reached` is false
  whatever the screen was doing. Where that frame cannot be taken, the
  result has no observation and `completion_error` says why. Where a Stop
  cut the batch short, Waldo takes no frame, and the result has neither.

That one frame is taken without waiting for anything to finish. The
actions before the one that stopped the batch ran, and that one may have
run too where its receipt is `indeterminate`, so the image can show their
effect complete, part way or not yet begun, and nothing in the frame
evidence says which. Only where the batch stopped at its first action,
with a `failed` receipt, was no action of the batch carried out. Waldo
takes the frame once that refusal has come back, so the image then shows
the desktop just after the action was refused, and the next batch can be
planned from it. Even then Waldo may have sent something. An element or a
field asked to act through accessibility that answered no was asked, and
its receipt is `failed`. A keyboard action refused after Waldo took up a
new keymap was refused with the keys an earlier batch held already let
up, as `references/text-entry.md` says. In every other case Observe again,
and plan the next batch from that observation.

## `frame_changed` predicates

A `frame_changed` predicate makes a comparison of its own, apart from the
one behind `frame_state`. Like that one, it does not count a change in the
pointer's image alone, and it holds only where the application's pixels
differ by more than a caret's strip, so a caret's blink never makes it hold.
Where they differ only in one flat cell, as a block cursor makes them,
Waldo goes on capturing the source for up to a second, and the predicate
does not hold where that cell turns back, unless in a `wait` more has
changed by then.

- **In `verification`** it compares the result's observation with the
  observation its `from` names, which must be one of the source the result
  will show.
- **In a `wait`** Waldo captures the source of the observation its `from`
  names, whichever source that is, until the application's pixels there
  differ from that observation or the timeout passes.

So a batch of waits and captures alone, whose `frame_state` compared
nothing, can still show through either that the screen changed.

A `from` that cannot serve has the batch refused whole before anything
runs, and the error's code says what to change:

- `invalid_request`: a `frame_changed` in `verification` names an
  observation of a source other than the one the result will show, as
  observation 55 would be in the example above. Name an observation of
  that source.
- `stale_observation`: Waldo holds no observation of that number for you on
  the batch's desktop, or holds it without its pixels. It was taken on
  another desktop, or is no longer kept; and Waldo keeps the pixels of only
  the eight newest observations your connection made, whatever other
  sessions observe meanwhile. Observe the
  source on the batch's desktop and name that observation.
