# Releasing

A release is a pushed tag. [release.yml](../../.github/workflows/release.yml) then tests and builds `superslide.exe` on `windows-latest` and publishes a GitHub release holding it, with notes from [cliff.toml](../../cliff.toml).

The workflow pins every action to a commit SHA, with the version in a trailing comment; to bump one, resolve the new tag to its SHA (`gh api repos/OWNER/ACTION/commits/TAG --jq .sha`). Its jobs keep the release token away from third-party code: `build` and `notes` run with read-only permissions, the only third-party action (`taiki-e/install-action`, for git-cliff) runs alone in `notes`, and only `publish`, which runs first-party actions and `gh`, gets `contents: write`. Keep new third-party actions out of `build` and `publish`.

1. Set `version` in `Cargo.toml` to the new version and commit it (`chore: release 0.0.2`). The workflow fails when the tag and that version differ. `--version`, the help overlay and the exe's Properties → Details read this version at build time, so nothing else needs bumping.
2. `git tag v0.0.2`, then `git push origin main v0.0.2`.

## Release notes

git-cliff reads the commit subjects since the previous tag. Only `feat:` and `fix:` commits appear, under *Features* and *Fixes*; `docs`, `refactor`, `chore` and anything unconventional stay out. Issue keys like `(SSR-15)` are stripped, since readers cannot open the tracker. So a `feat:` or `fix:` subject is user-facing copy: write it for someone who downloads the exe. Preview with `git cliff --unreleased`.

## The exe

Built with `-C target-feature=+crt-static`, so it runs without the Visual C++ redistributable. It is unsigned, so Windows SmartScreen warns on first run.
