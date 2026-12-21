# deskstream

Remote desktop from a Windows PC to a Mac. Read [the architecture](docs/architecture.md) before
changing the protocol, pairing, or how frames and input flow.

## Verify changes

- Before building or testing, check `$(git rev-parse --absolute-git-dir)/worktree-setup`: wait for
  `ready` if it says `running`; run `bash tools/prepare-checkout.sh` if it is missing or `failed`.
- Linux UI tests and snapshots use DejaVu Sans and DejaVu Sans Mono. On Ubuntu install
  `fonts-dejavu-core` and, where packaged separately, `fonts-dejavu-mono`.
- Linux, any change: `cargo fmt --all --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`
  and `cargo test --locked --workspace`. Protocol behaviour is tested in `crates/net/tests/session.rs`
  on loopback; add a case there when a session or pairing rule changes.
- The Mac apps and the Windows apps: `tools/cross.sh macos …` and `tools/cross.sh windows …`
  lint and build them from Linux with the pinned toolchain (`tools/toolchain.env`). CI runs the same
  commands; [`.github/ci-local.toml`](.github/ci-local.toml) lists each check's local command.
- Capture, encoding, decoding and input need the real machines. The unified Mac app builds natively
  on the Mac (`tools/install-mac.sh`, or `cargo` for headless checks); the unified Windows app
  cross-builds here and runs on the PC. Use a task-specific temp directory on each machine and
  delete it when done. `tools/install-mac.sh` stops a deskstream instance running from the copy it
  replaces and uses the login keychain search list while signing, so point it only at a temp
  directory, never at a running install, and only with the owner's go-ahead.
- Never launch the client's window on someone's desktop without asking: it captures the keyboard.

## CI

- Pull requests run Linux tests and both cross builds on the zanotra pool. Windows tests run only
  on pushes to main, since the Windows runners are sometimes off.
- After pushing, run `~/.agents/bin/ci-watch` in the background. After merging, watch the main run
  with `~/.agents/bin/ci-watch --sha <merge commit> --branch main`; fix forward or revert a main
  failure before other work.
- Merge with `gh pr merge <n> --squash --match-head-commit <tested SHA>` once `CI result` passes.

## Security

Pairing and connection limits are security boundaries: keep the rules in
[the architecture](docs/architecture.md#pairing) and their tests in step with any change.
