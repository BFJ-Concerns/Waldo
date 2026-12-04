# Action shapes beyond the everyday ones

`SKILL.md` shows the click, absolute pointer movement, scroll, text, chord,
window focus, close and resize, accessibility invoke and wait actions, and
every predicate. The other variants are here. Each example is a literal,
valid action, and the tool's input schema (also published by `waldo schema`)
is the authority when an example and a guess disagree.

## Pointer

- relative movement is
  `{"type":"pointer_move_relative","delta":{"x":40,"y":-10}}`;
- holding a button is a pair of
  `{"type":"pointer_button","button":"primary","state":"pressed"}` and
  `{"type":"pointer_button","button":"primary","state":"released"}` around
  the movement between them; a drag in one declared action, which Waldo
  moves steadily from one end to the other, is
  `{"type":"pointer_drag","from":{"x":300,"y":400},"to":{"x":520,"y":400},"button":"primary","duration_ms":400}`;
  a path sends the pointer to each of its points in order, evenly spaced in
  time over its duration, and adds no movement between them:
  `{"type":"pointer_path","points":[{"x":300,"y":400},{"x":360,"y":380},{"x":420,"y":400}],"duration_ms":300}`.

A drag's or path's `duration_ms` is at most 60000:
`references/long-gestures-and-waits.md` says how a longer gesture is sent.

## Keyboard

A single key held or released on its own is
`{"type":"key","key":"shift","state":"pressed"}` then
`{"type":"key","key":"shift","state":"released"}`. Key names are those a
chord takes.

## Windows and workspaces

- a window moves with
  `{"type":"window","window_id":"20","operation":{"type":"move_to_workspace","workspace_id":2}}`
  or `{"type":"window","window_id":"20","operation":{"type":"move_to_output","output":"DP-2"}}`;
- a workspace action has the same shape as a window action:
  `{"type":"workspace","workspace_id":1,"operation":{"type":"focus"}}` or
  `{"type":"workspace","workspace_id":1,"operation":{"type":"move_to_output","output":"DP-2"}}`.

## Accessibility

An accessibility action names `"element"` and nests its operation. Beside
`invoke`, the operations are
`{"type":"accessibility","element":"element-9","operation":{"type":"set_text","text":"Waldo"}}`,
`{"type":"accessibility","element":"element-9","operation":{"type":"set_value","value":"42"}}`,
`{"type":"accessibility","element":"element-9","operation":{"type":"focus"}}` and
`{"type":"accessibility","element":"element-9","operation":{"type":"select"}}`.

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
  read. Text types are `text/*` in UTF-8, US-ASCII or ISO-8859-1 (UTF-8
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
  leaves the guard for the next batch to restore or keep.

## Capture

Capture accepts only its source:
`{"type":"capture","source":{"type":"window","window_id":"16"}}`.
