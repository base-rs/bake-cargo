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

A release starts with one task from a clean checkout of the release branch (`--branch`, default `main`):

```bash
cargo bake cargo:release:patch
```

`cargo:release:minor` and `cargo:release:major` increment the other components, and `cargo:release:bump --version X.Y.Z` sets an explicit higher version. For the first release of a new crate whose manifest already has its intended version, `cargo:release:bump` also accepts the current version while no workspace package has it on crates.io and its tag does not exist: the manifests are left unchanged, the hook still runs, and the commit is titled `Release version X.Y.Z.`. The task creates a `release-{tag}` branch, updates the shared stable version of all publishable packages in the workspace (preserving TOML formatting, updating version requirements for in-workspace dependencies, and refreshing `Cargo.lock`), refreshes the versions of the bumped packages in every other tracked `Cargo.lock` whose workspace depends on them by path, such as benchmark or fuzz workspaces excluded from the released one, and calls the project task named `cargo:after_version_bump` with the new version when one is registered. It then commits the result with the `Release: {tag}` trailer, validates and packages the committed candidate with `cargo:release`, pushes the branch, and opens a pull request with `gh` whose body is the release notes followed by the same trailer. The task refuses to start from a tree with uncommitted tracked changes or from another branch, or when `releases:pending` finds no commits for the release notes since the previous release tag, and when validation fails after the commit it leaves the release branch in place for inspection. It never tags or publishes; review and merge the pull request, then approve the publishing environment deployment. Nested manifests are not edited, so a path dependency there that also has a version requirement, or a `[patch]` entry pointing at a released package, still needs updating by hand, as does a nested lockfile that reaches a released package only through a `workspace = true` dependency of a crate in a third workspace.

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

The release commit carries exactly one Git trailer naming the intended tag:

```text
Bump patch version.

Release: v0.5.0
```

By default, the tag is `v` followed by the exact Cargo workspace version. Set `tag-prefix` in `[workspace.metadata.bake.release]` (or `[package.metadata.bake.release]` for a single package) to use a different prefix. For example, `tag-prefix = "base-v"` produces `base-v0.1.0`. Prefixes may contain ASCII letters, numbers, hyphens, and underscores, and must not start with a hyphen; an empty prefix is supported. The release-notes heading, the trailer, and the pull request body all use the same full tag.

The trailer must end the final merged commit message; a missing trailer means no release, even when the version changed. `cargo:setup:github:apply` configures the repository to build squash commits from the pull request title and body, so a release pull request merges correctly from the GitHub UI or `gh pr merge --squash` regardless of review fix-up commits. Without that setting, GitHub concatenates the commit messages and a fix-up buries the trailer; pass a body file containing the trailer to `gh pr merge --squash --body-file` instead. The setup allows only squash merges, in the repository settings and the branch ruleset, so each merged pull request is one commit whose subject is the pull request title. The publish workflow runs `cargo:release` on every candidate to validate and package the committed tree.

## GitHub workflow and repository settings

Generate `.github/workflows/publish.yml` after reviewing the existing workflow:

```sh
cargo bake cargo:setup:workflow
```

It refuses to replace a different existing file. Use `--force true` only after reviewing the generated output.

The standard workflows have separate responsibilities. `test.yml` runs the project's tests and coverage checks on pull requests and pushes. `publish.yml` runs release validation, formatting, and Clippy on pull requests, but skips its ordinary test command because `test.yml` already tests the proposed changes. On pushes to `main`, `publish.yml` runs ordinary workspace tests in its `check` job before the `publish` job can start. `test.yml` also runs on pushes, so the branch gets both coverage results and the test run required before publishing. `publish.yml` also runs for `merge_group`, which only a merge queue sends, and checks a queued commit as it checks a pull request. On a push, the `check` job runs `cargo:release:reconcile --dry`, and the `publish` job only runs after a successful check that finds release commits not yet released. Because the publish job holds publishing and repository write permissions, generated workflows install a pinned Bake launcher version rather than the newest release, and check out without persisting credentials; in GitHub Actions, the tag push is authenticated with the job's `GH_TOKEN` through a credential helper scoped to the workflow's GitHub server, which reads the token from the environment; run locally, the push uses your own git credentials. Regenerate the workflow to pick up a newer pinned launcher. Every step has a timeout, 5 minutes, or 10 for the tests, so that a step that stalls fails in minutes rather than at its job's timeout; re-run the job for a transient failure.

