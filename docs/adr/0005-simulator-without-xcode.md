---
status: proposed
date: 2026-12-24
owner-approved: false
---

# ADR-0005: Run the simulator without any file from Xcode

## Context

Apple offers the iOS simulator runtime as a separate download. `xsim` also needs
Xcode today, because six things come from it: the screen library SimFramebuffer
(the Mac side and the iOS side), the touch and key library SimulatorHID, the
CoreSimulator version text, the device descriptions, and the iPhoneSimulator SDK
(only to build the image). So a person who only wants to run a finished app has
to download several gigabytes and sign in with an Apple account first.

Using Apple's libraries also ties `xsim` to one build of Xcode. Two adapters check
exact image UUIDs and code offsets and stop when Apple changes a build.

## Decisions

1. **Replace the parts one at a time, with our own code.** The order is the device
   descriptions and version text, the screen library, the touch library, and last
   the SDK. Each step works with Apple's remaining parts.
2. **Replace both ends of a connection together.** iOS defines the functions that
   it calls in the library. The messages behind them are private to the library
   and its server. Both are ours, so they use our own small message format
   (`adapters/display/screen_protocol.h` and `input_protocol.h`) and a version
   number, not Apple's.
3. **Offer the full set of functions.** iOS looks up every function by name and
   stops when one is missing. All of them exist. The ones that nothing uses yet
   report that they did nothing, and the source marks them "Not yet".
4. **Take facts from public sources only.** Screen sizes, model names and board
   names come from Apple's published specifications and firmware lists. No Xcode
   property list is copied, and no Apple file is stored here or in a release.
5. **Keep Apple's path until ours passes the same checks.** A runtime that has our
   library and our server uses them. A runtime prepared by an older `xsim` keeps
   using Apple's.
6. **Say in the image whether Xcode is needed.** An image that can prepare a runtime
   from the DMG alone has the label `io.stackflip.xsim.xcode=optional`. With an
   older one, preparation stops before it unpacks anything and asks for Xcode.

7. **Compile the app helper with Darling's headers.** `xsim-appctl` was the only
   part of the image that needed the iPhoneSimulator SDK. Darling's source has the
   headers, and a list in our source names the functions of iOS that it links to.
   The machine code is the same as with Apple's SDK.

## Consequences

- Running an installed app will need only Apple's runtime download. Building apps
  still needs Xcode, because the SDK is part of it.
- The adapters that check exact builds of Apple's screen library can go once no
  supported runtime uses Apple's path.
- `xsim` now has to follow changes in the functions that iOS calls. A test holds
  the list, and a new runtime has to be checked against it.
