# Contributing

## Setup
Requires a stable Rust toolchain and a C compiler (SQLite is bundled and compiled from source).

```bash
cargo build
cargo test --locked
cargo fmt --all
cargo clippy --all-targets
```

## Pull requests
- Keep PRs focused; add or update tests (`tests/functional_*.rs`) for behavior changes.
- Use Conventional Commits (`feat:`, `fix:`, `docs:`, `test:`, `chore:`).
- Update `CHANGELOG.md` under `[Unreleased]`.
- Never commit `.db` files or real transcripts.

## Releasing (maintainers)
1. Bump `version` in `Cargo.toml`, run `cargo build --locked` to refresh `Cargo.lock`.
2. Move `[Unreleased]` entries in `CHANGELOG.md` to the new version.
3. Commit `chore(release): vX.Y.Z`, then `git tag -a vX.Y.Z -m "release X.Y.Z"` and push with `--tags`.
4. The `release` workflow builds Linux and Windows binaries and attaches them to the GitHub release.

## Database schema changes
Schema changes must stay backward compatible or include a migration; note them in the changelog.
