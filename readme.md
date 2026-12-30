# `bake-cargo`

`bake-cargo` provides reusable tasks for Cargo projects. Cargo operations register beneath `cargo`, including GitHub release creation at `cargo:releases:github:release`. Add the package to an unpublished `bake/` task binary and regenerate its task links:

```sh
cargo bake --regenerate
cargo add --manifest-path bake/Cargo.toml bake-cargo
cargo bake --regenerate
```

In `bake/Cargo.toml`, prefix the requirement `cargo add` writes with `>=`, an open-ended minimum, so that the task package and the task libraries it links keep resolving to one copy of each. Projects that depend on `base-project` already link `bake-cargo` through it and do not need to add it.

This crate links `bake-releases` and `bake-license`, so release-document tasks and `license:update` are also available without extra imports. The task executable links `base-project`, which provides the standard project tasks and hooks. Run `cargo bake agent:context:install` to install context from dependencies such as `bake`; generated context and skills are excluded locally through Git's `info/exclude` file and do not add rules to `.gitignore`. Shared Rust guidance lives in [Bake Agent Context](https://github.com/base-rs/bake-agent-context/blob/main/context/rust.md). For the standard Base Rust release process, use the [Releasing skill](https://github.com/base-rs/base-project/blob/main/context/releasing.md). This Readme and each task's `--help` output document the Bake Cargo commands. Link Bake Agent Context in your private `bake/` package, directly or through `base-project`, then run `cargo bake --regenerate` to link its tasks and `cargo bake agent:context:install` to install guidance from dependencies.

## Inspect and package

```sh
cargo bake cargo:packages
cargo bake cargo:package bake
```

Workspace discovery uses `cargo metadata --no-deps` and ignores packages marked `publish = false` or configured for no registry. Package names and versions are read from Cargo metadata.

## Versioning and releases

A commit on the release branch that raises the shared workspace version is a release. Merging its pull request is the decision to publish: the publish workflow then publishes the packages, tags the commit, and creates its GitHub Release, with no approval step. A release starts with one task from a clean checkout of the release branch (`--branch`, default `main`):

```bash
cargo bake cargo:release:patch
```

`cargo:release:minor` and `cargo:release:major` increment the other components, and `cargo:release:bump --version X.Y.Z` sets an explicit version, which must be higher than the current one. The task creates a `release-{tag}` branch, updates the shared stable version of all publishable packages in the workspace (preserving TOML formatting, updating version requirements for in-workspace dependencies, and refreshing `Cargo.lock`), refreshes the versions of the bumped packages in every other tracked `Cargo.lock` whose workspace depends on them by path, such as benchmark or fuzz workspaces excluded from the released one, and calls the project task named `cargo:after_version_bump` with the new version when one is registered. It then commits the result, including a `releases.md` that the hook created for a first release, validates and packages the committed candidate with `cargo:release`, pushes the branch, and opens a pull request with `gh` whose body is the release notes. The task refuses to start from a tree with uncommitted tracked changes or from another branch, or when `releases:pending` finds no commits for the release notes since the previous release tag, and when validation fails after the commit it leaves the release branch in place for inspection. It never tags or publishes; review the pull request and merge it to release. Nested manifests are not edited, so a path dependency there that also has a version requirement, or a `[patch]` entry pointing at a released package, still needs updating by hand, as does a nested lockfile that reaches a released package only through a `workspace = true` dependency of a crate in a third workspace.

A project uses the `cargo:after_version_bump` hook to run `license:update`, update `releases.md`, or perform other project-specific work:

```rust,ignore
#[bake::task(name = "cargo:after_version_bump")]
fn after_version_bump(context: &mut bake::Context, version: String) -> bake::Result<()> {
    context.call("license:update", &[])?;
    let heading = bake_cargo::release_tag(context, &version)?;
    context.call("releases:update", &[&heading])?;
    Ok(())
}
```

Projects using `base-project` get a standard hook that updates the license, release notes, and generated Readme sections. Review the release commit before merging the pull request; `releases.md` must contain a heading for the new tag, which the hook's `releases:update` generates from Git history, so nobody edits `releases.md` by hand. Preview the notes with `cargo bake releases:notes Unreleased`; see [`bake-releases`](https://github.com/base-rs/bake-releases) for how they are generated.

