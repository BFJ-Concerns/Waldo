# Text entered into the focused field

`{"type":"text","text":"Waldo 42!","route":"automatic"}` enters its text
into the field that has keyboard focus when the action runs, and makes the
edit `SKILL.md` describes, the one a person typing would make. Text sent
into a field that already holds text therefore adds to it.

## Line breaks and tabs

The virtual keyboard, named in the action or chosen by `automatic`, types a
line break (`\n`, `\r` or `\r\n`) as one Return press and a tab as one Tab
press. The application does what it does for those keys: it sends the message,
submits the form, or moves the focus, so that the rest of the text goes
somewhere else. The receipt says `executed` all the same. `automatic` types
ASCII text first where other input comes before it in its batch, and can come
to typing elsewhere, so it is no safeguard.

The other two routes insert the characters. Where you mean the characters,
name `clipboard_paste`, which also serves after other input:
`{"type":"text","text":"First paragraph.\n\nSecond paragraph.","route":"clipboard_paste"}`.
The `accessibility` route serves for ASCII text with no other input before it.
Then read what the field holds, since a single-line field may drop a line
break. Where you mean the key, send it as a `key_chord` of its own.

## Replacing what a field holds

- **With the field's handle**, from an observation taken with
  `include_accessibility` true, the accessibility action's `set_text`
  operation sets the whole field, whatever it held and wherever its caret
  was, and without focus where the observation named the field's window in
  `accessibility_window`:
  `{"type":"accessibility","element":"element-9","operation":{"type":"set_text","text":"Waldo"}}`.
- **Without one**, select what is to go and send the text over the
  selection. The application's select-all chord, in most fields
  `{"type":"key_chord","keys":["ctrl","a"]}`, selects a whole field. In
  an empty field it changes nothing, and the text can follow it all the same.

`set_text` is receipted on what the field then holds. Once the application
has accepted the text, Waldo reads the field for up to a second, and
`executed` means it saw the field hold that text and nothing else. Where it
did not see that, the receipt is `indeterminate`, and its code and message
say what happened:

- `verification_failed`: the field gives no text to read; or it did not
  hold exactly the text within the second, which a field that shows its
  text otherwise than it was given, masked or reformatted, never does; or
  the batch was stopped just as a read of the field was answered;
- `cancelled`: the batch was stopped between two reads of the field, or
  while one was unanswered;
- `backend_failure`: a read of the field failed, or, marked retryable,
  went unanswered, which `references/errors-and-limitations.md` covers
  under *An application that has stopped answering*.

The batch stops there, and the field may hold the text, something else, or
what it held before. Read what it holds before sending anything more:
`references/clipboard-paste.md`, from *Look at the destination before
sending the text again*, says how. `set_text` sets the whole field, so
sending it again cannot enter the text twice. Sent again to a field that
changes what it is given, it is `indeterminate` again, and what the field
then holds, not the receipt, shows whether it was set.

## Where the text lands

Waldo finds the field, and reads its caret and selection, as the text action
runs, in the window that has focus then. It needs no observation taken with
`include_accessibility` first.

### Text after other input in its batch

One batch can fill in a form: click the first field, text, `tab`, text,
`Return`. Text that follows a click, a drag, a key, a chord, earlier typed
text or an accessibility action is held until the window shows that it
handled that input: the focus moved to another element, or the focused
element's length, caret or selection changed, or the input was a primary click
in the field that already had the focus, or `ctrl+a` in a text field, or
`ctrl+l` in a browser whose address bar had it. It is then typed or pasted
behind the input, and so goes where the input led. Pointer movements,
scrolls, releases and modifier keys pressed alone are not waited for, nor
are the accessibility operations `focus` and `set_text`, which their own
receipts confirm.

Where Waldo does not see the input handled, it refuses the text. The receipt
is `failed` and nothing of the text was entered, but the actions before it
ran: send only the text and what was to follow it.

- `wait_failed`: the window showed nothing in time, or the focus is
  on something that takes no text. The input may still be about to act. See
  in the result's picture where the focus is, and once it is where the text
  belongs, send the text as the first action of the next batch.
- `focus_changed`: another window has the focus, as where the input opened a
  dialog. Observe, and see what that window asks before you go on.
- `backend_failure`, saying that the text was not entered: the application
  did not answer. `references/errors-and-limitations.md` covers it under *An
  application that has stopped answering*.
- `unsupported_capability`, where the action named the `accessibility`
  route: that route could overtake the input. Send the text by `automatic`,
  or as the first action of the next batch.

Two kinds of input need planning for:

- **Input that changes nothing** has the text after it refused, as a click
  in an empty field that already has the focus does in some windows. Leave it
  out. Where you cannot, or where the
  text is for something other than a text field, such as a canvas, put a
  wait for the focus of the element the text is for between the input and
  the text:
  `{"type":"wait","predicate":{"type":"element_state","element":"element-17","state":"focused","present":true},"timeout_ms":2000}`.
