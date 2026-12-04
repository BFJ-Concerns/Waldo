# Text entered by clipboard paste

`{"type":"text","text":"Waldo 42!","route":"clipboard_paste"}` offers the
text on the desktop's clipboard, sends the focused application the paste
chord, and attempts to restore the previous clipboard offer when it
finishes, including after a failed paste. The receipt reports a restoration
failure. On the live desktop, anything of the operator's that reads the
clipboard at each change, such as a clipboard manager, can take a copy of
the text while it is on offer.

`automatic` can paste too, so this file covers text sent by either route.
`automatic` first tries accessibility text entry. Where that could not run,
it pastes if it could read the focused field, and so can check the paste
afterwards, and otherwise types the text with the keyboard. Whichever of
those two it takes first, it tries the other only where the first refused
before sending anything. A receipt that is `executed` or `indeterminate`
names in `route` the route that acted; a `failed` receipt has no `route`.

A paste's receipt says how far the paste got:

- `executed` means Waldo found the expected value in the focused field and
  restored the previous clipboard offer.
- `failed` means Waldo stopped before it sent the chord, and the receipt's
  error says why: the desktop has no clipboard or keyboard to paste with,
  for instance, or what the clipboard held could not be kept to put back.
  Waldo did not paste the text, so it can be sent again once the cause is
  gone. The same holds when a pre-dispatch error refused the whole Act.
- `failed` with the error code `focus_changed` means focus moved while the
  action ran, to another window or off the field Waldo had read, before the
  clipboard was replaced. Waldo sent nothing and left the clipboard alone,
  and `automatic` tries no other route, since the text would have gone
  wherever focus went. Observe again, put focus back where the text
  belongs, and send the text again: none of it arrived, so this cannot
  enter it twice. Accessibility text entry refuses the same way when its
  element lost focus before the text was set.
- `indeterminate` means the paste or the clipboard restoration could not be
  confirmed. The text may already be in the field. The batch stops there,
  and `automatic` does not go on to type the text.

Waldo reads a field back through accessibility alone. As the action runs,
it finds the element that has focus in the focused window, however focus
got there: a click or a key earlier in the same batch counts, and no
observation taken with `include_accessibility` is needed first. That
element has to be an editable field that lets its text be read. A terminal,
a canvas, a password field and a field whose text would pass 512 characters
give Waldo nothing to read, as does a window with no accessibility tree, so
`clipboard_paste` into one of them comes back `indeterminate` even when the
paste arrived. `automatic` types into them rather than paste, and pastes
with nothing to read back only where the keyboard cannot type the text, as
when the text has a character the keyboard layout lacks.

When the paste times out, the receipt’s `error.message` describes the
missing evidence.

- **Nothing took the text from the clipboard before the deadline.** The
  application did not paste in that time. Where something else reads the
  clipboard at each change, as a clipboard manager on the live desktop does,
  that reader takes the text whatever the application does: this message
  does not come there, and its absence shows nothing.
- **The focused text could not be read back.** Something took the text, and
  Waldo had found no field it could read before the paste, so it had nothing
  to look at afterwards. The message ends with the reason: no element had
  focus, for instance, or the element is not an editable text field, or the
  field would hold more than 512 characters after the paste. One reason
  settles the paste without a look at the field: where the text equals the
  selection it replaces, the field holds the intended text whether or not
  the paste arrived, and there is nothing to send again.
- **The expected text was not confirmed.** Before the paste Waldo read the
  field and worked out the value the paste should leave in it; afterwards it
  did not find exactly that value in that field before the deadline. This
  does not show that the field holds something else, nor that Waldo read the
  field after the paste at all. Focus that moved once the chord was sent, a
  field that stopped being readable or came to hold more than 512
  characters, and an application that changed the text as it took it, as a
  single-line field does in dropping line breaks, all end here, and so does
  a paste that never arrived.

**Look at the destination before sending the text again.** A paste puts its
text at the caret, or in place of the selection, and leaves the rest of the
field alone. Sent again into a field that took the first, it leaves the text
there twice. Read what the field holds from the best evidence there is: its
`text` or `value` in an observation taken with `include_accessibility` true,
the frame, or something the application keeps off the screen, such as a file
it saved. Compare that with what the field held before the paste, where you
know it.

An observation gives only the first 512 characters of a field's `text`.
Where the `text` it gives is 512 characters long, the field may hold more,
and an edit beyond those characters, such as text added at the end of a
long document, leaves `text` reading exactly as it did. That `text` cannot
show the edit absent: read the place of the edit in the frame, or in what
the application keeps off the screen.

What you find decides what to send:

- **The text is there once, where the edit belonged.** The paste arrived.
  Send the actions that were to follow it in a new batch, without the paste.
- **The field is as it was before the paste**, on evidence that reaches the
  place of the edit. The intended edit is absent. Send it again once the
  caret or selection is where the edit belongs. Where the receipt said
  nothing took the text from the clipboard, the application probably does
  not paste on the chord Waldo sent, which is the operator's setting and
  often not the one a terminal pastes on: the `virtual_keyboard` route
  types the text instead.
- **The field changed, but not to what the edit should have left.** The
  field now needs its own correction. Plan that edit from what the field
  holds.
- **Nothing you can read settles it**, as in a password field, which does
  not show its text. What such a field does show is a clue and not proof. A
  field that was empty and now shows as many marks as the text has
  characters fits a paste that arrived, and fits any other text of that
  length as well; some fields show a fixed number of marks, or none. Send
  the text again only in a form that can neither double it nor disturb
  anything else in the field. Replacing the field's whole contents, by
  selecting all of it and pasting over the selection, is that form where the
  edit was to set the whole field: it was empty before the paste, or the
  operator's request is for the field to hold exactly this text. Where the
  edit added to text that has to stay, replacing everything would erase text
  the request did not cover, so it is not yours to do: leave the field as it
  is and tell the operator what you sent, what the receipt said and what you
  could not read. A replacement into a field Waldo cannot read back comes
  back `indeterminate` as well, so do it once, say in your report what is
  still unconfirmed, and ask the operator before a step that a wrong value
  would make costly.