By default, the tag is `v` followed by the exact Cargo workspace version. Set `tag-prefix` in `[workspace.metadata.bake.release]` (or `[package.metadata.bake.release]` for a single package) to use a different prefix. For example, `tag-prefix = "base-v"` produces `base-v0.1.0`. Prefixes may contain ASCII letters, numbers, hyphens, and underscores, and must not start with a hyphen; an empty prefix is supported. The release-notes heading and the tag use the same full tag.

The version is compared with the commit's first parent, so a commit message never makes or prevents a release, and lowering the version is an error. A new code base starts at 0.0.0, which is never released; its first release is the commit that raises the version from 0.0.0, or that adds the packages already at a higher version. Of the packages that are publishable now and exist at the first parent, only those that the first parent could already publish are compared, or all of them when it could publish none, so making a package publishable at the workspace's version does not by itself make a release; the next release publishes it, through `cargo:bootstrap` if it is new to crates.io. A renamed package starts its own version history. `cargo:setup:github:apply` allows only squash merges, in the repository settings and the branch ruleset, with the squash commit title and message taken from the pull request title and body, so each merged pull request is one commit whose subject is the pull request title.

## GitHub workflow and repository settings

Generate `.github/workflows/publish.yml` after reviewing the existing workflow:

```sh
cargo bake cargo:setup:workflow
```

It refuses to replace a different existing file. Use `--force true` only after reviewing the generated output. When `.github/workflows/` holds the release artifacts workflow (`--artifacts`, default `release-artifacts.yml`), the generated workflow calls it after each release; one generated by Bake Cargo 0.14 or earlier cannot be called, so the task refuses until `cargo:setup:artifacts --force true` regenerates it. Regenerate both in the same pull request.

The standard workflows have separate responsibilities. `test.yml` runs the project's tests and coverage checks on pull requests, pushes, and in the merge queue. `publish.yml` has three jobs:

- `check` runs on pull requests and in the merge queue. `cargo:release:detect --sha SHA` compares the merge candidate's workspace version with its first parent's, the target branch or the change queued ahead of it. For a release it runs `cargo:release` to validate and package the candidate, and `releases:verify` must regenerate the release's notes exactly from the history of the target branch, which catches hand edits and changes merged after the release was prepared; prepare the release again from the updated branch to fix it. Maintenance-only commits, such as changes to `.github/`, appear in no notes, so they never make a release stale. It also checks formatting and Clippy, and leaves the tests to `test.yml`.
- `dispatch` runs when a pull request merges, holds no secrets, and only has permission to start workflows: when the merged commit changes a `Cargo.toml`, it runs `publish.yml` on the release branch with that commit's ID, and otherwise does nothing. A fork's pull request token cannot start workflows, so this job fails when a fork's merged pull request changes a `Cargo.toml`; when that commit is a release, run the workflow by hand with its ID: `gh workflow run publish.yml --ref main -f sha=SHA`. The same command starts a publish run for any release commit that has none.
- The dispatched run checks out that commit. Anyone who can run the workflow chooses the commit, so before any of its code runs, both of the run's jobs check in plain shell that it is on the first-parent history of the release branch. Its `check` job runs the workspace tests when the commit is a release, and its `publish` job, in the `crates-io` environment, publishes it.

