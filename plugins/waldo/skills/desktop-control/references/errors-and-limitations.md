# Errors and limitations

An error is a `code`, a `message` that gives the cause in a sentence, and
`retryable`. Where the error stands says what ran, and its code says what to
do next. `retryable` true means the cause can pass, not that the same
request is right.

## Where an error stands

- **The call fails with an error and no receipts.** The request was refused
  whole and nothing ran, with two exceptions, both after an Act: a
  `backend_failure` whose message says the action may have executed, where
  the reply was lost; and `internal`, where Waldo itself failed while the
  batch ran, perhaps after some of its actions. After either, observe before
  deciding what to send.
- **A receipt's `error`.** That action stopped the batch. A `failed` receipt
  means the action was not carried out, and an `indeterminate` one that it
  may have been. The actions before it ran and are not undone, and those
  after it are `not_executed`. The call is marked as an error, and its
  receipts and observation still stand.
  `references/outcome-and-frame-evidence.md` says how long Waldo watched
  the screen before taking that observation, and when to Observe again
  before planning from it.
- **`completion_error`.** Something after the batch failed: the result's
  observation could not be taken, or `verification` could not be measured
  or was false. It comes after a batch that stopped early as well as after
  one that ran to its end, so the receipts, not this error, say which
  actions ran. Where the observation could not be taken, the result has no
  `observation`, and a batch whose every receipt is `executed` has
  `stop_reason` `execution_failed`: Observe to see what the batch did.
  `references/outcome-and-frame-evidence.md` covers `verification`.
  With the code `unknown_desktop` it says instead that the private desktop
  ended while the batch ran, and how: read
  `references/private-desktop-ended.md`.

## What a code asks of you

- `invalid_request`: the request asks for something Waldo does not do, and
  the message says what. Sent again unchanged it is refused again. Three
  cases that the shape of a batch brings on: a pointer action after a
  `wait`; a pointer position outside the pixels the cited observation
  shows; and a scroll, a button press or a relative movement with no pointer
  action earlier in its batch to place the pointer, which neither an
  observation nor an earlier Act does. Put an absolute pointer movement
  before it.
- `permission_needed`: the request is about the operator's live desktop,
  and no yes of theirs for it stands. Nothing was looked at or done. The
  message says why: the answer to Waldo's question was no, the question was
  closed without an answer, or the app cannot put it, which alone leaves you
  to ask in the conversation. `references/asking-permission.md` says what each
  asks of you. Once a yes stands, send the same request again.
- `unsupported_capability`: the desktop, the source or the route cannot do
  what was asked. Where the cause is the desktop's or a backend's, a
  limitation in Query gives the same reason; where it is the request's own
  input, as a character the active keyboard layout cannot type, no limitation
  does, and the message is the only source. Use another route, or tell the
  operator. Sending it again can help only where `retryable` is true, as when
  a text action's `accessibility` route found no field with focus. A drag from
  one output to another is refused this way. Typed text refused over a key an
  earlier action holds is mended by releasing the key, as
  `references/text-entry.md` sets out.
- `focus_changed`, `geometry_changed`, `target_lost`: the desktop is no
  longer as the cited observation recorded it. The focused window is
  another one; the observed window or its output moved or changed size; or
  a window, workspace or output the batch names has gone. On an
  accessibility action `target_lost` means that the window named in
  `accessibility_window` has closed or left the workspace the output shows,
  and nothing was sent. From an Observe of a single window, `focus_changed`
  and `target_lost` say why it cannot be shown, and
  `references/observation-sources.md` says what to do under *A single
  window*. After an Act, observe again and plan the batch from that
  observation, with coordinates taken from it. Where the focus moved and the
  batch does nothing but act on elements, by any operation but `focus`, name
  their window in `accessibility_window` as you observe, instead of focusing
  it again. `SKILL.md` says how a batch brings these on itself.
- `stale_observation`: Waldo does not hold an observation the request
  names for you on that desktop. From an Act, it is the one the batch cites,
  which may never have reached you, as when its Observe was cancelled, or
  one a `frame_changed` names, which also needs to be recent enough to
  keep its pixels (`references/outcome-and-frame-evidence.md`): Observe
  again. From an Observe, it is the
  one `continue_from` names, and the same Observe is refused again: send it
  without `continue_from`, or naming an observation Waldo still keeps.
  Where the Observe answers `unknown_desktop`, `SKILL.md` says what that
  means under *Naming the desktop*.
- `stale_accessibility_target`: an element handle no longer resolves to the
  element it was issued for, or the batch cites an observation that does not
  ground an action on that element's window. Take a fresh handle, as
  `references/accessibility-elements.md` says under *Which handles an action
  takes*. From a `select` the code can also mean that the list has changed
  (*Choosing an option* there), and from a text action it means something else,
  which `references/text-entry.md` gives.
- `lease_held`: another connection is driving the desktop, a lease on it is
  still being released, or another connection's batch is still running
  there; your own batch still running on any desktop is refused the same
  way. An Act sent just after your own Stop can meet it. Wait, and Query
  again, whose `desktops` names the connection driving; where it stays held,
  hand back to the operator rather than retry in a loop.
