# Accessibility elements

An observation taken with `include_accessibility` true lists the elements of
the focused window, or of the window its `accessibility_window` names in
place of it, and of no other, in `accessibility`. Each has a `handle`,
a `role`, its `states` and the `actions` it offers. An element has a `name`,
a `value` or `text` only where its application gives it one, save that in a
list cut short an element you can act on that has no words of its own has those
within it as its `text`. So an element with no name is an ordinary one, told
from its neighbours by its role and by what else it carries. It has `bounds`
where Waldo could place it on the screen. Two fields beside the list say what
it is worth:
`accessibility_available` is whether the window's elements were read at all,
and `accessibility_limitation` says in sentences what is missing and why.
Read both before relying on the list. The frame stays the authority for what
is visible.

Act on an element only where the frame shows it, by its handle as much as by a
pointer position. That is for you to see: Waldo does not check it, and the
list is no evidence of it, since it holds elements that are scrolled out of
view or covered by something else as well as those the frame shows. An action
by handle reaches such an element and is not refused, so an `executed` receipt
is no sign that the element was visible. The one element you may act on
without seeing it is an option of a drop-down, where the frame shows the
drop-down itself, open or closed. *Choosing an option* says how.

`bounds` is a rectangle in logical desktop coordinates, the space pointer
positions are given in, so a point inside it is used as it stands, with no
conversion from the image: its centre is `origin.x + width / 2`,
`origin.y + height / 2`. Confirm in the frame that the element is shown
there, uncovered, before clicking it.

Where the limitation says the window has more elements than are listed, the
list stops short: an element missing from it is not thereby absent from the
window.

## Which handles an action takes

The element an accessibility action names must be in the window that had
focus in the observation its batch cites or, for any operation but `focus`,
in the window that observation named in `accessibility_window`. One in any
other window is refused `stale_accessibility_target` with nothing sent, and
the message names the element's window. The same code comes for a handle that
no longer resolves to the element it was issued for.

After either, observe again with `include_accessibility` true and the
element's window in `accessibility_window`, and take the handle from that
observation. Only the `focus` operation needs the window focused before you
observe.

## Working in a window without focus

On the live desktop the focus is the operator's. Take it, and what they are
typing goes to another window, and the view they are looking at can scroll
away. So where a window's elements can do the job, leave the focus alone:
Query with `include_windows` true for the window's `id`, and name it in
`accessibility_window` when you observe the output that shows it:
`{"source":{"type":"output","output_id":"DP-1"},"include_accessibility":true,"accessibility_window":"16","desktop":{"type":"live"}}`.

The list then holds that window's elements in place of the focused one's.
Act on them with `invoke`, `set_text`, `set_value` or `select`, in a batch
that cites that observation. None of the four needs the window focused, so
no focus action comes before them, and none is needed afterwards to put the
focus back. `set_text` fills a field that a text action could reach only with
focus. The result's observation reads the same window again, so the next
batch can go on from it. Keep actions that do need focus out of the batch:
with one in it, the whole batch is refused `focus_changed` if the operator
moves to another window before it runs.

Before you act, see in the image that both the window and the element are in
plain sight. Waldo checks only that the window is on the workspace the output
shows. For a tiled window it cannot tell whether the window is scrolled out
of view or covered by another, and it lists and acts on the elements either
way. To read a window's elements without acting, the workspace is enough.

Take the focus or use the pointer only where this does not serve:

- none of the actions an element lists, and none of the other three
  operations, does the job;
- the window's elements could not be read (*A window whose elements were not
  read*);
- the window or the element has to be brought into view before you may act on
  it;
- the task needs keys, typed text, a paste, pointer input or the
  accessibility `focus` operation, all of which need the window focused.

Then focus the window with a window action, and observe again before you act.
On your private desktop the focus is your own, and a window there often has
to be focused to be in view at all, so take it whenever that is simpler.

An application can move the focus itself in answer to an action, as by
opening a dialog. `focus.window_id` in the result's observation names the
window that has it now, whichever window's elements were read. A dialog that
is a window of its own is not in the list: observe again with that window
named. `focus.element` is there only where the window read is the one with
focus.

## Browsers, Electron and Qt

A web page, or an application built on Electron or Qt, is worked by its
elements like any other window, but lists them only while accessibility is
turned on for its desktop. Your private desktop has it on from the start. On
the live desktop it is on only where the operator has turned it on. Where it
is off, the limitation says that no accessible application was shown to be
the window's own. Leave the setting to them: it is saved with their desktop's
settings, so it outlasts the task, and it slows large pages. Work in the
window from the frame, and tell them once that they can let you work there
without taking their focus, by turning accessibility on as
<https://github.com/BFJ-Concerns/Waldo/blob/main/docs/usage.md#turning-accessibility-on-for-your-own-desktop>
says.

