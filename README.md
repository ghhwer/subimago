# Subimago

A zero-dependency Linux that boots inside WebAssembly, does real work, and is gone.

## The name

Mayflies are the only insects that grow wings **twice**. The first winged stage — the
*subimago* — is unique to the order Ephemeroptera: it can fly, but it moults one final
time before reaching its adult form. Both winged stages are short-lived.

That's the shape of this project. A machine that gets all the way to being genuinely
useful, and then evaporates.

## What it is

Subimago is an ephemeral Linux environment that runs entirely in a WebAssembly sandbox.

- **Zero dependencies.** Nothing to install, no daemon, no host toolchain, no network
  round-trip to become usable. If it runs WebAssembly, it runs Subimago.
- **A real system.** A Linux kernel and userland that can actually compile, run and
  install software — not a simulated shell, not a curated set of toys with escape hatches.
- **Ephemeral by design.** Instances are meant to be created, used and discarded without
  ceremony. State doesn't outlive the session unless you deliberately make it.

## Design goals

- **Boot fast enough to feel disposable.** If spinning one up isn't cheaper than thinking
  about whether you should, the ephemerality is a gimmick.
- **Real software support.** The measure of success is running an ordinary program that
  was never built with Subimago in mind, without patching it first.
- **Hermetic.** A guest that can't reach the host can't damage it. The sandbox is the
  security boundary, and it's the whole boundary.
- **Cheap at scale.** One is convenient. A thousand simultaneously should still be
  reasonable.

## Non-goals

- Being a general-purpose desktop, a gaming platform, or a place to keep your data.
- Persistence as a first-class feature. Durable state is opt-in, and stays opt-in.
- Reimplementing the Linux ecosystem. Subimago runs existing software; it doesn't ask
  that software to change.

## Status

**Pre-implementation.** This repository currently holds a name, an intention and a
README. Nothing here boots yet.

## License

TBD.
