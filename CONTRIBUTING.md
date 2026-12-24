# Contributing to Tether

## Setup

See [Prerequisites](README.md#prerequisites). In short: Rust stable (edition
2024), `cmake`/`nasm`, Node 18+ for the controller, and macOS + Xcode CLT or
Windows to run a real host. On Linux the workspace builds and tests with the
platform backends stubbed out, and `fake_host` stands in for a host
([README](README.md#test-the-controller-without-a-host)).

## Before you push

CI ([.github/workflows/ci.yml](.github/workflows/ci.yml)) gates on all of these
— run them locally first:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test                         # full Rust suite (on macOS: needs a GUI session, see below)
cd controller && npm test && npm run build
```

## What CI can and can't run

CI builds and lints everything on macOS and Windows. The Windows job runs the
whole test suite. On macOS, some of `tetherd`'s tests touch APIs that need a
logged-in GUI session (Screen Recording, VideoToolbox, NSPasteboard), so that
job runs an **allowlist** of test modules and integration tests: add yours to
[ci.yml](.github/workflows/ci.yml) if it needs no GUI. Run the full `cargo test`
locally on a Mac before submitting changes to capture, encode, clipboard or
input.

## Conventions

- **Protocol parity is load-bearing.** Any change to `crates/tether-protocol`
  must be mirrored in `controller/src/protocol.ts`, with the cross-pinned byte
  vectors updated in *both* test suites.
- **Platform code lives behind `#[cfg(target_os = …)]`** (macOS and Windows);
  keep the traits (`ScreenCapturer`, `FrameEncoder`, `InputInjector`) portable
  so another OS is an additive impl, not surgery.
- Match the surrounding style: comment density, naming, and idiom.
- Security-sensitive changes (auth, transport, signaling) should come with a
  test and, ideally, a note in [docs/deferred.md](docs/deferred.md) for any
  residual tradeoff.

## Orientation

[docs/architecture.md](docs/architecture.md) is the map; [docs/protocol.md](docs/protocol.md)
is the wire format; the `docs/phase*-gate-results.md` files are the change
history and rationale.