- **Input that may open a window**, a click or a key, goes in a batch of its
  own, and the text in the next, once the picture shows where the focus is.
  Waldo cannot always hold the text back for the new window. An input can
  change the field first and open the window after, as `Return` can. And in
  a window that is no browser's and lists no elements, or too many to reach the
  focused one, there is nothing to wait for, so text follows the input at once: it reaches the field the input moved to,
  but not a window that opens later.

Text sent this way is mostly typed, and its `executed` then says only that
the keys were sent. Read in the result where the text went.

## What each route checks

A receipt that is `executed` or `indeterminate` names in `route` the route
that acted, whichever route the action asked for, and `executed` means what
that route could check:

- **`accessibility`** enters the text through the field's own editable-text
  interface and leaves the caret after it. It then reads the field, and
  `executed` means Waldo found the text there, in its place. It is
  unavailable after other input in the batch, where no element has focus,
  where the focused element is not an editable text field, where the caret may
  be inside a paragraph, a list or a link of rich text, and in a window
  with no accessibility tree, as a terminal or a canvas usually is. It
  takes ASCII text only. Text holding any other character, an
  accented letter, a curly quote or an emoji among them, it refuses with `unsupported_capability` in every field, before it
  reads or changes the field: named in the action, the route comes back
  `failed` for such text.
- **`clipboard_paste`** pastes the text. `references/clipboard-paste.md`
  covers this route and says what each of its receipts means.
- **`virtual_keyboard`** types the text. `executed` means the keys were sent:
  Waldo does not read the field. It refuses text holding a character the
  active keyboard layout cannot produce, and text sent while an earlier action
  holds a key that typing it would disturb, which *Keys an earlier action
  holds* sets out. It presses keys for line breaks and tabs (*Line breaks and
  tabs*). Named in the action, it looks for no field, beyond the wait that
  text after other input has: the keys go to whatever has focus in the focused
  window as they are sent. A character the layout produces only through a dead
  key, as an accented letter often is, is typed as the dead key and then the
  base key, and it arrives only where the application composes dead keys,
  which not every one does. The receipt is `executed` either way. So send
  text beyond plain ASCII by `clipboard_paste`, which offers the string
  whole, in place of typing it; and after typing such text, read in the
  field whether it arrived as sent, and plan any correction from what the
  field holds. A paste of the same text after typing it enters it a second
  time.
- **`automatic`** tries `accessibility` first. Where that is unavailable,
  as it is for all text beyond ASCII, it pastes if it could read the field,
  and so can check the paste afterwards, and otherwise types. ASCII text
  after other input in the batch it types first, whether or not it could
  read the field. Whichever of those two it takes first, it tries the other
  only where the first refused before sending anything. Where its receipt
  names `virtual_keyboard`, what that route's `executed` means holds, dead
  keys included.

## A receipt that is not `executed`

### `failed`: nothing was entered

No route entered anything, and the receipt's `error` says why. *Text after
other input in its batch* gives the refusals that come before any route is
tried. After three codes `automatic` tries no other route:

- `focus_changed`: focus was not where the text was to go. Either the
  focused window is no longer the one the cited observation recorded, as
  where input earlier in the batch opened a dialog, or Waldo saw focus
  leave the field, or the field's window, after the action found it.
  Another route would have put the text wherever focus went.
- `stale_accessibility_target`: Waldo could no longer read whether the
  field still had focus.
- `cancelled`: the batch was stopped while the action looked for the field
  or checked its focus.

Every route checks the focused window, `virtual_keyboard` included: it
has to be the one the cited observation recorded, as it has for a `key` or
`key_chord` action, and it is read again just before anything is sent.
The field is checked by every route that found one, as it was found when
the action began: `accessibility`, `clipboard_paste`, and `automatic`
whichever of the three it takes. `virtual_keyboard` named in the action
looks for no field, so it types into whatever has focus within that
window, and `automatic` types with only the window checked where it found
no field, as in a terminal, and where it types ASCII text after other input.

Where the keyboard sends the input, as it does typed text, a paste's chord
and a `key` or `key_chord` action, Waldo makes these checks on either side
of its last read of the keyboard layout and the keymap. That read asks the
compositor, and focus can move while it answers. So after it Waldo checks
the window again, and with it the field where the route found one. A
refusal at the second check has the same codes as one at the first, and
none of the action's keys were sent.

A paste checks the field and the window before it replaces the clipboard,
and twice more once its text is on offer. With the text on offer its
checks come in this order: it reads the field's caret and selection, asks
the compositor whether the clipboard still holds its offer, checks the
field and the window, reads the keyboard layout and the keymap, and checks
the field and the window again, as all keyboard input does. Last, just
before it sends the paste chord, it looks at whether the compositor has
told it since that the offer was replaced. That look asks the compositor
nothing, so it catches only a replacement Waldo has already been told of.
A refusal at any of these checks, the layout's among them, comes after the
text was on offer: `references/clipboard-paste.md` says who may have a
copy of it by then and what the clipboard holds afterwards. Where the
earlier clipboard could not be put back, the receipt is `indeterminate`
and keeps the refusal's code.

