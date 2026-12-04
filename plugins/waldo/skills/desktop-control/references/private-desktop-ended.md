# When your private desktop ends

A private desktop can end while the task still needs it: its compositor can
stop, the operator can end it, or Waldo ends it after a long time unused.
Everything launched in it ends with it.

For your requests it has ended from the moment Waldo begins closing it, not
from the moment the closing is finished. From then no request reaches it,
Query's `desktops` no longer lists it, and the next request naming `private`
starts a new desktop, which can be answering while Waldo is still releasing
the old one's lease and ending its processes. You find out in one of two
ways.

- **A refusal.** A desktop whose compositor has stopped is not closed at
  once: Waldo looks for stopped desktops about every half minute and begins
  closing each one it finds. Until that begins, a request naming `private`
  fails with `unknown_desktop`, marked retryable, saying "your private
  desktop N has ended"; one sent just as the compositor stops may fail with
  a retryable `backend_failure` instead. Repeat the request every several
  seconds. The refusal stops as soon as the closing has begun, so it seldom
  lasts longer than that half minute, and a closing that is slow to finish
  does not prolong it. A refusal that has lasted a couple of minutes means
  the closing has not begun: tell the operator what Waldo reported. They
  can begin it from their shell with `waldo end-desktop <desktop_id>`. That
  command answers `unknown_desktop` for a desktop whose closing has already
  begun, by Waldo's own check or by an earlier command, so that answer
  means the desktop has ended, not that ending it failed: repeat your
  request.
- **A different `desktop_id`, and no refusal.** A desktop whose closing
  began between two of your requests is not announced. The next request
  naming `private` starts a new, empty desktop and succeeds, and an Act
  citing an observation of the old desktop fails with `stale_observation`,
  as ordinary staleness does. The `desktop_id` is the only sign, so keep
  the one you are working on and compare it with the `desktop_id` of every
  Query result and observation of `private`. When it differs, look for the
  old one in Query's `desktops`. Listed, it is still there and it was your
  connection that was replaced: *Naming the desktop* in `SKILL.md` says how
  to return to it. Absent, it has ended.

Once the old desktop has ended, the desktop that answers `private` is a new,
empty one, and nothing carries over. The applications, windows and unsaved
input of the old desktop are gone, with every file saved under its home
(`references/launched-applications.md`), and its observations and
identifiers mean nothing on the new one. Waldo ends every process launched
in a desktop it closes, so drop those processes from your launch record and do not signal
them, now or at clean-up: a process identifier you recorded may by then
belong to another program. The files and directories you recorded are still
yours to delete. Query the new desktop, launch the applications again with
its `desktop_id`, and redo the work that existed only in the old one.

Because the new desktop can answer before Waldo has finished ending the old
one's processes, one of them may for a short while still hold something that
lies outside the desktop, such as a network port or a lock on a file. Waldo
is ending it. If an application you launch again fails on something the old
one held, wait several seconds and launch it again.

One kind of step is not simply redone: an act that would happen a second
time if repeated — a form submitted, a message sent, an order placed — and
that was in flight when the desktop ended, so that nothing reached you
showing whether it took effect. Look first for evidence the desktop's end
did not destroy: a file, the application's own record once it is open
again, a confirmation the service sent. Where that settles it, go on from
what it shows. Where it does not, leave the act unrepeated, tell the
operator what you sent and that you cannot tell whether it took effect, ask
whether to send it again, and wait for their answer; telling them and going
straight on is not asking. The exception is a request of theirs that
already says what to do when an outcome cannot be known.

A desktop ending does not move the task to the live desktop: the new private
desktop serves it as the old one did.
