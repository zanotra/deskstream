# DeskStream

Remote desktop between Windows PCs and Macs. Read [the architecture](docs/architecture.md) before
changing the protocol, pairing, or how frames and input flow.

## Verify changes

- Run `bash tools/prepare-checkout.sh` once in a new checkout before building or testing. Under
  [Orca](https://github.com/stablyai/orca), `orca.yaml` runs it and writes its progress to
  `$(git rev-parse --absolute-git-dir)/worktree-setup`: wait while that says `running`, and run the
  script yourself if it says `failed`.
- Linux UI tests and snapshots use DejaVu Sans and DejaVu Sans Mono. On Ubuntu install
  `fonts-dejavu-core` and, where packaged separately, `fonts-dejavu-mono`.
- Linux, any change: `cargo fmt --all --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`
  and `cargo test --locked --workspace --tests`, which skips the examples clippy already checks.
  Protocol behaviour is tested in `crates/net/tests/session.rs` on loopback; add a case there when a
  session or pairing rule changes. For full debug info see [CONTRIBUTING.md](CONTRIBUTING.md#check-your-change).
- The Mac apps and the Windows apps: `tools/cross.sh macos …` and `tools/cross.sh windows …`
  lint and build them from Linux with the pinned toolchain (`tools/toolchain.env`). CI runs the same
  commands; [`.github/ci-local.toml`](.github/ci-local.toml) lists each check's local command.
- Capture, encoding, decoding and input need a real Mac and Windows PC. The unified Mac app builds
  natively on the Mac (`tools/install-mac.sh`, or `cargo` for headless checks); the unified Windows
  app cross-builds on Linux and runs on the PC. Use a task-specific temp directory on each machine
  and delete it when done. `tools/install-mac.sh` stops a DeskStream instance running from the copy it
  replaces and uses the login keychain search list while signing, so point it only at a temp
  directory, never at a running install, and only with the machine owner's go-ahead.
- Never launch the client's window on someone's desktop without asking: it captures the keyboard.

## CI

- Pull requests run Linux tests and both cross builds on GitHub-hosted runners. Windows tests
  also run on pushes to main and manual CI runs.
- After pushing, follow the pull request's runs (`gh run watch`). When a step fails, reproduce it
  locally with the command [`.github/ci-local.toml`](.github/ci-local.toml) lists for it.
- Maintainers merge their own pull requests with
  `gh pr merge <n> --squash --admin --match-head-commit <tested SHA>` once `CI result` passes, then
  check the run on main and fix forward or revert a failure before other work. `--admin` skips
  only the approval that other authors' pull requests need; CI still has to pass.

## Security

Pairing and connection limits are security boundaries: keep the rules in
[the architecture](docs/architecture.md#pairing) and their tests in step with any change.
