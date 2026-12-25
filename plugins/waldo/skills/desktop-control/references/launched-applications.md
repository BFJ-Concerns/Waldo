# Applications you launch: windows, home, X11, WebGL and shared instances

## The program's window

A launched program's window appears in Query's `windows` once the program
has opened it. Find it by what the launch changed: Query the windows before
launching and again after, and take the entry that is new and whose
`application_id` and `title` fit the program. On a private desktop every
window comes from a program you launched into it, so the new entry is a
window of yours, though not always of the program you just launched: a
program launched earlier can open a window meanwhile, and a second launch
of an application that keeps one instance opens its window in the first
(*Applications that keep one instance per profile*). The window points you
to a process you recorded, and the ownership rule under *Applications you
launch* in `SKILL.md` still goes by that record. On the live desktop a new
window may equally be the operator's, and its appearing proves nothing:
where `application_id` and `title` do not tell yours from one of theirs,
the window is not established as yours.

Do not look for the window by its `pid`. That names the process holding the
window's connection to the compositor, which is not always the process you
launched:

- A program that draws through Wayland normally holds that connection
  itself, so its window's `pid` is the identifier you kept.
- An X11 program never does. Niri serves a desktop's X11 programs through
  one process, which holds the connection for all of them, so every X11
  window on that desktop carries that one process's `pid`, whichever program
  drew it, and none carries yours. That process serves every X11 window on
  the desktop — on the live desktop the operator's as well — and all of
  them close if it stops.

So a Query in which no window has your identifier does not show that the
launch failed.

## When a new window can be acted on

A new window usually takes the keyboard focus a moment after it opens,
and the compositor may leave focus where it was. Until the new window has
it, keys and text go to the window that had focus before. Waldo
checks the focused window against the one the cited observation recorded,
so an observation taken after the window opened and before focus moved
does not protect a batch: the batch runs, and its keys and text reach the
earlier window. Nothing refuses that, so wait until a Query shows the new
window `focused`, then observe and act. To work in it by its elements alone
you need neither wait for focus nor give it: name the window in
`accessibility_window`, as `references/accessibility-elements.md` describes,
and those actions run wherever focus goes. Otherwise, where focus moves to
another window after you observed, a pointer, key, text, accessibility or
clipboard action is refused `focus_changed`: the whole Act before anything
runs where the move came first, or that action's receipt where it came
while the batch ran, the earlier actions' receipts standing. Observe again
and plan from the new observation.

## Which window an output shows

- **On a private desktop** a new window fills the output. Each further one
  does the same beside the last, so the output shows one of them at a time:
  the newest when it opens, then whichever was focused last. The others are
  still open and still in Query's `windows`, but an observation of the
  output does not show them. Bring one into view with the window `focus`
  action, and when a task needs two in view together, give each a share of
  the output's width with `set_size`, whose shape is in
  `references/action-shapes.md`; either way observe again before
  acting. A window its application gives a fixed size, as dialogs usually
  are, opens at that size over the others instead.
- **On the live desktop** Niri opens a new window at a preset column width,
  often half the output. When a window is too narrow for the task — a page
  falling back to its narrow layout, a dialog cut off — widen it before
  working in it with the `set_size` window operation, to at most the
  output's logical size, then observe again: the geometry changed.

## The program's home directory