Before anything is published, `cargo:release:check --version VERSION --sha SHA --branch BRANCH` fetches the branch again and checks that the commit is on its first-parent history and raises the version to `VERSION`, and that any existing tag names this commit. Unless the tag exists, the commit's `.github/workflows` must match the branch tip's, because GitHub refuses the workflow's token a tag on a commit whose workflow files differ; the error gives the commands to push the tag yourself and re-run. Every package still to publish must already be on crates.io, because trusted publishing cannot create a crate; the error says to run `cargo:bootstrap`. When crates.io refuses the workflow's token, a crate lacks a trusted publisher for it; the run says to register it with `cargo:trusted-publishing:configure`. The workflow then exchanges a GitHub OIDC token for a short-lived crates.io token only when uploads remain. `cargo:release:publish` repeats the checks, publishes the remaining packages, creates and pushes the annotated release tag, and creates or updates the matching GitHub Release through `cargo:releases:github:release`. `cargo:release:publish --dry` reports which packages it would publish and which tag it would create without doing either. Each step is logged to stderr as it happens. A failed run is finished by re-running it: it publishes only what is left, keeps a tag that names the commit, and updates the GitHub Release. When the branch's workflow files change while a run publishes, GitHub refuses the tag after the upload; push the tag with the command in the error, then re-run. Runs for the same commit wait for each other; releases merged close together publish in parallel, and a GitHub Release created after one with a higher version is not marked as the latest. A dispatched run reports the branch tip at the time of dispatch as its commit, in GitHub's run list and in the OIDC token's `sha` claim; its `sha` input names the commit that was released.

Because the publish job holds publishing and repository write permissions, generated workflows install a pinned Bake launcher version rather than the newest release, and check out without persisting credentials; in GitHub Actions, `cargo:release:check` and `cargo:release:publish` authenticate their fetch and tag push with the job's `GH_TOKEN` through a credential helper scoped to the workflow's GitHub server, which reads the token from the environment; run locally, they use your own git credentials. Regenerate the workflow to pick up a newer pinned launcher. Every step has a timeout, 5 minutes, or 10 for the tests, so that a step that stalls fails in minutes rather than at its job's timeout; re-run the job for a transient failure. The workflow uses the GitHub environment `crates-io` and workflow file `publish.yml` by default.

By default the branch ruleset requires pull requests with no approvals, merged only by squashing through a merge queue, the required status checks, and no force pushes. Maintainers, meaning anyone with write access, merge their own pull requests once checks pass. External contributors cannot merge, so a maintainer's merge is their sign-off, including for a release. The ruleset also permits repository admins to bypass its requirements for pull request merges, as an emergency exception, while still blocking direct pushes. Pass `--approvals N` when a project needs independent review, for example when it has many maintainers who do not decide changes together. Without `--approvals`, an existing branch ruleset keeps its required approvals, so rerunning the setup does not remove review that a project requires. Review the plan before applying it:

```sh
cargo bake cargo:setup:github:plan \
  --branch main \
  --wait-timer 0
cargo bake cargo:setup:github:apply \
  --branch main \
  --wait-timer 0
```

If `--repository owner/name` is omitted, the GitHub repository is inferred from the `origin` Git remote. `--checks` is repeatable and should match status check names already reported by GitHub. When `--wait-timer` is omitted, the existing environment wait timer is left unchanged. The apply task needs permission to manage repository rulesets and environments. It creates or updates the two rulesets managed by this package and configures the named environment's wait timer and deployment branch policy: the environment deploys only from the `--branch` branch protected by the managed ruleset, and the workflow publishes only commits on that branch's first-parent history, so only merged changes can publish. Apply switches the environment to selected branches and adds a `--branch` policy; when the environment also deploys from other branches or tags, apply names them and fails, leaving any required reviewers in place, so delete those policies in the environment's settings and run it again. The task uses a named branch policy rather than GitHub's protected-branches option, which does not recognize branches protected only by rulesets. The environment has no required reviewers. Apply saves and reads back the branch policy before removing any existing required reviewers, and when it cannot confirm that the environment deploys only from `--branch`, it fails and leaves the reviewers in place. `bake.release.reviewers` in the root `Cargo.toml`'s metadata, which earlier versions used for the reviewers, is ignored with a warning whatever its value; remove it. The apply task also requires maintainer approval before running workflows for first-time contributors' fork pull requests, keeping a stricter existing policy that requires approval for all external contributors, and configures the repository to allow only squash merges, with the squash merge commit title and message taken from the pull request title and body, and to allow auto-merge, which `gh pr merge` needs to add a pull request to the merge queue. The plan's `merge_settings_changes` lists each of these merge settings whose current value differs or that GitHub does not report, which it omits for some tokens, and is empty when applying would leave them unchanged. Existing managed rulesets are replaced with the reviewed desired settings, keeping any rules of types the task does not set, such as a merge queue with its parameters under `--merge-queue false`, and the plan shows them; a kept merge queue squashes, like every other merge, so that a release is one commit. Unrelated rulesets are left alone; a merge queue in one of them must squash too. The managed rulesets' conditions, bypass actors, and the rules the task sets, including the required status checks, are replaced, so rerunning the setup restores the administrator pull request bypass and the release tag `update` rule in rulesets saved by older versions or edited by hand. The release tag ruleset blocks deleting or moving a release tag, with no bypass, so a published tag always names the commit that was released. It does not restrict creating tags, because the publish workflow pushes the tag with its `GITHUB_TOKEN`; `cargo:release:check` refuses a tag that already exists at a different commit. A mistaken tag can only be removed by an administrator disabling the ruleset deliberately. When `--checks` is omitted, the ruleset requires the publishing workflow's `check` job and the testing workflow's stable `test-result` aggregate job. Required checks must be reported by GitHub Actions, so that a commit status or check run posted by anyone else under the same name does not satisfy them; `--checks` names GitHub Actions jobs, and a check reported by another app or as a commit status cannot be required this way. Tag pushes do not trigger publication.