`cargo:release:detect --base BASE --sha SHA` reads the `Release: TAG` Git trailer from exactly the specified commit. Git parses the trailer block; subject text, prose examples, and ancestor commits do not request a release. Empty, duplicate, or mismatched release trailers fail validation. The checked-out workspace must have one shared version matching the tag and a matching release heading, and `releases:verify` must regenerate that section exactly from the history of the checked-out candidate's first parent, the target branch, which catches hand edits and changes merged after the release was prepared; prepare the release again from the updated branch to fix it. Maintenance-only commits, such as changes to `.github/`, appear in no notes, so they never make a release stale. The base comparison rejects a decreasing version for unchanged package names at the same manifest paths; a renamed package starts its own version history, and a version prepared in an earlier commit can be released without another bump.

On pull requests and merge queue entries the workflow reads the trailer from the head commit while validating the checked-out merge candidate, and publishes nothing. The `cargo:release` task packages the candidate on release changes. Ordinary commits do not publish. On pushes, `cargo:release:reconcile` walks the first-parent history of the pushed commit back to the newest release commit with its own tag, or to the root, and releases every commit with a `Release:` trailer there, oldest first. The newest tagged release commit is released again when it has no GitHub Release, which finishes a run that stopped after pushing its tag. Each commit is checked out and checked as `cargo:release:detect` checks it, apart from regenerating its notes, which its pull request and merge queue runs did; formatting, Clippy, and the tests are not repeated for it either. A commit that fails the check, such as one whose trailer is not the tag for its workspace version, fails the run, naming it, unless a later release commit passes and supersedes it, so preparing a new release replaces a broken one. A commit for a version that an earlier commit already releases is skipped with a warning. Then its remaining packages are published, the annotated release tag is created and pushed, and the matching GitHub Release is created or updated through `cargo:releases:github:release`. Any other failure stops the run, so a later version is never published before an earlier one, and each step skips what is already done, so the next push resumes; a release that can never be published holds back the later ones until its tag and GitHub Release are created by hand, as the error says. Existing tags must point to the release commit, so a tag pushed by hand on another commit fails the release rather than hiding it. Each run publishes only up to its pushed commit, whose checks passed. One publish job runs at a time and is never cancelled. A job waiting for approval holds the group, so later runs wait behind it and GitHub keeps only the newest of them, which publishes whatever the approved run did not; reject a superseded run's approval to let the newest one ask. `cargo:release:reconcile --dry` reports the release commits without checking or publishing them and writes the `pending` and `has_packages` GitHub outputs; the workflow exchanges a GitHub OIDC token for a short-lived crates.io token only when uploads remain. `cargo:publish:pending` and `cargo:release:publish`, which publish one version from the pushed tip, remain for workflows generated by earlier versions; `cargo:release:publish --dry` reports which packages it would publish and which tag it would create without doing either. Each step is logged to stderr as it happens. If GitHub refuses the tag because the release commit's workflow files differ from the default branch's, which the workflow's token may not push, the packages are already published: the error gives the commands to push the tag yourself before re-running the job. The workflow uses the GitHub environment `crates-io` and workflow file `publish.yml` by default.

Plan repository protections before applying them. Store the desired reviewers in the project's Cargo metadata so the setup task can apply them:

```toml
[workspace.metadata.bake.release]
reviewers = ["base-rs/maintainers"]
```

For a single-package project without a workspace, use `[package.metadata.bake.release]` instead. List GitHub user logins or organization/team slugs; the setup task resolves them to GitHub IDs using the authenticated `gh` CLI. Cargo ignores this tool-specific metadata, and `cargo metadata` exposes it to Bake. An explicit `--reviewers` argument overrides the manifest value.

By default the branch ruleset requires pull requests with no approvals, merged only by squashing, the required status checks, and no force pushes. Maintainers, meaning anyone with write access, merge their own pull requests once checks pass. External contributors cannot merge, so a maintainer's merge is their sign-off. The ruleset also permits repository admins to bypass its requirements for pull request merges, as an emergency exception, while still blocking direct pushes. Pass `--approvals N` when a project needs independent review, for example when it has many maintainers who do not decide changes together. Without `--approvals`, an existing branch ruleset keeps its required approvals, so rerunning the setup does not remove review that a project requires. Environment reviewer bypass is configured separately. Review the plan before applying it:

```sh
cargo bake cargo:setup:github:plan \
  --branch main \
  --wait-timer 0
cargo bake cargo:setup:github:apply \
  --branch main \
  --wait-timer 0
```

GitHub silently drops environment reviewers who cannot access the repository: the update succeeds, but nobody can approve releases. Give each reviewer team access to the repository before applying, for example with the maintain role:

