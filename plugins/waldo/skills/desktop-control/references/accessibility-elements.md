# Accessibility elements

An observation taken with `include_accessibility` true lists the elements of
the focused window, and of no other, in `accessibility`. Each has a `handle`,
a `role`, a `name`, its `states`, the `actions` it offers and, where Waldo
could place it on the screen, `bounds`. Two fields beside the list say what
it is worth: `accessibility_available` is whether the window's elements were
read at all, and `accessibility_limitation` says in sentences what is missing
and why. Read both before relying on the list. The frame stays the authority
for what is visible.

`bounds` is a rectangle in logical desktop coordinates, the space pointer
positions are given in, so a point inside it is used as it stands, with no
conversion from the image: its centre is `origin.x + width / 2`,
`origin.y + height / 2`. Confirm in the frame that the element is shown
there, uncovered, before clicking it.

## Elements with no bounds

Waldo can place an element on the screen only when it knows where the
element's window is, and for a tiled window, as most are, it usually does
not. The limitation then says the application's accessibility coordinates
could not be anchored to the window's place on the screen, and every element
below the window has no `bounds`. Those elements are still the window's own:
their handles, names, states and actions hold, and only their positions are
unknown. Reach one in either of two ways:

- **By its handle**, where its `actions` lists one that does what a click
  would. A batch that clicks this way carries no coordinates:
  `{"observation_id":55,"actions":[{"type":"accessibility","element":"element-9","operation":{"type":"invoke","action":"Click"}}],"verification":[{"type":"frame_changed","from":55}]}`.
  `action` is spelled as the element's `actions` lists it, and the other
  accessibility operations under *Action shapes* in `SKILL.md` reach the
  element the same way. Prefer this route where it serves: it needs no
  position, and it lands on the element the handle names or fails as stale,
  never on a neighbour.
- **In the frame**, where no listed action serves. Find the element in the
  image by the name and role the list gives it, and convert that image point
  to a pointer position as step 3 of the control loop in `SKILL.md` sets
  out. Its position comes from the image alone: the order of the list says
  nothing about where an element is drawn.

A single element with no `bounds`, under no such limitation, lies outside the
captured frame or was given no extent by its application. Act on it by its
handle, or find it in a frame that shows it.

## A window whose elements were not read

When `accessibility_available` is false no elements were read, and the empty
`accessibility` beside it says nothing about the window: not that it has no
elements, and not that the one you want is absent. `accessibility_limitation`
gives the cause. Where it says no window has focus, focus the window with a
window action and observe again. Where it says the window's accessibility
tree was not found, Waldo could not show that any accessible application is
that window's own, so there are no handles to act on: work in that window
from the frame, with pointer and keyboard input, and verify with
`frame_changed` or a window predicate.

An element predicate has nothing to be measured on there. A batch that
verifies with one still runs its actions, and its result then carries a
`completion_error` saying element verification could not be measured. That
reports missing evidence, not a failed action: the actions ran, so read the
receipts and the frame for what they did before sending anything again.

## Element predicates

`element_exists` and `element_state` are measured on accessibility evidence,
in `verification` and in a `wait` alike. Two things follow:

- **The cited observation is one taken with `include_accessibility` true.**
  The handle comes from there, and the batch's resulting observation, which
  `verification` is measured on, is taken the way the cited one was. An
  element predicate in `verification` that cites any other observation is
  refused with `invalid_request`.
- **The desktop has an accessibility backend.** `capabilities.accessibility`
  in a Query of the desktop says whether it has, with the reason where it has
  not, and an observation of it taken with `include_accessibility` true gives
  the same reason in `accessibility_limitation`. On a desktop with none, a
  request carrying an element predicate is refused with
  `unsupported_capability`.

Both refusals come before anything runs: no action in the batch was
dispatched, so there is nothing to check or undo, and the same request sent
again is refused again. Put `frame_changed`, a window predicate or
`process_exited` in the element predicate's place, and read the outcome in
the frame.
