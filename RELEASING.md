# Releasing

The crates `gheppio-embed` and `gheppio` are published, always with the same version. Commit messages decide the next version.

## Commit messages

They follow [Conventional Commits](https://www.conventionalcommits.org): `fix(search): rank equal
scores by id`. Pull requests are squash-merged, so the pull request title is what counts; CI checks it.

| Message | From 0.0.x | From 0.y.z | From 1.y.z |
|---|---|---|---|
| `fix: ...` | 0.0.(x+1) | 0.y.(z+1) | 1.y.(z+1) |
| `feat: ...` | 0.0.(x+1) | 0.y.(z+1) | 1.(y+1).0 |
| `feat!: ...`, or `BREAKING CHANGE:` in the body | 0.0.(x+1) | 0.(y+1).0 | 2.0.0 |

Other types: `perf`, `refactor`, `docs`, `test`, `build`, `ci`, `chore`, `revert`.

## A release

1. A push to `main` updates a pull request named `chore: release v...`, with the new version and the
   changelog, if there is something to release: a `feat`, `fix`, `perf`, `revert` or breaking change.
   Edit the changelog there if you like.
2. Merge it when you want to release. `.github/workflows/release.yml` sees a version without a tag and
   runs the whole CI.
3. Approve the `crates-io` deployment when GitHub asks. The crates are published, then the tag and the
   GitHub release are created.

If a job fails, re-run it: a version that is already published is skipped. A published
version can't be deleted or replaced, only yanked.

CI also runs after the merge, before anything is published.

## The release app

GitHub waits for an approval before it runs CI on a pull request opened with a workflow's own token. A
GitHub App avoids that for the release pull request. Without it, releases work the same, but CI on
that pull request has to be approved each time.

1. Create a GitHub App (Settings → Developer settings → GitHub Apps) without a webhook, with the
   repository permissions Contents and Pull requests set to read and write. Install it on this
   repository only.
2. Under the repository's Settings → Secrets and variables → Actions, add the variable
   `RELEASE_APP_CLIENT_ID` with the app's client ID, and the secret `RELEASE_APP_PRIVATE_KEY` with a
   private key generated for the app.

To choose the version yourself, change it in the release pull request: `[workspace.package]` in
`Cargo.toml`, then `cargo check` for `Cargo.lock`.

## The first release

crates.io allows Trusted Publishing only for crates that already exist, so the first version of each crate is
published by hand:

1. Merge the pull request that sets the version. The release workflow starts and waits for approval.
2. On an up-to-date `main`, run `cargo login` and `scripts/publish.sh`.
3. On crates.io, open the crate's Settings → Trusted Publishing and add owner `aaaristo`, repository
   `gheppio`, workflow `release.yml`, environment `crates-io`.
4. Approve the waiting `crates-io` deployment. It finds the version published, and creates the tag and the
   GitHub release.