The branch ruleset has a merge queue, replacing the parameters of one it had: it squashes, builds and merges up to five pull requests together, starting as soon as one is queued, merges a group only when every entry's checks pass, and fails an entry whose required checks have not reported within an hour. A merge queue waits for every required check on each entry, so before changing anything the tasks refuse unless each required check is reported by a job, under its `name` or, without one, its ID, of a workflow in the checkout's `.github/workflows` that runs on `merge_group`. The merge queue runs the workflows of `--branch` and the queued changes, so run the tasks from an up-to-date checkout of it. The generated `publish.yml` runs on `merge_group`; add the same trigger to the existing `on:` of the project's `test.yml`, and of any other workflow with a required job:

```yaml
on:
  push:
    branches: [main]
  pull_request:
    branches: [main]
  merge_group:
    types: [checks_requested]
```

A matrix job, or one whose `name` is an expression, reports its checks under names that match no job, so require it through an aggregate job that needs it, like `test-result`. Only for a repository that cannot have a merge queue, such as one owned by a user or a private repository on a plan without merge queues, pass `--merge-queue false`, which adds no merge queue and skips the check; when saving a merge queue fails, the error suggests it.

## Release artifacts

A project that ships files besides its crates, such as an application package, attaches them to each GitHub Release with a second workflow. Generate it after reviewing any existing file, naming the environment that holds the signing secrets and the secrets the sign step needs, then regenerate the publish workflow so that it calls the new one:

```sh
cargo bake cargo:setup:artifacts \
  --environment android-release \
  --secrets ANDROID_RELEASE_KEYSTORE \
  --secrets ANDROID_RELEASE_KEYSTORE_PASSWORD
cargo bake cargo:setup:workflow --force true
```

`.github/workflows/release-artifacts.yml` is a reusable workflow that the publish workflow calls with the released commit after each successful publish job, passing its secrets with `secrets: inherit` because a called workflow sees its environment's secrets only that way, and that also runs by hand from the release branch, given the tag of an existing release. The project supplies three executable scripts and no workflow logic. Each runs from a checkout of the release commit with `RELEASE_TAG`, `RELEASE_VERSION`, `RELEASE_SHA`, and `RELEASE_ARTIFACTS` set:

- `scripts/release-artifacts/build` writes unsigned files to the `$RELEASE_ARTIFACTS` directory, with a read-only token and no secrets.
- `scripts/release-artifacts/sign` signs them in place, on a fresh runner in the `--environment` environment. Only this step receives the `--secrets`, each as a `0600` file named after the secret in the `$RELEASE_SECRETS` directory, which is removed afterwards whether or not signing succeeds. Use a script that does nothing when no signing is needed.
- `scripts/release-artifacts/verify` checks the signed files. It must fail when any check fails, including when a tool it runs fails.

