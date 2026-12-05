# Gestures and waits longer than a minute

A batch holding a `duration_ms` or `timeout_ms` above the limit `SKILL.md`
gives is refused whole with `invalid_request` before any of its actions
runs, so none of it has happened: send it again within the limit.

**A longer gesture** is one batch of successive actions, each within the
limit. A path continues as further `pointer_path` actions, each beginning at
the point where the one before ended. A drag becomes a button held around
such paths, because successive `pointer_drag` actions would release the
button between them. Keep the whole gesture in one batch: a button still
held when a batch ends is released if the driving lease lapses before the
next one. The idle interval restarts when a batch ends or Waldo handles a
request from the holder for that desktop, including Query or Observe.

Those paths carry the movement `pointer_drag` would have made for you, and
a path moves the pointer only at its points, as
`references/action-shapes.md` sets out. So give each path intermediate
points, and for an even speed keep the same distance and the same interval
between points from one path to the next. A ninety-second drag that moves
40 logical pixels every ten seconds is

```json
{"observation_id":55,"actions":[
  {"type":"pointer_move_absolute","position":{"x":300,"y":400}},
  {"type":"pointer_button","button":"primary","state":"pressed"},
  {"type":"pointer_path","points":[{"x":300,"y":400},{"x":340,"y":400},{"x":380,"y":400},{"x":420,"y":400},{"x":460,"y":400},{"x":500,"y":400},{"x":540,"y":400}],"duration_ms":60000},
  {"type":"pointer_path","points":[{"x":540,"y":400},{"x":580,"y":400},{"x":620,"y":400},{"x":660,"y":400}],"duration_ms":30000},
  {"type":"pointer_button","button":"primary","state":"released"}
],"verification":[]}
```

A drag the application must see as continuous takes closer points, and so
more of them in each path.

**A longer wait** is repeated across batches. When a wait's timeout passes
with its predicate still false, its receipt is `failed` with `wait_failed`
and no later action in the batch runs. Ground a new batch in fresh evidence
as after any other: the result's own observation where it is present,
otherwise a new Observe. Where that observation does not already show what
you were waiting for, the new batch holds the wait again and what was to
follow it, and never the actions that came before the wait, which have
already run. A pointer action that was to follow the wait goes in a later
batch, as `SKILL.md` says of a coordinate action after a wait, planned from
the observation taken once the wait has held. A `frame_changed` wait keeps the `from` it
had, the frame the change is measured against, whichever observation the
new batch cites:
`{"observation_id":61,"actions":[{"type":"wait","predicate":{"type":"frame_changed","from":55},"timeout_ms":60000}],"verification":[]}`.
Each batch adds an observation, and once the `from` is too old for Waldo to
keep its pixels (`references/outcome-and-frame-evidence.md` says how many
it keeps), it refuses the batch with `stale_observation`. Look at the newest observation's image for the change
you were waiting for, and where it has not come, wait from that observation.
Once the condition has stayed false for longer than the task could
reasonably take, stop repeating the wait and tell the operator what you were
waiting for.
