# Action shapes beyond the everyday ones

`SKILL.md` shows the click, absolute pointer movement, scroll, text, chord,
window focus and close, and wait actions. The other variants are here, each
example a literal, valid action. Every variant is a `type` tag with its own
fields: there is no `focus_window` variant, no generic
`pointer` action with a nested operation, no action that launches a program,
and no `target`, `handle`, `condition`, `desktop` or `include_accessibility`
field on an action.

## Pointer

`pointer_move_relative` and `pointer_button` act from where the pointer is,
as `scroll` does, and Waldo takes that only from a pointer action earlier in
the same batch. No observation or earlier Act supplies it, and without it
the batch is refused. So in every batch that uses one of them, first put an
absolute movement to a point over the target.

- relative movement is
  `{"type":"pointer_move_relative","delta":{"x":40,"y":-10}}`;
- holding a button is a pair of
  `{"type":"pointer_button","button":"primary","state":"pressed"}` and
  `{"type":"pointer_button","button":"primary","state":"released"}` around
  the movement between them; a drag in one declared action, which Waldo
  moves steadily from one end to the other, is
  `{"type":"pointer_drag","from":{"x":300,"y":400},"to":{"x":520,"y":400},"button":"primary","duration_ms":400}`;
- a path is
  `{"type":"pointer_path","points":[{"x":300,"y":400},{"x":360,"y":380},{"x":420,"y":400}],"duration_ms":300}`.
  It sends the pointer to its first point at once and to each later point
  after an equal interval, `duration_ms` divided by the number of gaps
  between its points, and does not move it between them. A path given only
  its two ends therefore holds the pointer still for its whole duration and
  then jumps: give it intermediate points, no farther apart than the
  application may see the pointer jump.

## Keyboard

A single key held or released on its own is
`{"type":"key","key":"shift","state":"pressed"}` then
`{"type":"key","key":"shift","state":"released"}`. Key names are those a
chord takes. A key left `pressed` stays down through the actions and batches
that follow, until an action releases it, the driving lease ends (*When the
driving lease ends*) or the keymap changes. A chord sent meanwhile presses and
releases only its other keys. Release the key before a text action:
`references/text-entry.md` says, under *Keys an earlier action holds*, what
text does with a held key, and what a changed keymap does to it.

## Windows and workspaces

- a window is resized with `width` and `height`, in logical pixels, inside
  the operation:
  `{"type":"window","window_id":"20","operation":{"type":"set_size","width":420,"height":380}}`;
- a window moves with
  `{"type":"window","window_id":"20","operation":{"type":"move_to_workspace","workspace_id":2}}`
  or `{"type":"window","window_id":"20","operation":{"type":"move_to_output","output":"DP-2"}}`;
- a workspace action has the same shape as a window action:
  `{"type":"workspace","workspace_id":1,"operation":{"type":"focus"}}` or
  `{"type":"workspace","workspace_id":1,"operation":{"type":"move_to_output","output":"DP-2"}}`.

## Accessibility

An accessibility action names `"element"`, a handle from an observation
taken with `include_accessibility` true, and nests its operation.
`references/accessibility-elements.md` says which handles an action takes, how
to read the element list, and when a handle serves better than a pointer
position. Invoking one of the element's own actions, spelled as its
`actions` lists it, is
`{"type":"accessibility","element":"element-9","operation":{"type":"invoke","action":"Click"}}`.
The other operations are
`{"type":"accessibility","element":"element-9","operation":{"type":"set_text","text":"Waldo"}}`,
`{"type":"accessibility","element":"element-9","operation":{"type":"set_value","value":"42"}}`,
`{"type":"accessibility","element":"element-9","operation":{"type":"focus"}}` and
`{"type":"accessibility","element":"element-9","operation":{"type":"select"}}`.
`set_text` sets the whole of a field: `references/text-entry.md` says what its
receipts mean, under *Replacing what a field holds*. `select` chooses an
option, a tab or a row, but not everywhere, and in a browser it can open what
it chooses: read *Choosing an option* in
`references/accessibility-elements.md` before you send one.

## Clipboard