The workflow supplies the release checks. `cargo:release:artifacts:detect` runs from the release branch, never from the commit it checks, and accepts a commit, or the commit a tag names, only when it is on the first-parent history of `origin/BRANCH`, raises the workspace version, and is named by that version's tag. The build and sign jobs check out that commit by its SHA, not by the tag. The final job runs no project code: it checks that the tag still names the commit and uploads every file in `$RELEASE_ARTIFACTS` to the GitHub Release, failing rather than replacing an existing asset, so delete an asset before rebuilding it. Each step has a timeout, 5 minutes, or 30 for the build, which runs the project's build script from scratch.

Protect the signing environment like `crates-io`: `cargo bake cargo:setup:github:apply --environment NAME` restricts it to the release branch, which keeps runs from other branches away from its secrets, and removes its required reviewers. Add the secrets with `gh secret set SECRET --env NAME`. The protection rests on the release branch, the immutable release commit, and verification rather than on a second person. `--branch`, `--filename`, and `--force` work as for `cargo:setup:workflow`.

## Trusted publishing

After a package has been published once, crates.io allows its owners to register a GitHub Actions trusted publisher. Preview and apply the configuration with:

```sh
cargo bake cargo:trusted-publishing:plan bake
export CARGO_REGISTRY_TOKEN=...
cargo bake cargo:trusted-publishing:configure bake
```

The token must have the crates.io **Trusted Publishing** endpoint scope. For `bootstrap`, it also needs permission to publish the release's crates because the task passes the same `CARGO_REGISTRY_TOKEN` to Cargo and the crates.io API. The request uses Cargo's raw token value in the `Authorization` header. It is read from the environment, never placed in command arguments or printed. The desired configuration is inferred from `origin` and includes `publish.yml` and `crates-io` by default. Re-running configuration is idempotent. Keep the environment in every crate's trusted publisher configuration: it is what ties crates.io's token to the `main`-only `crates-io` environment, and without it a run of the workflow from any branch could publish. Configuration refuses while the crate has a trusted publisher for this repository without an environment, naming its workflow so that you can delete it in the crate's settings on crates.io.

Trusted publishing cannot create a crate, so the publish run of a release that adds one stops at `cargo:release:check`, before publishing anything. From a checkout of that merged release commit (`git fetch origin && git switch --detach SHA`, with the full history), with a crates.io owner's token:

```sh
cargo bake cargo:bootstrap
```

After the same checks as the publish run, against `--branch` (default `main`), it publishes every package of the release still to publish, in dependency order, and registers `--workflow` (default `publish.yml`) in `--environment` (default `crates-io`) as each new package's trusted publisher; packages already on crates.io keep theirs. Then start the publish run with the `gh workflow run` command it prints, or re-run the failed one; it finds nothing left to publish, tags the release, and creates its GitHub Release. When the upload fails partway, packages uploaded before the failure stay published: run `cargo:bootstrap` again while a new package is still missing, and register each new package that was uploaded with `cargo bake cargo:trusted-publishing:configure PACKAGE`, as the error says. The same command fixes a publish run whose crates.io authentication fails because a crate has no trusted publisher for the workflow. It does not enable trusted-publishing-only mode automatically. Once the GitHub workflow succeeds, you can enable that registry requirement:

```sh
cargo bake cargo:trusted-publishing:require bake --required true
```

Keep that setting disabled until the configured workflow has successfully published. The registry setting is reversible with `--required false`.

## Scope

Create a GitHub Release from the notes under its matching heading after the release tag exists:

```sh
cargo bake cargo:releases:github:release vX.Y.Z --draft true
```

The task uses the authenticated `gh` CLI. Omit `--draft true` to publish the release immediately.

The Cargo release integration supports crates.io and GitHub Actions. The `cargo:release:*` tasks edit Cargo package version fields and local dependency requirements, keeping a requirement's leading `=`, `^`, `~`, or `>=` operator so exact pins between packages stay exact, commit, push, and open a pull request, but never tag or publish. The GitHub release task publishes a GitHub Release explicitly. The setup task only manages its named repository rulesets, and GitHub may require repository or organization plan features for some settings.

## Releasing

