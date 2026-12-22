# Contributing to DeskStream

[Report a bug or propose a feature](https://github.com/zanotra/deskstream/issues/new/choose). For a suspected vulnerability, use [private reporting](SECURITY.md).

For a change to pairing, the protocol or the media and input paths, read the [architecture](docs/architecture.md) first. For launcher changes, see the [design guide](DESIGN.md).

## Build locally

Fork the repository, clone your fork and create a branch from `main`. Install [rustup](https://rustup.rs/). The workspace pins Rust in [rust-toolchain.toml](rust-toolchain.toml).

On Ubuntu 24.04 x86_64, install the build tools and fonts for headless rendering.

```sh
sudo apt-get update
sudo apt-get install build-essential cmake ninja-build pkg-config curl git unzip xz-utils fonts-dejavu-core fonts-dejavu-mono
bash tools/prepare-checkout.sh
```

Linux builds the shared code and runs the headless tests. For the desktop apps, the Linux cross-build scripts fetch and verify the [pinned toolchains](tools/toolchain.env).

```sh
tools/cross.sh windows build --locked --release -p deskstream-launcher -p deskstream-ffmpeg
tools/cross.sh macos build --locked --release -p deskstream-launcher
```

To reuse a local toolchain cache, set `DESKSTREAM_TOOLCHAIN_DIR` to its directory. The Windows executable is under `target/x86_64-pc-windows-msvc/release/`. The Mac cross-build produces an unsigned binary under `target/aarch64-apple-darwin/release/`. For a native Mac build, see the [Mac build and signing instructions](docs/guide.md#install-on-a-mac).

## Check your change

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --tests
```

Development builds keep only line tables for the workspace's crates and no debug information for dependencies, so backtraces name files and lines but a debugger shows no variables. To debug, build with full debug information. Drop the second `--config` if you only step through DeskStream's own code.

```sh
cargo test --locked -p deskstream-net --tests --no-run --config 'profile.dev.debug="full"' --config 'profile.dev.package."*".debug="full"'
```

Render the launcher with sample devices, without opening a window or connecting to a host.

```sh
cargo run --locked -p deskstream-launcher --example snapshots -- target/previews 1 540
cargo run --locked -p deskstream-launcher --example snapshots -- target/narrow 1.25 360
```

For session or pairing changes, cover the behavior in [the loopback tests](crates/net/tests/session.rs). Real capture, decoding and keyboard input need desktop testing. A focused session captures system shortcuts. Only open one on a desktop you control or with its owner’s permission.

## Send a pull request

- Describe the problem, how to reproduce it and how you verified the fix. Include the host and client platforms.
- For UI changes, include a screenshot with sample data. For performance changes, compare the same [benchmark](docs/guide.md#measure-latency) before and after, including the video mode and hardware.
- Keep private data out of logs and screenshots. State which checks you could not run.
- Submit code you have the right to share under [GPL-3.0-or-later](LICENSE). Preserve third-party notices.

Keep discussion respectful and focused on the change. Releases are handled separately using the [release guide](docs/releasing.md).
