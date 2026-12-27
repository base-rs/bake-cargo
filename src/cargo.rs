// Released under the MIT License.
// Copyright, 2026, by Samuel Williams.

use bake::{Context, Error, Result};
use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WorkspacePackage {
    pub name: String,
    pub version: String,
    pub manifest_path: String,
}

pub(crate) fn workspace_packages(context: &Context) -> Result<Vec<WorkspacePackage>> {
    let output = command(context, ["metadata", "--format-version", "1", "--no-deps"])?;
    let metadata: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| Error::new(format!("could not parse Cargo metadata: {error}")))?;
    let packages = metadata
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::new("Cargo metadata did not contain a packages array"))?;

    let mut result = Vec::new();
    for package in packages {
        let publishable = match package.get("publish") {
            None | Some(Value::Null) | Some(Value::Bool(true)) => true,
            Some(Value::Bool(false)) => false,
            Some(Value::Array(registries)) => registries
                .iter()
                .any(|registry| registry.as_str() == Some("crates-io")),
            Some(_) => true,
        };
        if !publishable {
            continue;
        }
        let name = package
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::new("Cargo metadata package has no name"))?;
        let version = package
            .get("version")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::new(format!("Cargo metadata package {name:?} has no version")))?;
        let manifest_path = package
            .get("manifest_path")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                Error::new(format!(
                    "Cargo metadata package {name:?} has no manifest path"
                ))
            })?;
        result.push(WorkspacePackage {
            name: name.to_owned(),
            version: version.to_owned(),
            manifest_path: manifest_path.to_owned(),
        });
    }

    result.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(result)
}

pub(crate) fn package_by_name(context: &Context, name: &str) -> Result<WorkspacePackage> {
    workspace_packages(context)?
        .into_iter()
        .find(|package| package.name == name)
        .ok_or_else(|| {
            Error::new(format!(
                "publishable package {name:?} was not found in the workspace"
            ))
        })
}

pub(crate) fn run_cargo<const COUNT: usize>(
    context: &Context,
    arguments: [&str; COUNT],
) -> Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = context.command(cargo);
    command.args(arguments);
    let status = command.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::new(format!(
            "cargo {} failed: {status}",
            arguments.join(" ")
        )))
    }
}

pub(crate) fn run_cargo_arguments(context: &Context, arguments: &[String]) -> Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = context.command(cargo).args(arguments).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::new(format!(
            "cargo {} failed: {status}",
            arguments.join(" ")
        )))
    }
}

