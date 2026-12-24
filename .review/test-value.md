---
title: Test Value and Level
relevance: Changes that add or alter automated tests, or that change which tests the gate runs
---
Whether each test is worth keeping and sits at the right level.

A test earns its place when it would catch a real regression in behaviour
someone can observe, and is the cheapest honest way to catch it. A test
that does neither still costs something: it lengthens a gate that already
has a time limit, it breaks on harmless refactors, and it reads as coverage
while protecting nothing.

## What good looks like

- The evidence comes from outside Waldo. A test of what an action did
  checks what the application actually received, or what the desktop now
  shows, and does not take Waldo's own receipt as proof.
- A regression in the thing under test makes the assertion fail, and a
  harmless refactor does not.
- The test sits at the cheapest level that can show the behaviour. Protocol
  and controller logic is proven with fakes for the desktop backends.
  Behaviour that only exists when a real compositor, bus or application
  takes part is proven on a private desktop or in a live session, against a
  fixture application.
- A test that holds the sources or the documents to a rule is a deliberate
  guard: that every setting is documented, that every example in the skill
  decodes through the protocol's types, that a cleanup has one caller. It
  asserts something a compiler cannot, and is not a finding here.

## What to flag

- A test that takes Waldo's word for it. It asserts on the receipt or the
  result Waldo returned where the claim is about what the application or
  the desktop did, so it passes when the action reported success and
  nothing happened.
- A test the gate never runs. Cargo ignores the tests that need a desktop,
  and the gate runs them one by one, by name. An ignored test that the gate
  does not name cannot fail anything. The live clipboard tests are kept
  outside the gate on purpose and are not this.
- An over-faked test. So much is replaced that the assertion can only
  confirm what the fakes were scripted to return, and none of the code
  under test decides whether it passes.
- A test that cannot meaningfully fail: a tautological assertion, "it did
  not panic" where a returned value should have been checked, or an
  assertion on a constant the test itself defined.
- A deletion-only test. Its whole purpose is to assert that something no
  longer exists: a removed field, variant or code path. The compiler and
  the behavioural tests that remain already enforce this.
- Fragmented tests that should be one. Several near-identical tests each
  rebuild the same scaffolding to assert one slice of a single flow, where
  one test through the real path would be more honest and break less
  often. Name the suite that is its natural home.
- A redundant test. It covers exactly what another test already covers and
  would catch no failure the other would miss. On a desktop this also costs
  gate time that is limited.

## Out of scope

- Whether the code under test is correct.
- Whether code that has no test should have one.
- How tests are named, formatted or placed in files.
- Flakiness, timing and gaps in the test infrastructure.

## Severity

A test that reads as proof and verifies nothing is the serious case,
because it misleads a reader about what is protected: one that takes
Waldo's word, one the gate never runs, one that only exercises its fakes. A
deletion-only or redundant test costs upkeep and gate time and nothing
more: it sits at the bottom of the scale unless it hides a real gap in
coverage.