```sh
gh api --method PUT orgs/base-rs/teams/maintainers/repos/base-rs/PROJECT -f permission=maintain
```

The plan lists reviewer teams without access under `reviewers.missing_repository_access`, with the command that grants it. The apply task checks each team named as `organization/team` before changing anything, and fails with that command when a team lacks access; it does not grant access itself, since that is a permission change for a maintainer to make deliberately. After saving the environment, the apply task reads it back and fails, naming the missing reviewers and how to fix them, when GitHub has dropped any requested reviewer, including users who are not collaborators and teams given as `Team:ID`.

If `--repository owner/name` is omitted, the GitHub repository is inferred from the `origin` Git remote. `--checks` is repeatable and should match status check names already reported by GitHub. When `--wait-timer` is omitted, the existing environment wait timer is left unchanged. At least one reviewer is required, and the selected list replaces the environment's current reviewer list. Both tasks use the authenticated `gh` CLI to resolve reviewer names. The apply task also needs permission to manage repository rulesets and environments. It creates or updates the two rulesets managed by this package and configures the named environment's wait timer, reviewer list, and deployment branch policy. An environment that deploys from all branches is restricted to the `--branch` branch protected by the managed ruleset, so only merged changes can publish; an existing branch policy is kept. The task uses a named branch policy rather than GitHub's protected-branches option, which does not recognize branches protected only by rulesets. The apply task also requires maintainer approval before running workflows for first-time contributors' fork pull requests, keeping a stricter existing policy that requires approval for all external contributors, and configures the repository to allow only squash merges, with the squash merge commit title and message taken from the pull request title and body so release trailers survive squash merges. Existing managed rulesets are replaced with the reviewed desired settings, keeping any rules of types the task does not set, such as a merge queue with its parameters, and the plan shows them; unrelated rulesets are left alone. The managed rulesets' conditions, bypass actors, and the rules the task sets, including the required status checks, are replaced, so rerunning the setup restores the administrator pull request bypass and the release tag `update` rule in rulesets saved by older versions or edited by hand. The release tag ruleset blocks deleting or moving a release tag, with no bypass, so a published tag always names the commit that was released. It does not restrict creating tags, because the publish workflow pushes the tag with its `GITHUB_TOKEN`; `cargo:release:publish` refuses a tag that already exists at a different commit. A mistaken tag can only be removed by an administrator disabling the ruleset deliberately. When `--checks` is omitted, the ruleset requires the publishing workflow's `check` job and the testing workflow's stable `test-result` aggregate job. Configure at least one required reviewer on the `crates-io` environment to require approval before publishing. The setup allows the workflow initiator to approve their own deployment, so a maintainer releases with one approval click rather than a bypass. GitHub administrators can bypass environment rules by default. To make approval mandatory for administrators too, disable that bypass in the environment's GitHub settings. Tag pushes do not trigger publication.

## Release artifacts

A project that ships files besides its crates, such as an application package, attaches them to each GitHub Release with a second workflow. Generate it after reviewing any existing file, naming the environment that holds the signing secrets and the secrets the sign step needs:

```sh
cargo bake cargo:setup:artifacts \
  --environment android-release \
  --secrets ANDROID_RELEASE_KEYSTORE \
  --secrets ANDROID_RELEASE_KEYSTORE_PASSWORD
```

`.github/workflows/release-artifacts.yml` runs after each successful publish workflow run for a push to the release branch, and by hand from the release branch, given the tag of an existing release. After a push it builds the artifacts of each release on the branch whose GitHub Release has no assets yet, one at a time, oldest first, looking back from the pushed commit until a release that has assets, whose commit has no `scripts/release-artifacts/build`, or whose tag has an earlier tag prefix. A release that fails does not stop the others, and the next push retries it; one run of the workflow runs at a time. The project supplies three executable scripts and no workflow logic. Each runs from a checkout of the release commit with `RELEASE_TAG`, `RELEASE_VERSION`, `RELEASE_SHA`, and `RELEASE_ARTIFACTS` set:

- `scripts/release-artifacts/build` writes unsigned files to the `$RELEASE_ARTIFACTS` directory, with a read-only token and no secrets.
- `scripts/release-artifacts/sign` signs them in place, on a fresh runner in the `--environment` environment. Only this step receives the `--secrets`, each as a `0600` file named after the secret in the `$RELEASE_SECRETS` directory, which is removed afterwards whether or not signing succeeds. Use a script that does nothing when no signing is needed.
- `scripts/release-artifacts/verify` checks the signed files. It must fail when any check fails, including when a tool it runs fails.

