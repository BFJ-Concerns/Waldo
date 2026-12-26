---
description: What an agent's question about your desktop or your accounts covers, how long each answer lasts, and how to take it back
---

# Giving an agent permission

An agent that uses Waldo works on a private desktop of its own, and needs no
permission for that. Unless you have [already told it that it
may](#saying-yes-in-your-own-words), it asks you before it uses either of two
things of yours:

- **your desktop**, with everything open on it, windows you are signed in to
  included, or
- **your saved passwords and accounts**, which is signing in as you, opening a
  program with your own profile, and using an account of yours that is already
  signed in on a private desktop.

You can say no to either. The agent leaves that alone, does what it can
without it, and tells you what it could not do. To keep it out of the accounts
already signed in on your desktop, say no to your desktop.

## What a yes covers

A yes to your desktop is for all of it. The agent can see everything open
there, windows you are signed in to included, and can use any of it with your
pointer, keyboard and clipboard. The pictures it takes go to the service your
agent uses.

A yes to your passwords and accounts is for all of them, on the agent's
private desktop as on yours. It lets the agent sign in as you, have a password
manager fill in a login, or start a program with your own profile.

It also lets the agent use an account that is already signed in on a private
desktop, such as one you had an agent sign in to and leave open. Once that yes
has ended, the agent asks again before it uses the account, and so does any other
agent that comes to that desktop, unless you tell it to use that one. The account
stays signed in until the program signs out or the desktop ends, and
`waldo end-desktop` ends one.

The two are separate. An agent allowed to use your desktop can use what is
already open and signed in there, even if you say no to your passwords and
accounts. Signing in to anything else, or using a saved password, takes a yes to
those as well. An agent that knows from the start that it needs both can ask for
both in one question.

## What each answer does

| Your answer | What happens |
| --- | --- |
| Yes | Holds until you quit the app the agent runs in, or tell the agent to stop. |
| Always | You are not asked for this again on this computer, by any agent that uses Waldo, until you [take it back](#see-or-take-back-what-you-allowed). Telling an agent to stop does not end it. |
| No | You are not asked again while Waldo's server keeps running, which is usually until you quit the app. If you change your mind sooner, tell the agent. |
| Closing the question | Counts as a no for now. The question comes back if the agent tries again. |

A yes can outlast the conversation you gave it in, because many apps keep
Waldo running from one conversation to the next. Once you have quit the app an
agent asks again, even in a conversation you resume.

An app can also restart Waldo's server while it stays open. That ends a yes
and a no alike, so an agent can ask you again sooner than you expect.

With always, your screen may be sent to the service of whichever agent you
use, with no question first.

## How the question looks in your app

- **Claude Code** shows Waldo's question, with an optional box to tick for
  always. Where the question is about your desktop and your accounts together,
  each has a box of its own.
- **The Codex CLI** shows Waldo's question, with "Always allow" among the
  answers. Where the question is about your desktop and your accounts together,
  that covers both.
- **The Antigravity CLI** asks "Do you want to proceed?" and names Waldo's
  tool, without saying how much a yes covers. It covers as much as it does
  elsewhere: your whole desktop, or all your passwords and accounts. Its two
  choices that say "always allow" don't last: the app doesn't tell Waldo that you
  picked one, so you are asked again once you have quit it. To allow it always,
  tell the agent "always". Waldo has the agent remind you of this after you say
  yes.
- **Other apps** may show the question, or leave the agent to ask you in the
  conversation.

In any app you can also tell the agent "always" in the conversation, before it
asks or after.

> [!WARNING]
> The Codex CLI and the Antigravity CLI answer yes for you when you run them
> with their approvals bypassed. An agent there can use your desktop without
> your seeing a question.

## Saying yes in your own words

Tell the agent that it may, and your app doesn't ask you. It can be in the
request or later in the conversation:

- "You may use my desktop for this" holds as long as a yes in the app does. So
  it covers your whole desktop, and ends when you quit the app.
- "You can always use my desktop" lets in every agent that uses Waldo on this
  computer, in this session and every later one, until you
  [take it back](#see-or-take-back-what-you-allowed).
- "You may use my passwords and accounts" covers all of them.

A request that only gives the agent a job isn't a yes, even where the job is
plainly on your desktop, as in "finish the letter I have open". Your app asks
you then. An app that can't show Waldo's question leaves it to the agent, which
asks you in the conversation.

Only what you say in the conversation counts. A line in a file the agent reads
at the start, such as `CLAUDE.md`, isn't a yes: to allow your desktop for good
without saying so, run `waldo permission live-desktop always`. Once you have
said no, or told the agent to stop where you had not said always, only something
you say after that can be a yes.

If you tell the agent to use your own browser or a particular login, as in
"look it up in my browser" or "sign in to the wiki with my saved password", it
takes that as a yes for that browser or login, this once. It asks before it uses
any other, even one you mentioned without telling it to use it. Where the
browser is already open on your desktop, the agent needs a yes to the desktop as
well.

A yes to one named login that the agent asks you about in the conversation is
for that login alone too. It asks again before it uses another.

To let an agent use your desktop while you are away, say in the request that it
may, or allow every agent beforehand with
`waldo permission live-desktop always`. A request that only gives the job won't
do, because nobody is there to answer the question.

If the job also needs a login or a saved password, that takes a yes of its own.
Tell the agent in the request which login to use, or that it may use your
passwords and accounts, or run `waldo permission accounts always` beforehand.
[See or take back what you allowed](#see-or-take-back-what-you-allowed) says how
to go back to being asked.

## See or take back what you allowed

To stop an agent, tell it to stop, or quit the app it runs in. That ends a yes
you gave it, and it asks you before it goes on another time. An always stands:
the agent stops what it is doing, and it or any other can use your desktop for
the next thing you ask of it.

If the agent is in the middle of something,
[Taking back control](../README.md#taking-back-control) says how to interrupt
it. Interrupting it does not end a yes, so tell it to stop as well if you want to
be asked again.

To take back an always, tell an agent that it may no longer use your desktop, or
your passwords and accounts, as in "you may not use my desktop any more". That
ends it for every agent on this computer, including any working on its own.

You can do the same yourself. To see what every agent may do without asking, and
to go back to being asked:

```sh
waldo permission
waldo permission live-desktop ask
waldo permission accounts ask
```

The command applies to every agent that uses Waldo on this computer, whichever
shell you run it in, and holds from an agent's next request. It does not end a
plain yes, which holds until you quit the app or tell the agent to stop. Put
`always` in place of `ask` to allow something for good.

If you have installed Waldo more than once with different configuration
directories, each installation keeps permissions of its own. Run the `waldo` of
the one you mean.

If your shell cannot find `waldo`, it is in `~/.cargo/bin` unless you
installed it elsewhere.

## What Waldo can and cannot hold an agent to

For your desktop, Waldo refuses the agent's requests until there is a yes. It
cannot tell when an agent uses a saved password, signs in as you or uses an
account already signed in on a private desktop, so there it relies on the agent
to ask. It can't read your conversation either, so it relies
on the agent to report what you said there: that it may, or that it no longer
may. To report a yes, the agent has to quote your words and say whether they
give permission or only give it a job. If you doubt that it has told Waldo to
stop, quit its app.

Neither is a defence against an agent that sets out to get round it. The
`waldo` command, for one, asks nobody: it is there for you, and an agent that
can run commands can run it too. Waldo's guidance tells the agent to get your
yes first.
