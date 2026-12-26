# Releasing roomfir

This guide covers releasing `roomfir` and keeping its `audiophile-player-*` dependency versions aligned with crates.io.

## Cross-Repo Release Order

`roomfir` pins `audiophile-player-core`, `audiophile-player-dsp`, `audiophile-player-output-win`, `audiophile-player-capture`, and `audiophile-player-verify` from crates.io (and builds releases with `--locked`).

1. If bumping to a new `audiophile_player` minor/major version (e.g. `0.7.0`), wait until `audiophile_player`'s tag has finished `publish-crates` on crates.io first.
2. Update `audiophile-player-*` versions in root `Cargo.toml` and bump `[workspace.package].version` + `roomfir-core`.
3. Run `cargo update -p audiophile-player-core` (and verify `Cargo.lock`).
4. Verify locally:
   - `cargo fmt --all -- --check`
   - `cargo clippy --workspace --all-targets --locked -- -D warnings`
   - `cargo test --workspace --locked`
5. Commit, push `main`, and wait for CI green.
6. Tag and push: `git tag -a vX.Y.Z -m "roomfir vX.Y.Z"` and `git push origin vX.Y.Z`.

## Release Verification & Package Managers

- `release.yml` builds with `+crt-static`, gates `roomfir.exe` with `dumpbin` against `VCRUNTIME140.dll`, bundles `THIRD-PARTY-LICENSES.txt`, uploads versioned + version-less `roomfir-win-x64.zip`, generates `SHA256SUMS` + GitHub Build Provenance attestation, and publishes `roomfir-core` + `roomfir` to crates.io.
- After a stable release publishes, update `version` and `hash` (from `SHA256SUMS`) in:
  - `packaging/scoop/roomfir.json`
  - `packaging/winget/androxylo.RoomFIR*.yaml`
- Never overwrite a published release tag; bump the patch version for follow-up fixes.