The home `SKILL.md` describes is one directory for the whole desktop, shared
by every program launched into it. `XDG_CONFIG_HOME`, `XDG_DATA_HOME`,
`XDG_CACHE_HOME` and `XDG_STATE_HOME` are removed from the program's
environment, so its settings, data, cache and state lie under that home too.
Its working directory is still your shell's. `waldo launch <desktop_id> --
printenv HOME` prints the home's path. In applying the rules `SKILL.md` gives:

- **Opening the operator's files.** To the program `~` means that home, as
  does Home in a file manager or a file dialog, and either may open on it.
  Give the operator's files by their full paths, on the command line or
  typed into the dialog.
- **Saving.** Where a save dialog starts is the application's choice — that
  home, a usual place under it such as Downloads, or your shell's working
  directory — and the desktop can end before the task does. Save to the
  directory the task names, or one you recorded for the task's output, and
  confirm from the shell that the file is there.
- **Settings and logins.** The application starts as on a first run, then with
  whatever earlier launches into the desktop left in the home. Waldo also
  gives the program the desktop's own display, compositor and session bus,
  removes the variables that would reach another session's, sets
  `XDG_RUNTIME_DIR` to a directory of the desktop's own, where the program
  finds none of the sockets the operator's session keeps in its own, and
  removes Chrome's `CHROME_CONFIG_HOME` and `CHROME_USER_DATA_DIR`. It also
  sets and removes a few that decide how a program draws. Every other variable
  your shell exports reaches the program unchanged. One naming the
  application's own profile or configuration therefore points it at the
  operator's. Where the task needs the operator's settings or logins, that, or
  an option on its command line, is a way to give them, though an application
  that keeps one instance per profile may already be running on theirs (*At a
  profile of the operator's*). Pointing it at a profile of theirs, or at
  anything that holds a login, uses their accounts. Unless their request
  itself hands you that browser, profile or login, report to `permission`
  first what they have said that allows it or, where they have said nothing
  that does, call it with `{"needed":["accounts"]}`. Where the task does not
  need them, or you have no yes, launch with the variable removed, as in
  `waldo launch <desktop_id> -- env -u <variable> <program>`. A task that needs
  the operator's settings or logins in an application that cannot be given them
  this way is one your private desktop cannot serve, which
  `references/private-desktop-cannot-serve.md` covers.
- **Google Chrome's terms of service.** Chrome shows them before its first
  page on every private desktop, unless the operator has already been through
  them in their own Chrome. Accepting them is the operator's to do. Use
  another browser where there is one and the task does not call for Chrome.
  Otherwise ask them in the conversation whether you may accept the terms for
  them, and accept only once they have said so.

## X11 programs

Every private desktop runs Wayland applications. It runs X11 applications as
well where the machine has what Niri needs to serve them, and
`capabilities.x11` in a Query of that private desktop says which. The
capability belongs to the desktop queried: the live desktop's Query does
not answer for a private one, nor a private one's for the live desktop.
Read it before launching a program you know to be X11-only, and when a
launched program exits at once because it cannot open a display:

- With `available` true, `waldo launch` gives the program the private
  desktop's own X display, and an X11 program is launched like any other.
- With `available` false, `limitation` says what the machine lacks and the
  launch offers no X display. A program that can run on Wayland still runs
  there: most choose Wayland themselves when no X display is offered, and
  one that defaults to X11 usually has an option for its Wayland backend
  (`--ozone-platform=wayland` for Electron and Chromium applications). A
  program with no Wayland support finds no display it can use, and most
  exit at start saying so; it never opens on the live desktop. A task that needs such a program is one your private
  desktop cannot serve, which
  `references/private-desktop-cannot-serve.md` covers.

## Pages and applications that draw with WebGL

On a private desktop Chrome, Brave and every other program built on Chromium,
Electron applications included, have no WebGL. What is drawn with it, as many
maps, charts and design tools are, shows as an empty space or an error saying
that WebGL is missing. Waiting or reloading does not fill it, and it is no
sign that the page itself is broken.

Firefox has WebGL there, so open the page in Firefox where the task allows.
Where it does not, as in an Electron application, tell the operator what does
not show and why. If the task cannot be done without it, it is one your
private desktop cannot serve, which
`references/private-desktop-cannot-serve.md` covers.

Do not start the browser or application with a flag that turns WebGL on in
software, such as `--enable-unsafe-swiftshader`: it loosens the program's
protection against the pages it opens.

## Applications that keep one instance per profile

An application that keeps one instance per profile, as browsers do, hands a
launch to an instance already running on that profile and opens nothing of
its own: the process you started exits at once, reporting success.

Launched with `waldo launch` at no profile of theirs, it finds the
operator's running instance neither by its profile, which lies under the
desktop's home, nor on the session bus, which is the desktop's own, so it
starts an instance of its own on your desktop and needs no profile directory
made for it. A second launch of it into the same desktop joins the first. An
application that finds its instance some other way may still reach the
operator's: when a launch exits at once reporting success and no window of
it appears on your desktop, an instance elsewhere most likely took it, and
that instance is not yours. A launch that exits at once with a failure shows
neither that the program opened nothing nor that it left nothing running:
Query the desktop's windows, and look for processes of the program, before
you launch it again.

### At a profile of the operator's

A launch is at a profile of the operator's where its command line names that
profile, where a variable that reaches the program does, or where the command
is a script that does either, as the one that opens their browser may be. A
plain command given to `waldo launch` is not: it looks under the desktop's own
home and starts a fresh profile there. Started from your shell without
`waldo launch`, it finds theirs.

Where a copy is already running on that profile, as their browser may be on
their live desktop, it takes the launch and opens it in front of them, a
browser as a new tab, even where you launched with `waldo launch` onto your
private desktop. Any application that keeps one instance per profile does so.
Their handing you the browser is a yes to use it, not to do that on their
desktop.

So before such a launch find out from the shell, which needs no permission,
whether the application is already running on that profile. Where the command
is a script, read which program and profile it opens, then look for a process
of that program using that profile. A lock left in the profile directory does
not settle it, since it can outlive the program that made it.

- **It is running, or you cannot tell**: report to `permission` what they have
  said that allows you their live desktop or, where they have said nothing that
  does, call it with `{"needed":["live_desktop"]}`. Launch only once a yes
  stands. Then work where it opened. A tab you opened in their running browser
  is yours to close, and the browser stays theirs.
- **It is not running**: launch it with `waldo launch` in a way that names the
  profile, as above, and it runs on your private desktop with their profile.
