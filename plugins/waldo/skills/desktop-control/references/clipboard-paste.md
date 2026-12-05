# Text entered by clipboard paste

`{"type":"text","text":"Waldo 42!","route":"clipboard_paste"}` offers the
text on the desktop's clipboard, sends the focused application the paste
chord, and when it finishes, failed or not, puts back what the clipboard
held before. It puts it back only while the clipboard still holds the
paste's own offer: where another program took the clipboard in the
meantime, that program's contents stay, and the receipt says nothing of
it. So a clipboard that was empty before the paste is emptied again only
where the paste's offer is still there. A restoration that fails makes the
receipt `indeterminate`. On the live desktop, anything of the operator's
that reads the clipboard at each change, such as a clipboard manager, can
take a copy of the text while it is on offer.

What Waldo puts back it serves itself, from `waldod`, so it lasts only while
`waldod` runs: once the service stops or restarts, as it does on an upgrade,
the clipboard holds nothing unless a clipboard manager kept a copy.

`automatic` can paste too, so this file covers a paste sent by either
route. `references/text-entry.md` says when `automatic` pastes, how Waldo
finds the field the text goes into, and what the other routes check. A
`failed` receipt names no `route`.

A paste's receipt says how far the paste got:

- `executed` means Waldo found the expected value in the focused field and
  put back what the clipboard held before, or left the clipboard to a
  program that took it after the chord.
- `failed` means Waldo stopped before it sent the chord, and the receipt's
  error says why: the desktop has no clipboard or keyboard to paste with,
  for instance, or what the clipboard held could not be kept to put back,
  or another program took the clipboard after Waldo read it. Where Waldo
  has seen a program take it before the chord, that program keeps it, and
  the error is `backend_failure`, marked retryable. Waldo's last look
  before the chord asks the compositor nothing, so a takeover it has not
  yet been told of is followed by the chord, and the application may have
  pasted that program's contents. The receipt is then not `failed`. It is
  `indeterminate`, or `executed` where something had taken the paste's
  text from the clipboard and the field then read back as the paste should
  have left it, as when the program that took the clipboard is a clipboard
  manager offering the same text. After a `failed` receipt Waldo did not paste the
  text, so it can be sent again
  once the cause is gone. The same holds when a pre-dispatch error refused
  the whole Act, which ran no route at all. Where `automatic` took the
  paste as its first route, a paste refused this way is not its answer: it
  goes on to the virtual keyboard, and the receipt is that route's. Where
  it came to the paste because the keyboard had already refused, as for a
  character the layout cannot produce in a field Waldo cannot read, the
  paste's refusal is the receipt.
- `failed` with the error code `focus_changed` or
  `stale_accessibility_target` is a refusal over where focus was: Waldo
  sent no chord. `references/text-entry.md` says what each code means,
  which routes refuse this way, when the refusal comes after the text was
  on offer, and what to do next.
- `indeterminate` means the paste or the clipboard restoration could not be
  confirmed. The text may already be in the field. The batch stops there.

**When the clipboard is not put back during the paste.** A Stop that
interrupts a paste once its text is on offer leaves putting the
clipboard back to the end of the lease, which the Stop brings on, and the
paste's receipt is `indeterminate`. As the lease ends Waldo puts the earlier
clipboard back while the paste's offer is still there, and leaves it to a
program that took it. A `clipboard_preserve` guard the lease still holds is
then put back whatever the clipboard holds, as `references/action-shapes.md`
says.

Where Waldo cannot then show that the clipboard is still its own, it puts
nothing back, because that could replace what another program has put
there. It withdraws the paste's offer instead, by closing the connection it
served the offer from, which leaves alone what another program has put on
the clipboard. Waldo discards what it had saved to put back, and discards
as well any clipboard a `clipboard_preserve` was keeping for the lease.
The next lease can write to the clipboard and preserve it again.

The Stop's `cleanup_limitation` says that the earlier clipboard was not put
back and what was discarded. It does not show what the clipboard holds
now. Waldo closes its connection and does not wait for the compositor to
drop the offer, nor read the clipboard afterwards: a clipboard that still
held the offer should come to hold nothing, and the Stop can return before
it does. Where the limitation also names a failure to withdraw the
temporary offer, the connection could not be closed, and the pasted text
may still be on the clipboard. So tell the operator what the limitation
says, that what the clipboard held before the paste was not put back, and
that Waldo tried to take the pasted text off the clipboard without
confirming that it had gone. Do not report the clipboard as empty.

A restoration during the paste fails in one of two ways. Where it stopped
before Waldo asked the compositor for the clipboard, as when Waldo could
not check that the clipboard was still the paste's own, Waldo tries it
again as the lease ends. Where Waldo had asked for the clipboard and the
compositor did not acknowledge it, or where the part of Waldo that serves
the paste's offer has ended, so that nothing can show whose the clipboard
is, Waldo withdraws the paste's offer at once and makes no second try: as
the lease ends it reports the earlier clipboard as not put back and
discards what it had saved, as above. Either way clipboard writes, pastes
and `clipboard_preserve` are then refused with `unsupported_capability`,
and a Query shows `capabilities.clipboard` unavailable, with the reason in
its `limitation`. `automatic` text types instead where the paste would
have been its first route, and where it comes to the paste after the
keyboard refused, that refusal of the paste is its receipt.

The refusals end with the lease. They end sooner where the lease holds a
`clipboard_preserve` guard and a `clipboard_restore` of it succeeds: the
guard's snapshot is then on the clipboard, Waldo drops what the paste had
saved to put back, and nothing of the paste is left to report as the lease
ends. `clipboard_keep` does not do this: it is refused like a write.

Waldo reads a field back through accessibility alone, in the element it
found with focus as the action ran. That element has to be an editable
field that lets its text be read. A terminal, a canvas, a password field
and a field whose text would pass 512 characters give Waldo nothing to
read, as does a window with no accessibility tree, so `clipboard_paste`
into one of them comes back `indeterminate` even when the paste arrived.
`automatic` pastes with nothing to read back only where no other route
could enter the text, as when the text has a character the keyboard layout
lacks.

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
  needs no resend: the text equals the selection it replaces. Waldo read
  that selection before it sent the chord, and nothing after it. Unless
  something moved the selection in between, the field holds the intended
  text whether or not the paste arrived, and a look at the field shows
  whether it does.
- **The expected text was not confirmed.** Before the paste Waldo read the
  field and worked out the value the paste should leave in it; afterwards it
  did not find exactly that value in that field before the deadline. This
  does not show that the field holds something else, nor that Waldo read the
  field after the paste at all. Focus that moved once the chord was sent, a
  field that stopped being readable or came to hold more than 512
  characters, and an application that changed the text as it took it, as a
  single-line field does in dropping line breaks, all end here, and so does
  a paste that never arrived.

**Look at the destination before sending the text again.** Text sent again
into a field that took it the first time is there twice. Read what the
field holds from the best evidence there is: its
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