Prepare a release with `cargo bake cargo:release:patch` (or `minor`, `major`, or `bump --version X.Y.Z`) from a clean checkout of `main`; it bumps the version, commits, validates the candidate, and opens the pull request. Merging the pull request releases it: GitHub Actions publishes the packages, tags the commit, and creates the matching GitHub Release from `releases.md`. Follow the shared [Releasing skill](https://github.com/base-rs/base-project/blob/main/context/releasing.md) for the standard process.

## Releases

<!-- bake-readme:releases:start -->

See [releases.md](releases.md) for the full release history.

### v0.16.1

- Bump versions in inline manifest tables as in header ones. ([#104](https://github.com/base-rs/bake-cargo/pull/104))
- Read inherited workspace versions and publish settings from inline tables too. ([#102](https://github.com/base-rs/bake-cargo/pull/102))
- Allow auto-merge in `cargo:setup:github:apply`, so that `gh pr merge` can add a pull request to the merge queue. ([#101](https://github.com/base-rs/bake-cargo/pull/101))
- Update bake-releases to 0.3.15, base-project to 0.2.0, bake-test to 0.4.3 and bake to 0.30.1. ([#100](https://github.com/base-rs/bake-cargo/pull/100))

### v0.16.0

**Breaking changes**

- the tasks add a merge queue by default, and a managed branch ruleset that already has one gets the standard parameters. Nothing in base-rs changes, because base-markdown's and tomori's queues already use them. The tasks also refuse a required check that no job reports in a workflow that runs on `merge_group`. With the default `--checks`, that includes a project without a `test-result` job. Add `merge_group: {types: [checks_requested]}` to the `on:` of `test.yml` and any other workflow with a required job (the generated `publish.yml` has it), or pass `--checks` for the checks its jobs report, merge that, then run the setup again from an up-to-date checkout. Only a repository that cannot have a merge queue, such as one owned by a user or a private repository on a plan without merge queues, should pass `--merge-queue false`. ([#96](https://github.com/base-rs/bake-cargo/pull/96))

**Changes**

- Compare release versions only across the packages that the base could already publish. ([#98](https://github.com/base-rs/bake-cargo/pull/98))
- Give the branch ruleset a merge queue by default in `cargo:setup:github:apply`. ([#96](https://github.com/base-rs/bake-cargo/pull/96))
- Update serde to 1.0.230, replacing the yanked 1.0.229. ([#95](https://github.com/base-rs/bake-cargo/pull/95))

### v0.15.0

**Breaking changes**

- Releases need regenerated workflows. After updating, run `cargo bake cargo:setup:workflow --force true`, first running `cargo bake cargo:setup:artifacts --force true --environment NAME --secrets NAME` in the same pull request when the project attaches release artifacts, because the earlier artifacts workflow cannot be called; then run `cargo bake cargo:setup:github:apply`, and again with `--environment NAME` for the signing environment, which restricts each environment to `main` and removes its required reviewers. The setup tasks no longer take `--reviewers`, and `bake.release.reviewers` in Cargo metadata is ignored with a warning. `cargo:publish:pending` is removed, so an earlier `publish.yml` fails until it is regenerated; regenerate the workflows in the same pull request that updates Bake Cargo. The managed branch ruleset now requires its checks to be reported by GitHub Actions, so a `--checks` name reported by another app or as a commit status can no longer be required. `cargo:bootstrap` no longer takes a package. Release commits no longer carry a `Release:` trailer, and `cargo:release:bump` no longer accepts the current version. ([#93](https://github.com/base-rs/bake-cargo/pull/93))

**Changes**

- Publish a release when its pull request merges, with no `Release:` trailer or environment approval. ([#93](https://github.com/base-rs/bake-cargo/pull/93))

<!-- bake-readme:releases:end -->

## See Also

- [`bake`](https://github.com/base-rs/bake).

- [`bake-releases-cargo`](https://github.com/base-rs/bake-releases-cargo).

## Contributing

Please open an issue or pull request on [GitHub](https://github.com/base-rs/bake-cargo).

### Agent Context

Run `cargo bake agent:context:install` to install shared context and skills. Read `.agents/context/index.md` to find relevant guides, follow `agents.md` if present, and apply skills under `.agents/skills/`. The installer preserves repository-owned `agents.md`; it does not create or regenerate that file.
