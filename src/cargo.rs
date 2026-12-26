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

/// Read the GitHub environment reviewers configured in Cargo metadata.
/// Workspace metadata takes precedence, with package metadata as a fallback
/// for single-package projects.
pub(crate) fn release_reviewers(context: &Context) -> Result<Vec<String>> {
    let output = command(context, ["metadata", "--format-version", "1", "--no-deps"])?;
    let metadata: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| Error::new(format!("could not parse Cargo metadata: {error}")))?;

    reviewers_from_metadata(&metadata)
}

fn reviewers_from_metadata(metadata: &Value) -> Result<Vec<String>> {
    if let Some(reviewers) = metadata
        .get("metadata")
        .and_then(|value| value.get("bake"))
        .and_then(|value| value.get("release"))
        .and_then(|value| value.get("reviewers"))
    {
        return parse_reviewers(reviewers);
    }

    let workspace_root = metadata
        .get("workspace_root")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::new("Cargo metadata did not contain a workspace root"))?;
    let root_manifest = std::path::Path::new(workspace_root).join("Cargo.toml");
    let root_package_reviewers = metadata
        .get("packages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|package| {
            package
                .get("manifest_path")
                .and_then(Value::as_str)
                .is_some_and(|manifest| std::path::Path::new(manifest) == root_manifest)
        })
        .and_then(|package| package.get("metadata"))
        .and_then(|value| value.get("bake"))
        .and_then(|value| value.get("release"))
        .and_then(|value| value.get("reviewers"));

    match root_package_reviewers {
        Some(reviewers) => parse_reviewers(reviewers),
        None => Ok(Vec::new()),
    }
}

fn parse_reviewers(value: &Value) -> Result<Vec<String>> {
    let reviewers = value
        .as_array()
        .ok_or_else(|| Error::new("Cargo metadata bake.release.reviewers must be an array"))?;
    reviewers
        .iter()
        .map(|reviewer| {
            reviewer.as_str().map(str::to_owned).ok_or_else(|| {
                Error::new("Cargo metadata bake.release.reviewers must contain strings")
            })
        })
        .collect()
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

#[cfg(test)]
mod metadata_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn workspace_release_metadata_supplies_reviewers() {
        let metadata = json!({
            "workspace_root": "/project",
            "metadata": {"bake": {"release": {"reviewers": ["Team:123"]}}},
            "packages": []
        });

        assert_eq!(reviewers_from_metadata(&metadata).unwrap(), ["Team:123"]);
    }

    #[test]
    fn root_package_metadata_is_used_when_workspace_metadata_is_absent() {
        let metadata = json!({
            "workspace_root": "/project",
            "metadata": null,
            "packages": [{
                "manifest_path": "/project/Cargo.toml",
                "metadata": {"bake": {"release": {"reviewers": ["User:456"]}}}
            }]
        });

        assert_eq!(reviewers_from_metadata(&metadata).unwrap(), ["User:456"]);
    }

    #[test]
    fn workspace_metadata_takes_precedence_over_package_metadata() {
        let metadata = json!({
            "workspace_root": "/project",
            "metadata": {"bake": {"release": {"reviewers": ["Team:123"]}}},
            "packages": [{
                "manifest_path": "/project/Cargo.toml",
                "metadata": {"bake": {"release": {"reviewers": ["User:456"]}}}
            }]
        });

        assert_eq!(reviewers_from_metadata(&metadata).unwrap(), ["Team:123"]);
    }

    #[test]
    fn malformed_reviewer_metadata_is_rejected() {
        let metadata = json!({
            "workspace_root": "/project",
            "metadata": {"bake": {"release": {"reviewers": "Team:123"}}},
            "packages": []
        });

        assert!(reviewers_from_metadata(&metadata).is_err());
    }
}

