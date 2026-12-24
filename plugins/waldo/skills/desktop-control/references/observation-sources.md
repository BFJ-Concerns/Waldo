# Observing a region or a single window

`SKILL.md` shows an observation of a whole output, which is the source to
use unless the task needs less. The two narrower sources are below. A batch
that cites an observation can point only inside the pixels it shows, so a
pointer position outside a region or window observation is refused with
`invalid_request`.

## A region of an output

`{"source":{"type":"region","output_id":"DP-1","region":{"origin":{"x":0,"y":0},"width":800,"height":600}},"include_accessibility":false,"desktop":{"type":"existing","desktop_id":"rampant-badger"}}`

The region's `origin`, `width` and `height` are whole logical pixels, and
its width and height are above zero. The origin is in the desktop's logical
coordinates, in which Query gives each output's `logical_bounds`, not the
output's own: the region lies inside those bounds, and `(0, 0)` is the
output's top-left corner only on an output whose logical origin is
`(0, 0)`. A region reaching outside the output is refused with
`invalid_request`.

## A single window

`{"source":{"type":"window","window_id":"16"},"include_accessibility":true,"desktop":{"type":"live"}}`

A window can be observed on its own only where Query reports that window's
`capture` as `available`, and only while it has focus:

- Tiled windows, as most are, report `capture` unavailable, with the reason
  in its `limitation`, and Observe refuses them with
  `unsupported_capability`. Keep observing the output that contains the
  window. Focusing a window with a window action does not make it
  capturable.
- A capturable window that is not focused is refused with `focus_changed`.
  Observe the output that shows it instead, with the window named in
  `accessibility_window` where you want its elements. Focus it with a window
  action only where nothing but its own image will do.

## Continuing from an earlier observation

`continue_from` in an Observe names an earlier observation of yours, on the
same desktop and of exactly the same source. The new observation then
carries `continuation`, which says whether the frame, the geometry or the
focus changed since that one. An observation of another source, or one
Waldo no longer keeps, is refused.
