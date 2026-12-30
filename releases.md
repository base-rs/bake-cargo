# Releases

## v0.16.2

- Commit the release notes that the version hook creates for a project's first release. ([#106](https://github.com/base-rs/bake-cargo/pull/106))

## v0.16.1

- Bump versions in inline manifest tables as in header ones. ([#104](https://github.com/base-rs/bake-cargo/pull/104))
- Read inherited workspace versions and publish settings from inline tables too. ([#102](https://github.com/base-rs/bake-cargo/pull/102))
- Allow auto-merge in `cargo:setup:github:apply`, so that `gh pr merge` can add a pull request to the merge queue. ([#101](https://github.com/base-rs/bake-cargo/pull/101))
- Update bake-releases to 0.3.15, base-project to 0.2.0, bake-test to 0.4.3 and bake to 0.30.1. ([#100](https://github.com/base-rs/bake-cargo/pull/100))

## v0.16.0

**Breaking changes**

- the tasks add a merge queue by default, and a managed branch ruleset that already has one gets the standard parameters. Nothing in base-rs changes, because base-markdown's and tomori's queues already use them. The tasks also refuse a required check that no job reports in a workflow that runs on `merge_group`. With the default `--checks`, that includes a project without a `test-result` job. Add `merge_group: {types: [checks_requested]}` to the `on:` of `test.yml` and any other workflow with a required job (the generated `publish.yml` has it), or pass `--checks` for the checks its jobs report, merge that, then run the setup again from an up-to-date checkout. Only a repository that cannot have a merge queue, such as one owned by a user or a private repository on a plan without merge queues, should pass `--merge-queue false`. ([#96](https://github.com/base-rs/bake-cargo/pull/96))

**Changes**

- Compare release versions only across the packages that the base could already publish. ([#98](https://github.com/base-rs/bake-cargo/pull/98))
- Give the branch ruleset a merge queue by default in `cargo:setup:github:apply`. ([#96](https://github.com/base-rs/bake-cargo/pull/96))
- Update serde to 1.0.230, replacing the yanked 1.0.229. ([#95](https://github.com/base-rs/bake-cargo/pull/95))

## v0.15.0

**Breaking changes**

- Releases need regenerated workflows. After updating, run `cargo bake cargo:setup:workflow --force true`, first running `cargo bake cargo:setup:artifacts --force true --environment NAME --secrets NAME` in the same pull request when the project attaches release artifacts, because the earlier artifacts workflow cannot be called; then run `cargo bake cargo:setup:github:apply`, and again with `--environment NAME` for the signing environment, which restricts each environment to `main` and removes its required reviewers. The setup tasks no longer take `--reviewers`, and `bake.release.reviewers` in Cargo metadata is ignored with a warning. `cargo:publish:pending` is removed, so an earlier `publish.yml` fails until it is regenerated; regenerate the workflows in the same pull request that updates Bake Cargo. The managed branch ruleset now requires its checks to be reported by GitHub Actions, so a `--checks` name reported by another app or as a commit status can no longer be required. `cargo:bootstrap` no longer takes a package. Release commits no longer carry a `Release:` trailer, and `cargo:release:bump` no longer accepts the current version. ([#93](https://github.com/base-rs/bake-cargo/pull/93))

**Changes**

- Publish a release when its pull request merges, with no `Release:` trailer or environment approval. ([#93](https://github.com/base-rs/bake-cargo/pull/93))

## v0.14.1

- Give every step of the generated release artifacts workflow a timeout, 5 minutes, or 30 for the build, so that a stalled step fails in minutes rather than at its job's timeout. ([#90](https://github.com/base-rs/bake-cargo/pull/90))
- Give every step of the generated publishing workflow a timeout, 5 minutes, or 10 for the tests, so that a stalled step fails in minutes rather than at its job's timeout. ([#89](https://github.com/base-rs/bake-cargo/pull/89))
- Update bake to 0.30. ([#88](https://github.com/base-rs/bake-cargo/pull/88))

## v0.14.0

- Mark the release tasks text, and require bake 0.29. ([#86](https://github.com/base-rs/bake-cargo/pull/86))
- Update the task tooling to bake 0.25, bake-cargo 0.13.1, and base-project 0.1.16. ([#85](https://github.com/base-rs/bake-cargo/pull/85))

## v0.13.1

- Name the managed rulesets after bake-cargo, and rename them from their former Socketry names. ([#83](https://github.com/base-rs/bake-cargo/pull/83))

## v0.13.0

- Give the release pull request and publication results readable text forms. ([#80](https://github.com/base-rs/bake-cargo/pull/80))
- Run tasks with bake::main(), which reports errors through base-console. ([#79](https://github.com/base-rs/bake-cargo/pull/79))

## v0.12.0

- Log release and publishing side effects, and add cargo:release:publish --dry. ([#77](https://github.com/base-rs/bake-cargo/pull/77))
- Explain how to finish a release when GitHub refuses the tag for changed workflows. ([#76](https://github.com/base-rs/bake-cargo/pull/76))
- Accept any `bake`, `bake-releases`, and `bake-license` from their current minimums, without upper bounds. ([#75](https://github.com/base-rs/bake-cargo/pull/75))

## v0.11.1

- Install the Bake launcher from the `cargo-bake` package, pinned to 0.3.0, in generated workflows. ([#73](https://github.com/base-rs/bake-cargo/pull/73))

## v0.11.0

**Breaking changes**

- `cargo:release:detect` fails when the release's section of `releases.md` is not the one `releases:update` generates from the target branch's history. A release pull request whose notes were edited by hand, or that was opened before another change was merged, must be prepared again with `cargo:release:*` from the updated branch. ([#71](https://github.com/base-rs/bake-cargo/pull/71))

**Changes**

- Verify generated release notes when detecting a release, and refuse to start a release with nothing to release. ([#71](https://github.com/base-rs/bake-cargo/pull/71))

## v0.10.0

- Allow only squash merges in `cargo:setup:github:apply`, which now disables merge commits and rebase merging in the repository settings and allows only `squash` in the branch ruleset's pull request rule, so release notes can be generated from squash commit subjects. Rerun the task, after reviewing `cargo:setup:github:plan`, to update an existing repository.
- Keep the rules of an existing managed ruleset that `cargo:setup:github:apply` does not set, such as a merge queue with its parameters, instead of dropping them when replacing the ruleset, and show them in `cargo:setup:github:plan`. Without `--approvals`, an existing branch ruleset now keeps its required approvals rather than being reset to none; a new ruleset still requires none. Conditions, bypass actors, and the rules the task sets, including required status checks, are still replaced, so rerunning the task restores the administrator pull request bypass and the release tag `update` rule, added in v0.8.0, in rulesets saved by older versions or edited by hand; review the plan for these changes.

## v0.9.3

- Install Bake launcher 0.20.2 in generated `publish.yml` and `release-artifacts.yml` workflows. Existing workflows keep their pinned version until regenerated with `--force true`, passing `cargo:setup:artifacts` its original `--environment` and `--secrets`, or until their `cargo install bake --version` lines are updated.
- Require `bake` 0.20 or later, instead of any 0.x version, so that Cargo resolves this crate to the same `bake` as a task package that requires `bake` 0.20.2. In a workspace whose `rust-version` is below the 1.88 that `bake` 0.20.2 declares, Cargo resolved the old requirement to `bake` 0.19.2, which declares none, and the task package failed to compile against two `bake` versions.

## v0.9.2

- Refresh the bumped packages' versions in the repository's other tracked `Cargo.lock` files, such as those of benchmark or fuzz workspaces excluded from the released one, when a `cargo:release:*` task bumps the version, and commit them with the release. A lockfile changes only when its workspace reaches a bumped package through path dependencies, and only those packages' versions change, so `--locked` builds of nested workspaces keep working without amending the release commit by hand.
- Declare Rust 1.88 as the minimum supported version in `rust-version`, as required by the let-chains in this crate and in `bake` 0.20, and by the `icu_*` crates that `ureq` uses through `url`.

## v0.9.1

- Record in generated `publish.yml` and `release-artifacts.yml` workflows, as a `# SECURITY:` comment, why their actions are pinned to release tags rather than commit SHAs, so security audits of projects using them can rely on the stated assumption.

## v0.9.0

- Install a pinned Bake launcher version in generated `publish.yml` and `release-artifacts.yml` workflows, check out without persisting credentials in `publish.yml`, and, in GitHub Actions, authenticate `cargo:release:publish`'s tag push with `GH_TOKEN` through an environment-reading credential helper scoped to the GitHub server. Regenerate existing workflows with `cargo:setup:workflow --force true` after reviewing them.
- Let `cargo:release:bump` prepare a first release of the version already in the manifests, while no workspace package has it on crates.io and its release tag does not exist, instead of requiring a hand-made release commit.
- Keep the leading `=`, `^`, `~`, or `>=` operator when release tasks bump a local dependency requirement, so an exact pin such as `=0.1.0` between packages that release together becomes `=0.1.1` instead of a caret requirement.

## v0.8.0

- Add `cargo:setup:artifacts`, which generates a `release-artifacts.yml` workflow that builds, signs, verifies, and attaches project-specific files to the GitHub Release from the released commit, and `cargo:release:artifacts:detect`, which checks that the commit is on the release branch and matches the tag and version. Projects supply only `scripts/release-artifacts/build`, `sign`, and `verify`; signing secrets reach only the sign step, on a runner that never ran the build.
- Block updates to release tags, as well as deletion, in the release tag ruleset that `cargo:setup:github:apply` manages, so nobody can move a published tag to another commit.

## v0.7.0

- Add `cargo:release:patch`, `cargo:release:minor`, `cargo:release:major`, and `cargo:release:bump --version X.Y.Z`, which from a clean checkout of the release branch create a `release-{tag}` branch, bump the version, commit with the `Release: {tag}` trailer, validate the candidate, push, and open the release pull request with the release notes and trailer as its body.
- Remove the `cargo:version:patch`, `cargo:version:minor`, `cargo:version:major`, and `cargo:version:bump` tasks. The `cargo:release:*` tasks perform the same version update and run the `cargo:after_version_bump` hook, so a release is one command followed by review and merge.
- Set the repository's squash merge commit title and message to the pull request title and body in `cargo:setup:github:apply`, and show the setting in `cargo:setup:github:plan`, so the release trailer survives a squash merge with review fix-ups.

## v0.6.1

- Fail `cargo:setup:github:apply` before changing anything when a reviewer team cannot access the repository, printing the command that grants access, and list such teams in `cargo:setup:github:plan`. After saving the environment, read it back and fail when GitHub has silently dropped a requested reviewer.

## v0.6.0

- Require no pull request approvals by default in `cargo:setup:github`, so maintainers merge their own pull requests once checks pass. Pass `--approvals N` to require independent review.
- Restrict a publishing environment that deploys from all branches to the protected release branch, keeping existing branch policies.
- Require approval before running workflows for first-time contributors' fork pull requests, keeping a stricter existing policy.

## v0.5.4

- Depend on `base-markdown` under the `base-rs` organization, replacing `core-markdown`.
- Require migrated Bake License and Bake Releases dependencies.

## v0.5.3

- Support configurable release tag prefixes, including matching release notes, trailers, GitHub Releases, and tag protections. Existing projects continue to use `v` by default.

## v0.5.2

- Migrate to the source-backed `core-markdown` document AST, preserving supported Markdown behavior and source bytes.

## v0.5.1

- Use `core-markdown` in place of `socketry-markdown`.
- Require `bake-license` and `bake-releases` versions that also use `core-markdown`.

## v0.5.0

- Require an explicit `Release: vVERSION` Git trailer to request publication; version changes alone no longer trigger a release. Regenerate the publishing workflow to validate PR-head trailers against the merged candidate, and preserve the trailer when squash merging.
- Allow renamed packages to begin their own version history.
- Install the Bake launcher from the `bake` crate in generated publishing workflows.

## v0.4.3

- Align the readme title, release instructions, and related project links.

## v0.4.2

- Adopt `socketry-project` 0.3.7 for shared project tasks and Markdown normalization.
- Require the aggregate test and coverage result for pull request merges.
- Require publishing checks and test results by default when configuring repository protections.
- Update Bake usage examples and agent context guidance.

## v0.4.1

- Treat a missing base Cargo manifest as the initial package release.

## v0.4.0

- Remove the temporary `releases:github:release` compatibility alias in favor of `cargo:releases:github:release`.
- Replace the inline publish workflow release scripts with standard Bake Cargo tasks for detection, validation, publishing, tagging, and GitHub Release sync.

## v0.3.0

- Remove the redundant `bake_cargo::cargo` module. Task functions are available from the crate root and semantic modules; registered `cargo:*` names remain unchanged.

## v0.2.10

- Declare compatibility with the Bake 0.x API so task libraries can share one task registry when upgrading to crate-derived task namespaces.

## v0.2.9

- Expose `cargo:releases:github:release` as the canonical GitHub release task and retain `releases:github:release` as a temporary compatibility alias. Both names work with existing Bake versions and crate-derived namespaces.

## v0.2.8

- Move the shared Rust release process to `socketry-project` and remove the duplicate publishing context from Bake Cargo.
- Preserve repository-admin bypass for pull request merges when applying branch rulesets.

## v0.2.7

- Use the pull request base commit when detecting release changes.

## v0.2.6

- Validate release headings from parsed Markdown in both Bake and the publishing workflow.

## v0.2.5

- Document local path dependencies for private same-repository Bake packages.

## v0.2.4

- Create and synchronize GitHub Releases from `releases.md` after crates.io publication.

## v0.2.3

- Switch the runtime dependency from `socketry-bake` to `bake` 0.17.0.

## v0.2.2

- Correct the bootstrap task name in publishing guidance.

## v0.2.1

- Add Bake Agent Context tasks to the project's development executable.
- Link the shared Rust context guidance from the README.
- Allow the workflow initiator to approve the crates.io deployment.
- Use the generated `check` job as the default required branch check.

## v0.2.0

- Add an optional `cargo:after_version_bump` project hook for version-specific automation.

## v0.1.0

- Rename the Cargo task library to `bake-cargo` and give its tasks a Cargo namespace.
- Let project-local hooks compose license and release-note updates after Cargo version changes.
- Keep `bake-releases` focused on release-document tasks.
- Publish Cargo workspaces after reviewed release changes merge to the configured branch.
- Require environment reviewers before publishing and create version tags after successful uploads.
- Turn `cargo:release` into a release-candidate check instead of creating tags.
- Generate workflows that discover workspace packages dynamically.
- Move the Cargo, GitHub, and crates.io release tasks into their own repository.
- Support Cargo workspace discovery, publishing workflow setup, and trusted publishing.
- Add shared workspace version bumps and a tag-based release task.
- Skip package versions already published when running generated release workflows.