pub(crate) fn publish_workflow(packages: &[WorkspacePackage], branch: &str) -> Result<String> {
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

    Ok(crate::artifacts::render(
        include_str!("publish.yml"),
        &[
            ("__BRANCH__", branch),
            ("__BAKE_VERSION__", crate::BAKE_LAUNCHER_VERSION),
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

[workspace.metadata.bake.release]
reviewers = ["Team:123"]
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
    fn reads_reviewers_and_only_crates_io_publishable_packages_from_a_workspace() {
        let _environment = Environment::new();
        let project = Project::new();
        workspace(&project);
        let context = project.context();

        assert_eq!(release_reviewers(&context).unwrap(), ["Team:123"]);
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
    fn reads_package_level_release_reviewers_for_a_single_package() {
        let _environment = Environment::new();
        let project = Project::new();
        project.single_package("fixture", "1.2.3");
        project.write(
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"1.2.3\"\nedition = \"2024\"\n\n[package.metadata.bake.release]\nreviewers = [\"ioquatix\"]\n",
        );

        assert_eq!(release_reviewers(&project.context()).unwrap(), ["ioquatix"]);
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
            release_reviewers(&project.context())
                .unwrap_err()
                .to_string()
                .contains("could not parse Cargo metadata")
        );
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
        assert!(
            release_reviewers(&project.context())
                .unwrap_err()
                .to_string()
                .contains("fixture failure")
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
    fn reports_missing_reviewer_metadata_and_malformed_reviewer_values() {
        assert_eq!(
            reviewers_from_metadata(&serde_json::json!({
                "workspace_root": "/project",
                "packages": []
            }))
            .unwrap(),
            Vec::<String>::new()
        );
        assert!(
            reviewers_from_metadata(&serde_json::json!({"metadata": null}))
                .unwrap_err()
                .to_string()
                .contains("workspace root")
        );
        assert!(
            reviewers_from_metadata(&serde_json::json!({
                "metadata": {"bake": {"release": {"reviewers": [7]}}}
            }))
            .unwrap_err()
            .to_string()
            .contains("must contain strings")
        );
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
    fn generated_workflow_requires_a_reviewed_main_branch_release_change() {
        let workflow = publish_workflow(
            &[package("first", "1.2.3"), package("second", "1.2.3")],
            "main",
        )
        .unwrap();

        assert!(workflow.contains("cargo test --workspace --locked"));
        assert!(workflow.contains("id: detect"));
        assert!(workflow.contains("  merge_group:\n    types: [checks_requested]\n"));
        assert!(workflow.contains(
            "BAKE_SHA: ${{ github.event.pull_request.head.sha || github.event.merge_group.head_sha }}"
        ));
        assert!(workflow.contains("if: github.event_name != 'push'\n"));
        assert!(!workflow.contains("github.event.before"));
        assert!(workflow.contains(&format!(
            "cargo install cargo-bake --version {} --locked",
            crate::BAKE_LAUNCHER_VERSION
        )));
        assert!(!workflow.contains("cargo install bake"));
        assert_eq!(workflow.matches("persist-credentials: false").count(), 2);
        assert!(workflow.contains("cargo bake --locked cargo:release:detect"));
        assert!(workflow.contains("Validate release candidate"));
        assert!(workflow.contains("cargo bake --locked cargo:release"));
        assert!(workflow.contains("environment: crates-io"));
        assert!(workflow.contains("contents: write"));
        assert!(workflow.contains("Find workspace packages that need publishing"));
        assert!(workflow.contains(
            "cargo bake --locked cargo:release:reconcile --sha \"$GITHUB_SHA\" --dry true\n"
        ));
        assert!(workflow.contains("pending: ${{ steps.releases.outputs.pending }}"));
        assert!(
            workflow.contains(
                "if: github.event_name == 'push' && needs.check.outputs.pending == 'true'"
            )
        );
        // The publish job releases up to the pushed commit, whose checks passed.
        assert!(!workflow.contains("ref: main"));
        assert_eq!(
            workflow
                .matches(
                    "cargo bake --locked cargo:release:reconcile --sha \"$GITHUB_SHA\" --dry true\n"
                )
                .count(),
            2
        );
        assert!(
            workflow
                .contains("cargo bake --locked cargo:release:reconcile --sha \"$GITHUB_SHA\"\n")
        );
        assert!(workflow.contains("    concurrency: release-${{ github.ref }}\n"));
        assert!(!workflow.contains("cargo:publish:pending"));
        assert!(!workflow.contains("cargo:release:publish"));
        assert!(workflow.contains("GH_TOKEN: ${{ github.token }}"));
        assert!(!workflow.contains("BAKE_RELEASE_NOTES"));
        assert!(!workflow.contains("python3 - <<'PY'"));
        assert!(!workflow.contains("tags:\n      - \"v*\""));
        assert!(workflow.contains("if: steps.packages.outputs.has_packages == 'true'"));
        assert!(workflow.contains(
            "BAKE_BEFORE: ${{ github.event.pull_request.base.sha || github.event.merge_group.base_sha }}"
        ));
        assert!(!workflow.contains("__BRANCH__"));
        assert!(workflow.contains("      - main\n"));
    }

    #[test]
    fn generated_workflow_gives_every_step_a_timeout() {
        let workflow = publish_workflow(&[package("first", "1.2.3")], "main").unwrap();
        let steps = workflow_steps(&workflow);

        assert_eq!(steps.len(), 15);
        for (step, next) in steps {
            let expected = if [
                "      - name: Run tests",
                "      - name: Publish the releases and create their GitHub Releases",
            ]
            .contains(&step)
            {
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
            )
            .is_err()
        );
    }

    #[test]
    fn generated_workflow_rejects_empty_package_lists_and_bad_branch_names() {
        assert!(
            publish_workflow(&[], "main")
                .unwrap_err()
                .to_string()
                .contains("no publishable packages")
        );
        assert!(
            publish_workflow(&[package("first", "1.2.3")], "release/1.2.3")
                .unwrap_err()
                .to_string()
                .contains("branch")
        );
    }
}