- `cancelled`: as the whole answer to an Act, none of its actions ran:
  a Stop of yours withdrew it, as the message then says, Waldo is shutting
  down, or this was a spare copy of the Act. A Stop withdraws every Act sent
  before it that has not begun, one still waiting on the operator's
  permission included, so do not send that Act again as a retry. A yes they
  give after that Stop is not kept, and the message says so if one came. Where
  the Act is still wanted, plan it from a new observation: the operator is
  asked again if no yes stands by then. A spare copy is one your app sent with an answer
  of the operator's that Waldo had already taken or no longer waited for, as
  after a restart. The message then says that an earlier copy may have run.
  Go by that copy's result or, without one, Observe before you decide whether
  anything is still to be sent. A batch cut short while it ran returns a
  result instead, with `stop_reason` `cancelled`: your own Stop does this, and
  so does the desktop ending, which a `completion_error` with the code
  `unknown_desktop` then says. *A batch
  cut short while it ran* says what its receipts then show.
- `wait_failed`: from a `wait`, `references/long-gestures-and-waits.md` says
  what it means and how the wait is repeated. From a text action, the window
  did not show that it had handled the input before the text, and none of
  the text was entered: `references/text-entry.md` says what to do under
  *Text after other input in its batch*.
- `verification_failed` in a receipt: Waldo asked something of the
  application through accessibility and did not then see it done. Mostly
  the application had accepted the request, as with an element given focus
  that does not report itself focused, or a field set to text it does not
  show. From a text action's `accessibility` route the code also comes
  where the field did not answer the entry within a second, or answered
  it with an error, and so may not have taken it. The receipt is
  `indeterminate`: look at the element before sending anything again. In a
  `completion_error`
  the same code means something else, that the batch's `verification`
  predicates were false, which `references/outcome-and-frame-evidence.md`
  covers.
- `backend_failure`: something Waldo drives the desktop through failed.
  `retryable` says whether what failed can succeed if sent again. Where any
  action of an Act ran or may have run, do not send the whole Act again,
  which would repeat it: observe, and send only what is still to do.

For any other code the message says what happened.

## A batch cut short while it ran

The result's `stop_reason` is `cancelled` wherever the batch was cut short,
and each receipt says what became of its own action:

- **An action that had finished** keeps the receipt it earned, `executed`
  among them, except that keyboard and pointer input is `indeterminate` with
  `unknown_desktop` where the desktop ended. A Stop that arrives after the last action, while Waldo
  watches the screen or takes the result's observation, changes no
  receipt: every one can be `executed`, and a final `wait` whose timeout
  had passed stays `failed` with `wait_failed`. The result may then have
  no `observation`.
- **An action the Stop caught before Waldo sent anything** is `failed` with
  the code `cancelled`.
- **An action the Stop caught after something was sent** is
  `indeterminate`, with the code `cancelled` in all but three cases. A
  paste refused for another reason once its text was on offer keeps that
  refusal's code, and is `indeterminate` because the Stop kept the
  clipboard from being put back, though no chord was sent:
  `references/clipboard-paste.md` covers it. A `set_text` stopped just as
  a read of the field was answered has `verification_failed`, as
  `references/text-entry.md` says. And text already sent by the
  `accessibility` route is not interrupted, as *An application that has
  stopped answering* says.
- **The actions after it** are `not_executed`. A Stop that arrives between
  two actions leaves the rest `not_executed` and no receipt `failed` or
  `indeterminate`.

A batch cut short among its actions returns no `observation`, so Observe
before deciding what to send again.

## An Act the operator interrupted

When the operator interrupts you while an Act runs, your app cancels the
call, and a cancelled call is never answered. Waldo stops the batch as a Stop
would and releases every desktop you were driving, the live one included. So
there is nothing left for you to stop, and nothing you still hold: if you
speak to the operator before your next call, say that the work was stopped and
the desktop let go, and that some of the input may have gone in.

The next result from any Waldo tool carries `cancelled_acts`, once. Read it
before you go on. It has an entry for each Act cancelled while it ran:

- **`message`** says whether Waldo stopped the Act and let the desktops go.
  Where it could not confirm that, tell the operator so.
- **`receipts`** say how far the batch got, and read as *A batch cut short
  while it ran* gives them, except that they leave out whatever a
  `clipboard_read` learned, since the operator may have interrupted you to
  take their yes back. An `executed` read has no `output` here, and a failed
  one keeps its error's code but does not say what the clipboard offered.
  Neither is a fault of Waldo's. Where the task still needs the contents, read
  the clipboard again, on the live desktop only while a yes for it stands.
- **`error`**, in place of receipts, is what the Act was refused with, and
  *Where an error stands* says whether anything ran.
- **`completion_error`** reads as on an Act's own result (*Where an error
  stands*). Its code `unknown_desktop` is where you learn that the private
  desktop ended while the Act ran.
- **`previous_lease_limitation`** reads as on an Act's own result
  (*Limitations*).
- **`cleanup_limitation`** is something Waldo could not put back: tell the
  operator what it says.

