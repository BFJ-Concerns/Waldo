# Applications you launch: home, X11, shared instances and windows

## The program's home directory

A program launched with `waldo launch` has a home directory of its own, not
the operator's. Its `HOME` is a directory made for that desktop: empty when
the desktop starts, shared by every program launched into it, and deleted
when the desktop ends. `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_CACHE_HOME`
and `XDG_STATE_HOME` are removed from its environment, so its settings,
data, cache and state lie under that home too. Its working directory is
still your shell's. `waldo launch <desktop_id> -- printenv HOME` prints the
home's path. Three things follow:

- **The operator's files are not under the program's home.** To the program
  `~` means that home, as does Home in a file manager or a file dialog, and
  either may open on it. Reach the operator's files by their full paths, on
  the command line or typed into the dialog.
- **What must outlast the desktop is saved outside that home.** Where a save
  dialog starts is the application's choice — that home, a usual place under
  it such as Downloads, or your shell's working directory — and a file saved
  under the home is deleted with the desktop, which can end before the task
  does. Save by full path to a directory outside it — the one the task
  names, or one you recorded for the task's output — and confirm from the
  shell that the file is there.
- **The application starts without the operator's settings, profiles or
  logins**: as on a first run, then with whatever earlier launches into the
  desktop left in the home. Any other variable your shell exports reaches
  the program unchanged, so one naming the application's own profile or
  configuration still points it there. A task that needs the operator's
  settings or logins in the application is one your private desktop cannot
  serve, which `references/private-desktop-cannot-serve.md` covers.

## X11 programs

Every private desktop runs Wayland applications. It runs X11 applications as
well where the machine has what Niri needs to serve them, and
`capabilities.x11` in a Query of that private desktop says which. The
capability belongs to the desktop queried: the live desktop's Query does
not answer for a private one, nor a private one's for the live desktop.
Read it before launching a program you know to be X11-only, and when a
launched program exits at once because it cannot open a display:

- With `available` true, `waldo launch` gives the program the private
  desktop's own X display. An X11 program is launched like any other;
  Query lists its windows under a `pid` that is not the program's, as
  *The program's window* describes.
- With `available` false, `limitation` says what the machine lacks and the
  launch offers no X display. A program that can run on Wayland still runs
  there: most choose Wayland themselves when no X display is offered, and
  one that defaults to X11 usually has an option for its Wayland backend
  (`--ozone-platform=wayland` for Electron and Chromium applications). A
  program with no Wayland support exits at start; it never opens on the
  live desktop. A task that needs such a program is one your private
  desktop cannot serve, which
  `references/private-desktop-cannot-serve.md` covers.

## Applications that keep one instance per profile

An application that keeps one instance per profile, as browsers do, hands a
launch to an instance already running on that profile and opens nothing of
its own: the process you started exits at once, reporting success.

- **Launched with `waldo launch`**, it finds the operator's running instance
  neither by its profile, which lies under the desktop's home, nor on the
  session bus, which is the desktop's own, so it starts an instance of its
  own on your desktop and needs no profile directory made for it. A second
  launch of it into the same desktop joins the first. Given the operator's
  home or profile directory instead, it hands the launch to their instance,
  which opens it on the live desktop in front of them. An application that
  finds its instance some other way may still do that: when a launch exits
  at once reporting success and no window of it appears on your desktop, an
  instance elsewhere most likely took it, and that instance is not yours. A
  launch that exits at once with a failure did not start.
- **On the live desktop**, give it a profile directory created for the
  task, so the launch does not land in the operator's running instance.

## The program's window

A launched program's window appears in Query's `windows` once the program
has opened it. An entry's `application_id` and `title` come from the program,
and its `pid` names the process that holds the window's connection to the
compositor, which is not always the process you launched:

- A program that draws through Wayland normally holds that connection
  itself, so its window is the entry whose `pid` is the identifier you kept.
- An X11 program never does. Niri serves a desktop's X11 programs through
  one process, which holds the connection for all of them, so every X11
  window on that desktop carries that one process's `pid`, whichever program
  drew it, and none carries yours.

So a Query in which no window has your identifier does not show that the
launch failed. Match the window by what the launch changed: Query the
windows before launching and again after, and take the entry that is new
and whose `application_id` and `title` fit the program. On a private desktop
every window comes from a program launched into it, so the new entry is that
program's window. On the live desktop a new window may equally be the
operator's, and its appearing proves nothing: where `application_id` and
`title` do not tell yours from one of theirs, the window is not established
as yours, which the ownership rule under *Applications you launch* in
`SKILL.md` covers.

The identifier you kept stays the program's identity whatever its window
reports: it is the `pid` a `process_exited` predicate names and the process
you shut down when the task ends. A window's `pid` never stands in for it.
For an X11 window that process serves every X11 window on the desktop — on
the live desktop the operator's as well — and all of them close if it stops.