### Entering text in a page

`set_text` fills a field in a Firefox page. For a field in a Chromium or
Electron page it is refused `unsupported_capability`, with nothing sent.
There, focus the window and then the field, and use a text action, replacing
what the field holds as `references/text-entry.md` says for a field without
a handle. On the live desktop this takes the operator's focus, so do only the
typing that way and the rest of the page by its elements.

### What the list holds

The list holds at most 256 elements, and a page can have many more. Those
with `showing` among their `states` are read first. An element without it is
hidden, as in a background tab or a closed menu, except that Chromium leaves
it off a drop-down's options even while the drop-down is open.

- Where the limitation says that some that are showing were left out, those
  you can act on were kept before those that only hold text. Read the page's
  text from the image, since the list has gaps in it.
- Where it says that the window's page lists no elements, the page is empty
  or the browser had not finished listing it. Observe again if the image
  shows a page.

## Choosing an option

`select` chooses an option, a tab, a tree item or a row anywhere in a browser
or an Electron application, and in a list, a tree or a set of tabs in any
other. For a drop-down or a menu in any other application, see *A drop-down or
a menu outside a browser* below.

`select` is `executed` once the option shows as chosen, or has left the
screen with the menu it was in. Where Waldo sees neither within a second, it
is `indeterminate` with `verification_failed`, as with a list that a page
draws itself and does not mark the choice in. The choice may have been made
all the same, so look at the frame before you try again.

An element that already shows as selected is sent nothing, and the receipt is
`executed` all the same. So the receipt says that the element is chosen, never
that anything opened: the frame shows that.

### In a browser or an Electron application

`select` on an element that is not yet selected does what a click on it would.
So it can do more than choose: where a page opens a row that is clicked, such
as a message in a list, `select` opens it. To mark such a row and not open it,
use what the page gives for that, such as a tick box.

To open a row that is already selected, and that the frame does not show open,
invoke an action the row lists that does what a click would, or click it with
the pointer.

To choose, use `select` and not the option's own action: in Chromium, which
Chrome, Brave and Electron are built on, invoking an option that is already
chosen clears it, and `select` leaves it chosen.

An element that the browser does not list as one that can be selected, such as
a button, is refused `unsupported_capability` with nothing sent. One of the
actions the element lists may do what is wanted.

An option missing from the list may be in a closed drop-down. Firefox lists a
drop-down's options only while it is open, and then only those in view.
Chromium lists them while it is closed, but on a full page can leave them out
until the drop-down has focus. For both, invoke the drop-down's `open`
action, and take the option's handle from an observation made after it.

In a list that takes several choices, `select` adds to what is chosen in
Chromium and replaces it in Firefox.

### A list, a tree or tabs outside a browser

Here `select` names the element to its parent by its place there.

- Where another element has that place by now, `select` is refused
  `stale_accessibility_target` with nothing sent: observe again for a fresh
  handle.
- Where the element has no parent or gives no place in it, or the parent
  offers no selection, `select` is refused `unsupported_capability`. A fresh
  handle cannot change that: use the pointer or keyboard.
- Where the list changes as `select` runs, the choice may land on a neighbour.
  The receipt is then `indeterminate`, with `verification_failed` where Waldo
  sees that the element moved, `backend_failure` where the application stops
  answering first, or `cancelled` where a Stop comes first. A move undone
  before Waldo looks is not seen, and the receipt can say `executed`.

### A drop-down or a menu outside a browser

Here `select` is refused `unsupported_capability`, with nothing sent, because
the application would only highlight the option and keep its old value. A new
handle does not change that. What chooses the option depends on what the
application lists:

- **The option lists `Click`**, as most do in GTK 3: invoke it. A drop-down
  can be open or closed, and its window needs no focus. Leave alone the
  `Toggle` that Qt lists on a drop-down's option, and the `Activate` that
  GTK 3 lists on one that is a table cell: each is receipted `executed` and
  changes nothing.
- **The drop-down is one of Qt's that can be typed in**: `set_text` on the
  text field listed beneath it sets the value, and needs no focus.
- **Anything else**, as in Qt, in GTK 4 and with GTK 3's table cells: use the
  keyboard or the pointer, with the window focused. Open the drop-down, in Qt
  by invoking `Show Menu` on the combo box and in GTK 4 by invoking `Click`
  on its toggle button. Then move to the option with the arrow keys and press
  Enter, or click it. A Qt Quick drop-down lists no options even while it is
  open: find them in the frame. On the live desktop this takes the operator's
  focus, so do only this choice that way and the rest by the window's
  elements.

The value the drop-down shows afterwards is what proves the choice. An
option's `selected` state here may be only the highlight.

## Elements with no bounds