An Act cancelled while it still waited its turn ran nothing and has no entry.

`cancelled_stops`, on the next result in the same way, is for a Stop whose
call was cancelled. The Stop took effect all the same, unless the entry's
`message` says that Waldo could not confirm it, and `cleanup_limitation` says
what was not put back: tell the operator.

Then Observe, and plan from what the desktop shows now: the operator may have
changed it since. Input that may have gone in is not sent again on a guess.
The next Act takes the desktop again by itself.

An interruption that comes while neither an Act nor a Stop is running releases
nothing. If you
were driving a desktop then, you still are: Stop to hand it back.

## An application that has stopped answering

Waldo gives an application 2000 ms to answer each call on the
accessibility bus. One that does not, as a program that has hung does not,
is reported in the words "the application did not answer its accessibility
bus within 2000 ms", after the name of the call that went unanswered. The error is a
`backend_failure` marked retryable, and where the words stand says whether
anything reached the application:

- **In an observation's `accessibility_limitation`.** The window's
  elements were not read: `accessibility_available` is false and the list
  is empty. The image and the geometry beside them stand.
- **In a `failed` receipt of an accessibility action**, or of a `wait` on
  an element predicate. A read Waldo makes before it asks the element to
  act went unanswered, so the application was asked to do nothing.
- **In an `indeterminate` receipt of an accessibility action.** The
  request to act was sent, and no answer to it, or to a read after it,
  came back. An application that answers again may still carry it out.
- **In the receipt of a text action.** Text after other input in its batch
  is refused by every route, having entered nothing, since nothing shows
  where that input led. With no input before it, `automatic` and
  `clipboard_paste` look for the field through accessibility, and the
  search ends at the first call that goes unanswered. `automatic` then
  types with the virtual keyboard, its receipt naming that route, and `executed` means
  the keys were sent. Where the keyboard refuses before it sends anything,
  as for a character the layout cannot type, `automatic` pastes instead,
  except after the three codes `references/text-entry.md` names under
  *A receipt that is not `executed`*. A paste then has no
  field to read back, so one that sends its chord is `indeterminate`. The
  `accessibility` route, named in the action, is `failed` with
  `unsupported_capability`, having entered nothing.

Pointer, keyboard and window actions do not depend on the accessibility bus, so
Waldo still sends them, and an `executed` receipt still shows no more than
that. An application that is not answering may not be handling input
either, and may handle everything it was sent once it answers again. So
do not send input again because the frame did not change. Observe with
`include_accessibility` true to see whether it answers yet, and send an
action again only once it does and the frame shows the earlier one did not
arrive.

A Stop does not wait for the application. Waldo gives up the unanswered
call of an accessibility action, an element predicate or a search for the
focused field within a moment, and the Stop then returns and releases the
lease. The batch's receipts are as *A batch cut short while it ran* gives
them: the interrupted action is `failed` where the request to act had not
been sent and `indeterminate` where it had, with the code `cancelled`.

One entry is not given up. Text that a text action's `accessibility` route has
already sent to the field is waited for without a look at the Stop: up to a
second for the field to take it, and up to another for the field to show it.
The Stop returns after that, and the action's receipt is the one the entry
earned: `executed` where the field showed the text, `failed` with
`unsupported_capability` where the field refused it and was left as it was,
and otherwise `indeterminate` with `verification_failed`.

Waldo does not end an application that has stopped answering, and a window
`close` only asks it to close. One you launched is yours to shut down by
the process identifier you kept. One you did not launch stays the
operator's: tell them it has stopped answering and what you had sent it.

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
  it says. After a Stop that interrupted a paste,
  `references/clipboard-paste.md` says what Waldo did with the clipboard
  and what the limitation leaves unconfirmed.
- **`previous_lease_limitation` on an Act's result.** An earlier driving lease
  on this desktop, another agent's or one of your own, lapsed
  (`references/action-shapes.md`, *When the driving lease ends*), lost its
  connection or was stopped by a client that had gone before the answer, and
  Waldo could not undo everything it had left. This batch did not fail for it:
  its receipts and outcome stand, so send nothing again on that account. Tell
  the operator what it says. Waldo says it once, and has otherwise only
  written it to its service log.
  - Where it names a key or pointer button that may still be held, that
    may have changed what this batch did, as a held `ctrl` turns typing
    into shortcuts and a held button turns a movement into a drag. Read
    the image with that in mind before you plan the next batch.
  - Where it names a clipboard that was not put back, Waldo has discarded
    the copy it had saved, so you cannot restore it, and what the clipboard
    holds now may not be what the operator last copied. You can write to
    the clipboard and preserve it as usual.
- **`presentation_error` on an Observe or Act result.** The image could not
  be delivered. It comes on an Act that stopped early as well as on one
  that ran to its end. Its receipts stand and say which actions ran, so
  send nothing again on that account: Observe for an image.
- **`limitation` on a `permission` result, or `permission_limitation` on
  another.** An answer of the operator's could not be kept, taken back or
  read. A request whose result has `permission_limitation` was let through,
  on a yes that holds as `once`. `references/asking-permission.md` says what holds in
  the other cases.
