# Pictures in parts, regions and single windows

Observe a whole output, as `SKILL.md` shows, to find things and to see the
general layout. Observe a region of it to read detail, and while the work
stays in one part of the screen. A single window can be observed only in the
cases given below. A batch that cites an observation can point only inside
the pixels it shows, so a pointer position outside a region or window
observation is refused with `invalid_request`.

## A picture sent in parts

The picture of an observation, an Act result's included, arrives as one image
or, where your client shows only small ones, as several parts. Before each
part comes a line such as `Part 2 of 4:` that gives the part's own
`logical_bounds` and `image_pixels`.

The parts are one observation. Look at them all before you conclude that
something is absent, expect what an edge cuts to continue in the adjoining
part, and cite the observation's one identifier whichever parts your points
are in.

Map a point as step 3 of the control loop in `SKILL.md` does, but with every
number from the line before the part the point is in: `origin` and `width`
from its `logical_bounds`, and the width in its `image_pixels` as
`image_width`. Where the part itself reached you resized, use its received
width. The whole picture's numbers would misplace the point.

## A region of an output

`{"source":{"type":"region","output_id":"DP-1","region":{"origin":{"x":3200,"y":120},"width":800,"height":600}},"include_accessibility":false,"desktop":{"type":"existing","desktop_id":"rampant-badger"}}`

The region's `origin`, `width` and `height` are whole logical pixels, and
its width and height are above zero. The origin is in the desktop's logical
coordinates, in which Query gives each output's `logical_bounds`, not the
output's own: the region lies inside those bounds, and `(0, 0)` is the
output's top-left corner only on an output whose logical origin is
`(0, 0)`. A region reaching outside the output is refused with
`invalid_request`.

### When a picture is hard to read

Waldo scales a picture down only where its longest edge is over a limit,
2048 pixels unless the operator changed it, and `model_image_pixels` is then
smaller than `source_pixels`. Your client may scale the picture again without
saying so. A region within the limit leaves Waldo unscaled, and a small one
is less likely to be scaled by the client, so it can show detail that the
whole output lost. Observing the whole output again cannot.

Waldo never enlarges a picture. Where a small region arrives unscaled and is
still unclear, the screen itself shows no more: read the text from an
observation with `include_accessibility` true, or enlarge it with the
application's own zoom.

### When your client saved the picture to a file

Some clients save a larger picture to a file and leave you to open it. The
Antigravity CLI does so with an image over 10,240 bytes. Waldo's plugin for
it has a larger picture sent in parts within that size, so only a picture
that would need more than nine parts is saved there. The CLI also writes a
line that begins `[Resource offloaded to file://` for every image, each part
included. Go by whether you can see the picture, not by that line: one you
were shown needs no file opened.

Only the picture is missing: the rest of the result stands, and after an Act
the receipts say which actions ran. Where you know which part of the screen
matters, Observe a region around it: its smaller picture is likely to be
shown, whole or in parts. Open the saved file where you do not yet know where
to look, or where the region's picture was saved as well, rather than try
ever smaller regions. The file holds that observation's own picture, and a
batch planned from it cites that observation.

### Working within a region

An Act's result shows the source of the observation the batch cited. Cite a
region's observation and the result is a new picture of the same region,
which can ground the next batch in turn. So choose a region that holds every
point the coming actions need and the place where their effect will show.
With observation 56 taken of the region above:

`{"observation_id":56,"actions":[{"type":"pointer_click","position":{"x":3600,"y":250},"button":"primary","count":1}],"verification":[{"type":"frame_changed","from":56}]}`

The `frame_changed` names 56, and not an earlier observation of the whole
output, because its `from` must be an observation of the source the result
will show.

The result shows nothing outside the region, and its frame evidence says
nothing about it. Observe the whole output again when the work moves
elsewhere, or when the region does not show the effect you expected: a menu,
dialog or new window may have opened beyond its edge. A `capture` action at
the end of a batch changes the source without a separate Observe, from the
whole output to a region or back: `references/action-shapes.md` gives its
shape.

## A single window

`{"source":{"type":"window","window_id":"16"},"include_accessibility":true,"desktop":{"type":"live"}}`

A window can be observed on its own only where Query reports that window's
`capture` as `available`, and only while it has focus:

- Tiled windows, as most are, report `capture` unavailable, with the reason
  in its `limitation`, and Observe refuses them with
  `unsupported_capability`. Keep observing the output that contains the
  window. Focusing a window with a window action does not make it
  capturable.
- A capturable window on a workspace that its output does not show is refused
  with `target_lost`, as is one that has closed. Observing the output does not
  show it either. Focus it with a window action, which shows its workspace,
  and then observe.
- A capturable window that is shown and not focused is refused with
  `focus_changed`. Observe the output that shows it instead, with the window
  named in `accessibility_window` where you want its elements. Focus it with
  a window action only where nothing but its own image will do.

## Continuing from an earlier observation

`continue_from` in an Observe names an earlier observation of yours, on the
same desktop and of exactly the same source: for a region, one with the same
origin, width and height on the same output. The new observation then
carries `continuation`, which says whether the frame, the geometry or the
focus changed since that one. The frame is compared as a `frame_changed`
predicate compares it, but where Waldo no longer keeps the pixels of the
earlier one, a caret's blink can count as a change. An observation of another source, or one
Waldo no longer keeps, is refused.