fn command<const COUNT: usize>(
    context: &Context,
    arguments: [&str; COUNT],
) -> Result<std::process::Output> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = context.command(cargo);
    let output = command.args(arguments).output()?;
    if !output.status.success() {
        return Err(Error::new(format!(
            "cargo {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output)
}

/// The publish workflow's job that calls the release artifacts workflow, added when the project has one.
const ARTIFACTS_JOB: &str = "
  # Build, sign, and attach the release artifacts of the commit just released. A called
  # workflow sees its signing environment's secrets only when they are inherited; only its
  # sign step refers to them, so the build never receives them.
  artifacts:
    needs: [check, publish]
    permissions:
      contents: write
    uses: ./.github/workflows/__ARTIFACTS__
    with:
      sha: ${{ inputs.sha }}
    secrets: inherit
";

pub(crate) fn publish_workflow(
    packages: &[WorkspacePackage],
    branch: &str,
    filename: &str,
    artifacts: Option<&str>,
) -> Result<String> {
    let first = packages
        .first()
        .ok_or_else(|| Error::new("the workspace has no publishable packages"))?;
    let version = first.version.as_str();
    if packages.iter().any(|package| package.version != version) {
        return Err(Error::new(
            "workspace release publishing requires every publishable package to share one version",
        ));
    }
    crate::github::validate_branch(branch)?;

    let artifacts_job = artifacts
        .map(|artifacts| crate::artifacts::render(ARTIFACTS_JOB, &[("__ARTIFACTS__", artifacts)]))
        .unwrap_or_default();
    Ok(crate::artifacts::render(
        include_str!("publish.yml"),
        &[
            ("__BRANCH__", branch),
            ("__FILENAME__", filename),
            ("__BAKE_VERSION__", crate::BAKE_LAUNCHER_VERSION),
            ("__ARTIFACTS_JOB__", &artifacts_job),
        ],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Environment, Project, shell_quote, workflow_steps};

    fn cargo_output(project: &Project, environment: &mut Environment, output: &str) {
        let output = project.write("metadata.json", output);
        let script = format!("#!/bin/sh\ncat {}\n", shell_quote(&output));
        let cargo = project.executable("cargo-output", &script);
        environment.set("CARGO", cargo.as_os_str());
    }

    fn workspace(project: &Project) {
        project.write(
            "Cargo.toml",
            r#"[workspace]
members = ["crates/alpha", "crates/private", "crates/registry"]
resolver = "3"
"#,
        );
        project.write(
            "crates/alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\nversion = \"1.2.3\"\nedition = \"2024\"\n",
        );
        project.write("crates/alpha/src/lib.rs", "// fixture\n");
        project.write(
            "crates/private/Cargo.toml",
            "[package]\nname = \"private\"\nversion = \"1.2.3\"\nedition = \"2024\"\npublish = false\n",
        );
        project.write("crates/private/src/lib.rs", "// fixture\n");
        project.write(
            "crates/registry/Cargo.toml",
            "[package]\nname = \"registry\"\nversion = \"1.2.3\"\nedition = \"2024\"\npublish = [\"internal\"]\n",
        );
        project.write("crates/registry/src/lib.rs", "// fixture\n");
    }

    #[test]
    fn reads_only_crates_io_publishable_packages_from_a_workspace() {
        let _environment = Environment::new();
        let project = Project::new();
        workspace(&project);
        let context = project.context();

        let packages = workspace_packages(&context).unwrap();
        assert_eq!(
            packages
                .iter()
                .map(|package| package.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha"]
        );
        assert_eq!(packages[0].version, "1.2.3");
        assert!(
            packages[0]
                .manifest_path
                .ends_with("crates/alpha/Cargo.toml")
        );
        assert_eq!(package_by_name(&context, "alpha").unwrap().name, "alpha");
        assert!(package_by_name(&context, "private").is_err());
    }

    #[test]
    fn discovers_workspace_packages_using_cargo_from_path() {
        let mut environment = Environment::new();
        environment.remove("CARGO");
        let project = Project::new();
        project.single_package("fixture", "1.2.3");

        let packages = workspace_packages(&project.context()).unwrap();

        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].name, "fixture");
    }

    #[test]
    fn cargo_commands_report_invalid_metadata_and_process_failures() {
        let mut environment = Environment::new();
        let project = Project::new();
        let invalid_json =
            project.executable("cargo-invalid-json", "#!/bin/sh\nprintf 'not json'\n");
        environment.set("CARGO", invalid_json.as_os_str());
        assert!(
            workspace_packages(&project.context())
                .unwrap_err()
                .to_string()
                .contains("could not parse Cargo metadata")
        );

        let invalid_packages = project.executable(
            "cargo-invalid-packages",
            "#!/bin/sh\nprintf '%s' '{\"packages\":{}}'\n",
        );
        environment.set("CARGO", invalid_packages.as_os_str());
        assert!(
            workspace_packages(&project.context())
                .unwrap_err()
                .to_string()
                .contains("packages array")
        );

        let failed = project.executable(
            "cargo-failed",
            "#!/bin/sh\necho fixture failure >&2\nexit 7\n",
        );
        environment.set("CARGO", failed.as_os_str());
        assert!(
            run_cargo(&project.context(), ["publish", "--locked"])
                .unwrap_err()
                .to_string()
                .contains("cargo publish --locked failed")
        );
        assert!(
            run_cargo_arguments(
                &project.context(),
                &["package".to_owned(), "--locked".to_owned()]
            )
            .unwrap_err()
            .to_string()
            .contains("cargo package --locked failed")
        );

        let missing = project.root().join("missing-cargo");
        environment.set("CARGO", missing.as_os_str());
        assert!(run_cargo(&project.context(), ["check"]).is_err());
        assert!(run_cargo_arguments(&project.context(), &["check".to_owned()]).is_err());
        assert!(workspace_packages(&project.context()).is_err());
        assert!(package_by_name(&project.context(), "fixture").is_err());
    }

    #[test]
    fn accepts_publish_registry_lists_when_crates_io_is_included() {
        let _environment = Environment::new();
        let project = Project::new();
        project.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/alpha\"]\nresolver = \"3\"\n",
        );
        project.write(
            "crates/alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\nversion = \"1.2.3\"\nedition = \"2024\"\npublish = [\"alternate\", \"crates-io\"]\n",
        );
        project.write("crates/alpha/src/lib.rs", "// fixture\n");

        assert_eq!(
            workspace_packages(&project.context()).unwrap()[0].name,
            "alpha"
        );
    }

    #[test]
    fn parses_cargo_publish_metadata_variants_and_sorts_packages() {
        let mut environment = Environment::new();
        let project = Project::new();
        cargo_output(
            &project,
            &mut environment,
            r#"{"packages":[
                {"name":"zeta","version":"1.0.0","manifest_path":"zeta/Cargo.toml"},
                {"name":"internal","version":"1.0.0","manifest_path":"internal/Cargo.toml","publish":["private"]},
                {"name":"alpha","version":"1.0.0","manifest_path":"alpha/Cargo.toml","publish":null},
                {"name":"enabled","version":"1.0.0","manifest_path":"enabled/Cargo.toml","publish":true},
                {"name":"disabled","version":"1.0.0","manifest_path":"disabled/Cargo.toml","publish":false},
                {"name":"unknown","version":"1.0.0","manifest_path":"unknown/Cargo.toml","publish":{"registry":"custom"}}
            ]}"#,
        );

        let packages = workspace_packages(&project.context()).unwrap();
        assert_eq!(
            packages
                .iter()
                .map(|package| package.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "enabled", "unknown", "zeta"]
        );
    }

    #[test]
    fn rejects_incomplete_package_metadata() {
        let mut environment = Environment::new();
        let project = Project::new();
        for (metadata, expected) in [
            (r#"{"packages":[{}]}"#, "has no name"),
            (r#"{"packages":[{"name":"alpha"}]}"#, "has no version"),
            (
                r#"{"packages":[{"name":"alpha","version":"1.0.0"}]}"#,
                "has no manifest path",
            ),
        ] {
            cargo_output(&project, &mut environment, metadata);
            assert!(
                workspace_packages(&project.context())
                    .unwrap_err()
                    .to_string()
                    .contains(expected)
            );
        }
    }

    #[test]
    fn uses_cargo_from_path_when_the_cargo_environment_variable_is_absent() {
        let mut environment = Environment::new();
        environment.remove("CARGO");
        let project = Project::new();
        project.single_package("fixture", "1.2.3");
        run_cargo(&project.context(), ["--version"]).unwrap();
        run_cargo_arguments(&project.context(), &["--version".to_owned()]).unwrap();
        assert!(workspace_packages(&project.context()).is_ok());
    }

    fn package(name: &str, version: &str) -> WorkspacePackage {
        WorkspacePackage {
            name: name.to_owned(),
            version: version.to_owned(),
            manifest_path: format!("{name}/Cargo.toml"),
        }
    }

    #[test]
    fn generated_workflow_checks_changes_and_publishes_merged_version_raises() {
        let workflow = publish_workflow(
            &[package("first", "1.2.3"), package("second", "1.2.3")],
            "main",
            "publish.yml",
            None,
        )
        .unwrap();

        assert!(!workflow.contains("__"));
        assert!(!workflow.contains("  push:"));
        assert!(!workflow.contains("github.event.before"));
        assert!(!workflow.contains("Release:"));
        assert!(workflow.contains(
            "  pull_request:\n    branches:\n      - main\n    types: [opened, synchronize, reopened, closed]\n"
        ));
        assert!(workflow.contains("  merge_group:\n    types: [checks_requested]\n"));
        assert!(workflow.contains("  workflow_dispatch:\n    inputs:\n      sha:\n"));
        assert!(workflow.contains(&format!(
            "cargo install cargo-bake --version {} --locked",
            crate::BAKE_LAUNCHER_VERSION
        )));
        assert!(!workflow.contains("cargo install bake"));
        assert_eq!(workflow.matches("persist-credentials: false").count(), 3);

        // The check job runs for pull requests and the merge queue, and for a merged commit on main.
        assert!(workflow.contains("(github.event_name == 'pull_request' && github.event.action != 'closed') ||\n      github.event_name == 'merge_group' ||\n      (github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main')"));
        assert!(workflow.contains("          ref: ${{ inputs.sha }}\n          fetch-depth: 0\n"));
        // Both jobs that run a dispatched commit's code check first, in plain shell, that the
        // commit was merged, because anyone who can dispatch the workflow chooses the commit.
        let gate = "          test \"$(git rev-parse HEAD)\" = \"$RELEASE_SHA\"\n          if ! git rev-list --first-parent refs/remotes/origin/main | grep -xF \"$RELEASE_SHA\" > /dev/null; then\n";
        assert_eq!(workflow.matches(gate).count(), 2);
        assert!(!workflow.contains("grep -q"));
        for job in ["\n  check:\n", "\n  publish:\n"] {
            let start = workflow.find(job).unwrap();
            let body = &workflow[start..];
            // Jobs are separated by a blank line.
            let body = &body[..body[1..].find("\n\n").map_or(body.len(), |end| end + 1)];
            let gate = body.find(gate).expect("each job checks the commit");
            assert!(gate < body.find("dtolnay/rust-toolchain").unwrap(), "{job}");
            assert!(gate < body.find("cargo ").unwrap(), "{job}");
        }
        assert!(workflow.contains(
            "BAKE_SHA: ${{ inputs.sha || github.event.pull_request.head.sha || github.event.merge_group.head_sha }}"
        ));
        assert!(
            workflow
                .contains("run: cargo bake --locked cargo:release:detect --sha \"$BAKE_SHA\"\n")
        );
        assert!(workflow.contains("Validate release candidate"));
        assert!(workflow.contains("cargo bake --locked cargo:release\n"));
        assert!(workflow.contains("cargo test --workspace --locked"));
        assert!(workflow.contains(
            "if: github.event_name == 'workflow_dispatch' && steps.detect.outputs.release == 'true'\n        run: cargo test"
        ));

        // Only a dispatched run on main publishes, after checking the commit.
        assert!(workflow.contains(
            "if: github.event_name == 'workflow_dispatch' && needs.check.outputs.release == 'true'"
        ));
        assert!(workflow.contains("environment: crates-io"));
        assert!(workflow.contains("    concurrency: release-${{ inputs.sha }}\n"));
        assert!(workflow.contains("contents: write"));
        assert!(workflow.contains("id-token: write"));
        assert!(workflow.contains(
            "cargo bake --locked cargo:release:check --version \"$BAKE_VERSION\" --sha \"$BAKE_SHA\" --branch main\n"
        ));
        assert!(workflow.contains("if: steps.packages.outputs.has_packages == 'true'"));
        assert!(workflow.contains("if: failure() && steps.auth.outcome == 'failure'"));
        assert!(workflow.contains("cargo bake cargo:trusted-publishing:configure PACKAGE"));
        assert!(workflow.contains(
            "cargo bake --locked cargo:release:publish --version \"$BAKE_VERSION\" --sha \"$BAKE_SHA\" --branch main\n"
        ));
        assert!(!workflow.contains("cargo:publish:pending"));
        assert_eq!(workflow.matches("GH_TOKEN: ${{ github.token }}").count(), 3);

        // A merged pull request that changes a Cargo manifest dispatches the workflow, with no secrets.
        assert!(workflow.contains(
            "github.event.action == 'closed' &&\n      github.event.pull_request.merged"
        ));
        assert!(
            workflow.contains("    permissions:\n      actions: write\n      contents: read\n")
        );
        assert!(workflow.contains(
            "ref: ${{ github.event.pull_request.merge_commit_sha }}\n          fetch-depth: 2\n"
        ));
        assert!(workflow.contains("git diff --quiet HEAD^1 HEAD -- ':(glob)**/Cargo.toml'"));
        assert!(workflow.contains(
            "if ! gh workflow run publish.yml --repo \"$GITHUB_REPOSITORY\" --ref main -f sha=\"$MERGED_SHA\"; then\n"
        ));
        assert!(
            workflow.contains(
                "start it with: gh workflow run publish.yml --ref main -f sha=$MERGED_SHA"
            )
        );
        assert!(!workflow.contains("secrets."));
        assert!(!workflow.contains("  artifacts:"));
        assert!(workflow.ends_with("$GITHUB_STEP_SUMMARY\"\n"));
    }

    #[test]
    fn generated_workflow_calls_the_release_artifacts_workflow_with_the_released_commit() {
        let workflow = publish_workflow(
            &[package("first", "1.2.3")],
            "trunk",
            "release.yml",
            Some("signed-artifacts.yml"),
        )
        .unwrap();

        assert!(!workflow.contains("__"));
        assert!(
            workflow
                .contains("gh workflow run release.yml --repo \"$GITHUB_REPOSITORY\" --ref trunk")
        );
        assert!(workflow.ends_with(
            "\n  artifacts:\n    needs: [check, publish]\n    permissions:\n      contents: write\n    uses: ./.github/workflows/signed-artifacts.yml\n    with:\n      sha: ${{ inputs.sha }}\n    secrets: inherit\n"
        ));
    }

    #[test]
    fn generated_workflow_gives_every_step_a_timeout() {
        let workflow =
            publish_workflow(&[package("first", "1.2.3")], "main", "publish.yml", None).unwrap();
        let steps = workflow_steps(&workflow);

        assert_eq!(steps.len(), 19);
        for (step, next) in steps {
            let expected = if step == "      - name: Run tests" {
                "        timeout-minutes: 10"
            } else {
                "        timeout-minutes: 5"
            };
            assert_eq!(next, expected, "{step}");
        }
    }

    #[test]
    fn generated_workflow_requires_a_shared_workspace_version() {
        assert!(
            publish_workflow(
                &[package("first", "1.2.3"), package("second", "1.2.4")],
                "main",
                "publish.yml",
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn generated_workflow_rejects_empty_package_lists_and_bad_branch_names() {
        assert!(
            publish_workflow(&[], "main", "publish.yml", None)
                .unwrap_err()
                .to_string()
                .contains("no publishable packages")
        );
        assert!(
            publish_workflow(
                &[package("first", "1.2.3")],
                "release/1.2.3",
                "publish.yml",
                None
            )
            .unwrap_err()
            .to_string()
            .contains("branch")
        );
    }
}