The workflow supplies the release checks. `cargo:release:artifacts:pending` runs from the release branch, never from the commit it checks, and accepts a tag only when it names a commit on `origin/BRANCH` whose `Release:` trailer requests that tag and whose workspace version matches it. The build and sign jobs check out that commit by its SHA, not by the tag. The final job runs no project code: it checks that the tag still names the commit and uploads every file in `$RELEASE_ARTIFACTS` to the GitHub Release, failing rather than replacing an existing asset, so delete an asset before rebuilding it. Each step has a timeout, 5 minutes, or 30 for the build, which runs the project's build script from scratch.

Protect the signing environment like `crates-io`: `cargo bake cargo:setup:github:apply --environment NAME` restricts it to the release branch, which keeps runs from other branches away from its secrets, and sets its reviewers. Add the secrets with `gh secret set SECRET --env NAME`. Maintainers may approve their own deployments, so the protection rests on the release branch, the immutable release commit, and verification rather than on a second person. `--branch`, `--filename`, and `--force` work as for `cargo:setup:workflow`.

## Trusted publishing

After a package has been published once, crates.io allows its owners to register a GitHub Actions trusted publisher. Preview and apply the configuration with:

```sh
cargo bake cargo:trusted-publishing:plan bake
export CARGO_REGISTRY_TOKEN=...
cargo bake cargo:trusted-publishing:configure bake
```

The token must have the crates.io **Trusted Publishing** endpoint scope. For `bootstrap`, it also needs permission to publish the selected crate because the task passes the same `CARGO_REGISTRY_TOKEN` to Cargo and the crates.io API. The request uses Cargo's raw token value in the `Authorization` header. It is read from the environment, never placed in command arguments or printed. The desired configuration is inferred from `origin` and includes `publish.yml` and `crates-io` by default. Re-running configuration is idempotent.

For a crate that has not yet been published, `cargo:bootstrap PACKAGE` performs the initial `cargo publish --locked --package PACKAGE`, then registers the trusted publisher. This is an explicit publication task: review package contents and release state first. If the upload succeeds but publisher setup fails, the error identifies the follow-up configure task. It does not enable trusted-publishing-only mode automatically. Once the GitHub workflow succeeds, you can enable that registry requirement:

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

Prepare a release with `cargo bake cargo:release:patch` (or `minor`, `major`, or `bump --version X.Y.Z`) from a clean checkout of `main`; it bumps the version, commits with the `Release: vVERSION` trailer, validates the candidate, and opens the pull request. After review and merge, GitHub Actions publishes the release when the configured `crates-io` environment approves it, then creates or updates the matching GitHub Release from `releases.md`. Follow the shared [Releasing skill](https://github.com/base-rs/base-project/blob/main/context/releasing.md) for the standard process.

## Releases

<!-- bake-readme:releases:start -->

See [releases.md](releases.md) for the full release history.

### v0.14.1

- Give every step of the generated release artifacts workflow a timeout, 5 minutes, or 30 for the build, so that a stalled step fails in minutes rather than at its job's timeout. ([#90](https://github.com/base-rs/bake-cargo/pull/90))
- Give every step of the generated publishing workflow a timeout, 5 minutes, or 10 for the tests, so that a stalled step fails in minutes rather than at its job's timeout. ([#89](https://github.com/base-rs/bake-cargo/pull/89))
- Update bake to 0.30. ([#88](https://github.com/base-rs/bake-cargo/pull/88))

### v0.14.0

- Mark the release tasks text, and require bake 0.29. ([#86](https://github.com/base-rs/bake-cargo/pull/86))
- Update the task tooling to bake 0.25, bake-cargo 0.13.1, and base-project 0.1.16. ([#85](https://github.com/base-rs/bake-cargo/pull/85))

### v0.13.1

- Name the managed rulesets after bake-cargo, and rename them from their former Socketry names. ([#83](https://github.com/base-rs/bake-cargo/pull/83))

<!-- bake-readme:releases:end -->

## See Also

- [`bake`](https://github.com/base-rs/bake).

- [`bake-releases-cargo`](https://github.com/base-rs/bake-releases-cargo).

## Contributing

Please open an issue or pull request on [GitHub](https://github.com/base-rs/bake-cargo).

### Agent Context

Run `cargo bake agent:context:install` to install shared context and skills. Read `.agents/context/index.md` to find relevant guides, follow `agents.md` if present, and apply skills under `.agents/skills/`. The installer preserves repository-owned `agents.md`; it does not create or regenerate that file.