Waldo can place an element on the screen only when it knows where the
element's window is, and for a tiled window, as most are, it usually does
not. The limitation then says the application's accessibility coordinates
could not be anchored to the window's place on the screen, and every element
below the window has no `bounds`. Those elements are still the window's own:
their handles, names, states and actions hold, and only their positions are
unknown. Find one in the frame by its role and by its name, or its text
where it has no name, and then reach it in either of two ways:

- **By its handle**, where its `actions` lists one that does what a click
  would. A batch that clicks this way carries no coordinates:
  `{"observation_id":55,"actions":[{"type":"accessibility","element":"element-9","operation":{"type":"invoke","action":"Click"}}],"verification":[{"type":"frame_changed","from":55}]}`.
  `action` is spelled as the element's `actions` lists it, and the other
  accessibility operations in `references/action-shapes.md` reach the
  element the same way. Prefer this route where it serves: it needs no
  position, and it lands on the element the handle names or fails as stale,
  save for a `select` in a list that is changing (*A list, a tree or tabs
  outside a browser*).
- **By a pointer position**, where no listed action serves. Convert the
  image point where you found it to a pointer position as step 3 of the
  control loop in `SKILL.md` sets out. Its position comes from the image
  alone: the order of the list says nothing about where an element is
  drawn.

A single element with no `bounds`, under no such limitation, lies outside
the captured frame, or its application reports no position or size for
it, which an element in plain view can lack too. Find it in the frame as
above. Where you cannot find it in the frame, bring it into one before any
action on it: scroll to it, or observe a source that includes it.

## A window whose elements were not read

When `accessibility_available` is false no elements were read, and the empty
`accessibility` beside it says nothing about the window: not that it has no
elements, and not that the one you want is absent. `accessibility_limitation`
gives the cause. Where it says the application did not answer,
`references/errors-and-limitations.md` covers an application that has
stopped answering.

Three causes are mended by what you ask for:

- **No window has focus**, and the observation named none. Observe again with
  the window you want named in `accessibility_window`; it need not be
  focused.
- **The named window is not open.** It has closed, or the identifier is not
  one of this desktop's. Query the windows again.
- **The named window is not on the workspace the observed output shows.**
  Query gives the window's `output_id` and `workspace_id`, and `active` on a
  workspace says whether its output shows it. Where another output shows the
  window's workspace, observe that output with the window named. Otherwise
  the window is out of sight, and working in it takes a window `focus`, which
  on the live desktop changes what the operator is looking at.

Where it says the window's accessibility tree was not found, the rest of
the sentence says which of three things happened: no accessible application
was shown to be the window's own; its application was found and none of that
application's windows could be told to be this one, as when several carry
the same title; or the search was left incomplete, as when some
applications or windows of the window's owner could not be read, so that no
window could be shown to be the only one that is this one. The third can
pass, since what could not be read at one moment may be readable at the
next: observe again with `include_accessibility`
true, naming the window if you named it before, and use the elements where
they are now read. Where the limitation returns, under the first two causes
from the start, and where Niri does not report the window's process, there
are no handles to act on: focus the window, work in it from the frame, with
pointer and keyboard input, and verify with `frame_changed` or a window
predicate. Where the window is a browser's, or an Electron or Qt
application's, on the live desktop, *Browsers, Electron and Qt* says what to
tell the operator.

## Element predicates

`{"type":"element_exists","element":"element-17"}` asks whether the element
the handle was issued for is there, and `element_state`, whose shape
`references/text-entry.md` shows in a wait, whether that element has or
lacks the named state. Both are measured on accessibility evidence, and
where that evidence comes from, and so what they mean, differs between
`verification` and a `wait`:

- **In `verification`** they are measured on the batch's resulting
  observation, which is taken after the actions, the way the cited one was.
  So the cited observation is one taken with `include_accessibility` true:
  an element predicate in `verification` that cites any other observation
  is refused with `invalid_request`. `element_exists` holds where the
  handle is in that observation's element list, and `element_state` needs
  the element in that list too, even with `present` false. The list holds
  what the resulting observation read, so where the cited observation named
  no window in `accessibility_window` and focus moved to another window,
  both read false of an element that is still there.
- **In a `wait`** they are measured on the element itself, afresh at each
  check, so the batch may cite any observation. `element_exists` holds
  while the handle still resolves to the element it was issued for. The handle comes from an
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

A batch with an element predicate in `verification` that passes those
checks can still end with nothing to measure. What decides it is the
resulting observation, not the cited one: where its
elements were not read, as when the window named in `accessibility_window`
has closed, or none was named and the actions left no window focused or
moved focus to a window whose tree is not found, or where its list stops
short before the element, the result carries a `completion_error` saying the
element could not be measured, and why. That reports missing evidence, not
a failed action, and it does not say how many of the actions ran: read the
receipts for that, and the frame for what they did, before sending anything
again. A wait's
element predicate reads the element itself, so it needs nothing from the
resulting observation.