None of the text arrived, so sending it again cannot enter it twice: after
either of the first two, observe again, put focus where the text belongs,
and send it. Any other code from a route says that it could not run. The
message gives the cause, and where the action named its route another route
may serve.

### When the keyboard refuses

Three refusals come from the keyboard, for typed text and for a paste's
chord alike, and for `key` and `key_chord` actions too:

- `unsupported_capability`, saying the compositor's keymap cannot be used:
  the keymap the compositor sent does not compile, defines no layout or
  has no Shift key, and the message says which. No retry mends it,
  and Waldo does not fall back to the `XKB_DEFAULT_*` settings. Keys come
  back once the compositor sends a keymap Waldo can use, as after the
  operator changes the keyboard configuration. Enter the text by the
  `accessibility` route where the field takes it; otherwise tell the
  operator what the message says.
- `backend_failure`, marked retryable, saying the keyboard layout changed
  before key dispatch: Waldo plans the keys on the layout active as the
  action begins, and reads the layout and the keymap again once it has
  checked the window and any field it found. It reads neither after that:
  what follows checks focus once more and, for a paste, the offer. The
  refusal means one of them had changed since the keys were planned, and
  none of the action's keys were sent. Send the action again; it is
  planned on the layout active then. Where the keymap that replaced the
  planned one cannot be used, the refusal is the `unsupported_capability`
  above instead.
- `backend_failure`, marked retryable, saying the active layout is outside
  the layouts of the keymap in use: before planning anything, Waldo read
  the compositor's active layout and found the keymap it holds lacks it,
  and none of the action's keys were sent. They agree again once the
  compositor sends a keymap that holds the active layout, and until it
  does, the action meets the same refusal however often it is sent. Send
  it again after a moment; where the refusal comes back, tell the operator
  what the message says.

### Keys an earlier action holds

**A new keymap lets them up.** Before it takes up a keymap the compositor has
newly sent, Waldo releases every key an earlier `key` action left `pressed`,
and it takes one up as a keyboard action begins and when it reads the keymap
again. So the two `backend_failure` refusals above say that the refused
action's own keys were not sent, not that Waldo sent nothing. After either,
such a key may be up: where the action you send again needs it down, press it
again in the same batch. A keymap taken up as an action begins brings no
refusal by itself: the action is planned on the new keymap and sent with those
keys up, and its receipt can be `executed`. So where an action needs a key
that an earlier batch pressed, press the key in that action's own batch.

**Typing is refused over them.** This refusal is typed text's alone, and comes
from what earlier actions, in this batch or one before it, left the keyboard
holding. Typing presses and releases every key it types with, and plans each
character for a keyboard with no modifier down. So the `virtual_keyboard`
route refuses with `unsupported_capability`, before it sends any key:

- all text, while a `key` action holds a modifier `pressed`, as `shift` or
  `ctrl`, or while a lock an earlier action turned on is still on.
  `Caps_Lock` and `Num_Lock` stay on after their key is released, until it
  is pressed again;
- text typed with a key that a `key` action holds `pressed`, whatever the
  key: typing would release it partway through. Text that needs none of the
  held keys is typed, and they stay down.

The message says which. None of the text arrived: release the key, as
`{"type":"key","key":"shift","state":"released"}` does, or press the lock's
key again, and send the text.

Only typing is refused this way. The `accessibility` route presses no key.
A paste sends its chord with the held key still down, so the application
sees the chord with that key added to it, and `automatic` goes on from this
refusal to a paste where it has not already tried one. So release what
earlier actions hold before a text action by any route, and press it again
afterwards where later actions need it down.

### `indeterminate`: some or all of the text may be in the field

The batch stops there, and `automatic` tries no other route. Look at the field
before sending anything again: `references/clipboard-paste.md`, from *Look at
the destination before sending the text again*, says how, and what it says of
a paste holds for text entered by any route. The receipt's `route` and code
say what happened:

- **`virtual_keyboard` with `focus_changed`**: the window lost the focus while
  the text was being typed, as when a person turns to another window or one
  opens, and Waldo stopped typing. The message says how many of the text's
  characters were sent, and how many of the last of those may have gone to
  another window. Observe, read what the field holds, and type only the rest,
  once the focus is back in the field. Never send the whole text again: its
  start would be there twice.
- **`virtual_keyboard` with any other code**: some of the keys may have
  arrived, and the message does not say how many.
- **`accessibility`**: this is the receipt for every entry into a password
  field, which shows no text to read, for a field that did not show the text
  within two seconds, and for one that did not answer the entry within two
  seconds, which may not have taken it. It is also the receipt, with
  `cancelled`, where the batch was stopped before the field showed the text. An entry that was to replace a selection can
  have removed the selection and not entered the text, and the message says
  so.
- **`clipboard_paste`**: `references/clipboard-paste.md` says what each cause
  means. With `focus_changed` or `stale_accessibility_target` no chord was
  sent, and the paste is `indeterminate` only because the earlier clipboard
  was not put back.
