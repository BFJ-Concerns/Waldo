# Accessibility elements

An observation taken with `include_accessibility` true lists the elements of
the focused window, and of no other, in `accessibility`. Each has a `handle`,
a `role`, its `states` and the `actions` it offers. An element has a `name`,
a `value` or `text` only where its application gives it one, so an element
with no name is an ordinary one, told from its neighbours by its role and by
what else it carries. It has `bounds` where Waldo could place it on the
screen. Two fields beside the list say what it is worth:
`accessibility_available` is whether the window's elements were read at all,
and `accessibility_limitation` says in sentences what is missing and why.
Read both before relying on the list. The frame stays the authority for what
is visible.

`bounds` is a rectangle in logical desktop coordinates, the space pointer
positions are given in, so a point inside it is used as it stands, with no
conversion from the image: its centre is `origin.x + width / 2`,
`origin.y + height / 2`. Confirm in the frame that the element is shown
there, uncovered, before clicking it.

Where the limitation says the tree was too large to read whole, the list
stops short: an element missing from it is not thereby absent from the
window.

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
  accessibility operations in `references/action-shapes.md` reach the
  element the same way. Prefer this route where it serves: it needs no
  position, and it lands on the element the handle names or fails as stale,
  never on a neighbour.
- **In the frame**, where no listed action serves. Find the element in the
  image by its role and by its name, or its text where it has no name, and
  convert that image point to a pointer position as step 3 of the control
  loop in `SKILL.md` sets out. Its position comes from the image alone: the
  order of the list says nothing about where an element is drawn.

A single element with no `bounds`, under no such limitation, lies outside
the captured frame or was given no extent by its application. The frame
does not show it, so nothing you can see confirms what it is, that nothing
covers it, or what acting on it did. Bring it into a frame first: scroll to
it, or observe a source that includes it. Act on it by its handle while it
is out of the frame only where its role and name leave no doubt which
element it is, and check the result by something other than the frame.

## A window whose elements were not read

When `accessibility_available` is false no elements were read, and the empty
`accessibility` beside it says nothing about the window: not that it has no
elements, and not that the one you want is absent. `accessibility_limitation`
gives the cause. Where it says no window has focus, focus the window with a
window action and observe again. Where it says the window's accessibility
tree was not found, the rest of the sentence says which of two things
happened: no accessible application was shown to be the window's own, or
its application was found and none of that application's windows could be
told to be this one, as when several carry the same title. Either way there
are no handles to act on: work in that window from the frame, with pointer
and keyboard input, and verify with `frame_changed` or a window predicate.

## Element predicates

`{"type":"element_exists","element":"element-17"}` holds while the handle
still resolves to the element it was issued for, and `element_state`, whose
shape `references/text-entry.md` shows in a wait, while that element has or
lacks the named state. Both are measured on accessibility evidence, and
where that evidence comes from differs between `verification` and a `wait`:

- **In `verification`** they are measured on the batch's resulting
  observation, which is taken after the actions, the way the cited one was.
  So the cited observation is one taken with `include_accessibility` true:
  an element predicate in `verification` that cites any other observation
  is refused with `invalid_request`.
- **In a `wait`** they are measured on the element itself, afresh at each
  check, so the batch may cite any observation. The handle comes from an
  earlier observation of that desktop taken with `include_accessibility`
  true.
- **Either way the desktop has an accessibility backend.**
  `capabilities.accessibility` in a Query of the desktop says whether it
  has, with the reason where it has not, and an observation of it taken
  with `include_accessibility` true gives the same reason in
  `accessibility_limitation`. On a desktop with none, a request carrying an
  element predicate is refused with `unsupported_capability`.

Both refusals come before anything runs: no action in the batch was
dispatched, so there is nothing to check or undo, and the same request sent
again is refused again. Put `frame_changed`, a window predicate or
`process_exited` in the element predicate's place, and read the outcome in
the frame.

A batch that passes those checks can still end with nothing to measure.
What decides it is the resulting observation, not the cited one: where its
elements were not read, as when the actions left no window focused or moved
focus to a window whose tree is not found, or where its list stops short
before the element, the actions have run and the result carries a
`completion_error` saying the element could not be measured, and why. That
reports missing evidence, not a failed action: read the receipts and the
frame for what the actions did before sending anything again.