- clipboard reads and writes name MIME types and carry data as base64:
  `{"type":"clipboard_read","mime_type":"text/plain"}`,
  `{"type":"clipboard_write","mime_type":"text/plain","data_base64":"V2FsZG8="}`,
  and one logical offer with several representations is
  `{"type":"clipboard_write_offer","representations":[{"mime_type":"text/plain","data_base64":"V2FsZG8="},{"mime_type":"text/html","data_base64":"PGI+V2FsZG88L2I+"}]}`.
  They act on the clipboard of the batch's desktop: a private desktop's own,
  or on the live desktop the operator's.
  A read's receipt carries what was
  read in `output`: the bytes as base64 in `output.data_base64`, and for a
  text type the decoded string in `output.text` as well, which is the one to
  read. A read takes the type it names as the clipboard offers it, with
  one exception: a `text/*` type named without a parameter, as `text/plain`
  is here, is also answered from that type offered as `charset=utf-8`, which
  is how many applications offer text. `output.mime_type` is the type the
  bytes were offered under. A read of a type the clipboard does not offer is
  `failed`, and its error's message names the types on offer: at most
  sixteen of them, followed by a count of the rest, with a name longer
  than 96 bytes cut there and marked `…`. Read one of those it names in
  full. A cut name cannot be asked for, and the list does not show that a
  type beyond the sixteen is absent. Text
  types are `text/*` in UTF-8, US-ASCII or ISO-8859-1 (UTF-8
  where the type names no charset) and the aliases `UTF8_STRING`, `TEXT` and
  `STRING`. A successful read always carries its original bytes in
  `data_base64`. The `text` field is omitted for binary data, unsupported
  encodings, invalid text, or strings that exceed 16 MiB after JSON
  escaping;
- temporary clipboard use brackets its writes with a preservation guard, which
  is how the operator's clipboard survives work on the live desktop:
  `{"type":"clipboard_preserve"}` snapshots the desktop's current offer
  and its receipt's `output.preservation_id` names the guard; afterwards
  `{"type":"clipboard_restore","preservation_id":3}` puts the exact prior
  offer back, or `{"type":"clipboard_keep","preservation_id":3}` releases
  the guard leaving the new contents in place. One guard exists per
  driving session: a second `clipboard_preserve` while one is active is
  refused, and a batch that preserved without restoring or keeping
  leaves the guard for the next batch to restore or keep. A number other
  than your guard's is refused with `invalid_request`, and the message gives
  the right one; `not_lease_owner` means that the guard on this desktop is
  another driving session's. A guard still held when the lease ends (*When the
  driving lease ends*) is restored then: Waldo puts its snapshot back over
  whatever the clipboard holds, without checking whose it is, so contents
  another program put there since are replaced. Send `clipboard_keep` before
  the lease ends where they are to stay. What Waldo puts back lasts as long as
  `references/clipboard-paste.md` says a restored clipboard does. Two things
  leave a guard unrestored as the lease ends, and the Stop's
  `cleanup_limitation` says which or, after a lapse, the next Act's
  `previous_lease_limitation`:
  - a paste whose own clipboard could not be put back can take the guard with
    it, as `references/clipboard-paste.md` says under *When the clipboard is
    not put back during the paste*;
  - where putting the guard's snapshot back fails, Waldo discards the snapshot
    with the guard. The attempt may already have changed the clipboard, so
    what it holds then is not confirmed: say so if you tell the operator of
    it. The next lease can write to the clipboard and preserve it again.

## When the driving lease ends

An Act on a desktop takes its driving lease where you do not hold it. The
lease ends at a Stop, when the operator interrupts an Act, and when your
connection or the desktop ends. It also lapses once you have been idle there
for 30 seconds, unless the operator set another interval. The interval
restarts when a batch ends and whenever Waldo handles a request of yours for
that desktop, a Query or an Observe included. A running batch keeps the lease.

As a lease ends, Waldo releases every key and button you hold on that desktop
and puts back the clipboard a guard saved. After a lapse, no result tells you
of it where that succeeded. So where you hold a key, a button or a guard from
one batch to the next, do not go off to other work in between: after a pause
longer than the interval the key is up, and what you had put on the clipboard
is gone. Release or restore first, or do it all in one batch.

## Capture

Capture accepts only its source:
`{"type":"capture","source":{"type":"window","window_id":"16"}}`. It makes
the batch's result show that source in place of the one the batch cites:
read `references/outcome-and-frame-evidence.md` before sending one.
