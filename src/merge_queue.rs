// Released under the MIT License.
// Copyright, 2026, by Samuel Williams.

//! The branch ruleset's merge queue, and the check that its entries report every required check.

use bake::{Error, Result};
use serde_json::{Value as JsonValue, json};
use std::path::Path;
use yaml_rust2::{Yaml, YamlLoader};

/// The guidance for a repository that cannot have a merge queue, which ends each refusal.
pub(crate) const OPT_OUT: &str = "only for a repository that cannot have a merge queue, such as one owned by a user or a private repository on a plan without merge queues, pass --merge-queue false";

/// The branch ruleset's merge queue. It squashes, like every other merge, so that a release is one commit. It builds and merges up to five entries together, starting as soon as one is queued, since the smallest group is one entry, merges a group only when every entry's checks pass, and fails an entry whose required checks have not reported within an hour.
pub(crate) fn rule() -> JsonValue {
    json!({
        "type": "merge_queue",
        "parameters": {
            "check_response_timeout_minutes": 60,
            "grouping_strategy": "ALLGREEN",
            "max_entries_to_build": 5,
            "max_entries_to_merge": 5,
            "merge_method": "SQUASH",
            "min_entries_to_merge": 1,
            "min_entries_to_merge_wait_minutes": 5,
        }
    })
}

/// Refuse a merge queue that would wait for a required check its entries never report: each required check must be the check a job reports, its `name`, or its ID when it has none, in a workflow in `.github/workflows` of the workspace root that runs on `merge_group`. Otherwise each queue entry waits until the queue's check timeout fails it. A check reported under a name that is an expression, as by a matrix job, matches no job, so it is required through an aggregate job that needs it.
pub(crate) fn require_reported_checks(root: &Path, checks: &[String]) -> Result<()> {
    let directory = root.join(".github").join("workflows");
    let mut reported = Vec::new();
    for file in workflow_files(&directory)? {
        let path = directory.join(file);
        let contents = std::fs::read_to_string(&path)
            .map_err(|error| Error::new(format!("could not read {}: {error}", path.display())))?;
        let contents = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
        let documents = YamlLoader::load_from_str(contents)
            .map_err(|error| Error::new(format!("could not parse {}: {error}", path.display())))?;
        let Some(workflow) = documents.first() else {
            continue;
        };
        if !runs_on_merge_group(&workflow["on"]) {
            continue;
        }
        for (job, settings) in workflow["jobs"].as_hash().into_iter().flatten() {
            reported.extend(
                settings["name"]
                    .as_str()
                    .or(job.as_str())
                    .map(str::to_owned),
            );
        }
    }
    let missing = checks
        .iter()
        .filter(|check| !reported.contains(check))
        .map(|check| format!("{check:?}"))
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(());
    }
    Err(Error::new(format!(
        "a merge queue waits for every required check on each entry, but no job of a workflow in this checkout's .github/workflows that runs on merge_group reports {}; add merge_group (types: [checks_requested]) to the on: of the workflow that reports each and merge that into the branch, or pass --checks only for checks that a job reports, then run this task again from an up-to-date checkout of the branch; {OPT_OUT}",
        missing.join(", ")
    )))
}

/// Whether a workflow's `on:`, a single event, a list of events, or a map of them, includes `merge_group`.
fn runs_on_merge_group(on: &Yaml) -> bool {
    match on {
        Yaml::String(event) => event == "merge_group",
        Yaml::Array(events) => events
            .iter()
            .any(|event| event.as_str() == Some("merge_group")),
        Yaml::Hash(events) => events.contains_key(&Yaml::String("merge_group".to_owned())),
        _ => false,
    }
}

/// The `.yml` and `.yaml` files in `directory`, sorted; none when it does not exist.
fn workflow_files(directory: &Path) -> Result<Vec<String>> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(Error::new(format!(
                "could not read {}: {error}",
                directory.display()
            )));
        }
    };
    let mut files = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|file| file.ends_with(".yml") || file.ends_with(".yaml"))
        .collect::<Vec<_>>();
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Project;

    fn checks(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn workflows(files: &[(&str, &str)]) -> Project {
        let project = Project::new();
        for (file, contents) in files {
            project.write(format!(".github/workflows/{file}"), contents);
        }
        project
    }

    #[test]
    fn a_queue_squashes_with_the_parameters_of_the_existing_queues() {
        assert_eq!(
            rule(),
            json!({"type": "merge_queue", "parameters": {
                "merge_method": "SQUASH",
                "grouping_strategy": "ALLGREEN",
                "check_response_timeout_minutes": 60,
                "max_entries_to_build": 5,
                "max_entries_to_merge": 5,
                "min_entries_to_merge": 1,
                "min_entries_to_merge_wait_minutes": 5,
            }})
        );
    }

    #[test]
    fn accepts_checks_that_jobs_report_in_the_queue() {
        let project = workflows(&[
            (
                "publish.yml",
                "on:\n  pull_request:\n  merge_group:\n    types: [checks_requested]\njobs:\n  check:\n    runs-on: ubuntu-latest\n",
            ),
            // A byte order mark does not hide the first key.
            (
                "test.yaml",
                "\u{feff}on: [pull_request, merge_group]\njobs:\n  test-result:\n    name: Tests\n",
            ),
            ("lint.yml", "'on': merge_group\njobs:\n  lint: {}\n"),
            ("notes.txt", "on: merge_group\njobs:\n  notes:\n"),
            ("empty.yml", ""),
            // A workflow outside the queue reports no required check, and needs no trigger.
            ("external.yml", "on: push\njobs:\n  external:\n"),
        ]);
        require_reported_checks(project.root(), &checks(&["check", "Tests", "lint"])).unwrap();
        require_reported_checks(project.root(), &[]).unwrap();
    }

    #[test]
    fn refuses_checks_that_no_queue_entry_reports() {
        let project = workflows(&[
            (
                "publish.yml",
                "on: [pull_request, merge_group]\njobs:\n  check:\n",
            ),
            ("test.yml", "on:\n  pull_request:\njobs:\n  test-result:\n"),
            (
                "named.yml",
                "on: merge_group\njobs:\n  unit:\n    name: Unit tests\n",
            ),
            (
                "matrix.yml",
                "on: merge_group\njobs:\n  build:\n    name: Build ${{ matrix.os }}\n",
            ),
            ("odd.yml", "on: 7\njobs: [check]\n"),
        ]);
        let error = require_reported_checks(
            project.root(),
            &checks(&["check", "test-result", "unit", "Build linux", "lint"]),
        )
        .unwrap_err()
        .to_string();
        // A check is reported under its job's name, so a named job's ID is not reported.
        assert!(
            error.starts_with("a merge queue waits for every required check on each entry, but no job of a workflow in this checkout's .github/workflows that runs on merge_group reports \"test-result\", \"unit\", \"Build linux\", \"lint\"; add merge_group (types: [checks_requested])"),
            "{error}"
        );
        assert!(
            error.contains("and merge that into the branch, or pass --checks only for checks that a job reports, then run this task again from an up-to-date checkout of the branch; only for a repository that cannot have a merge queue"),
            "{error}"
        );
        assert!(error.ends_with("pass --merge-queue false"), "{error}");

        let empty = Project::new();
        assert!(
            require_reported_checks(empty.root(), &checks(&["check"]))
                .unwrap_err()
                .to_string()
                .contains("reports \"check\";")
        );
    }

    #[test]
    fn reports_workflows_that_cannot_be_read() {
        let file = Project::new();
        file.write(".github/workflows", "not a directory");
        let error = require_reported_checks(file.root(), &checks(&["check"]))
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("could not read"), "{error}");

        let unreadable = workflows(&[]);
        std::fs::create_dir_all(unreadable.root().join(".github/workflows/test.yml")).unwrap();
        let error = require_reported_checks(unreadable.root(), &checks(&["check"]))
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("could not read"), "{error}");
        assert!(error.contains("test.yml"), "{error}");

        let invalid = workflows(&[("test.yml", "on: [push\n")]);
        let error = require_reported_checks(invalid.root(), &checks(&["check"]))
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("could not parse"), "{error}");
        assert!(error.contains("test.yml"), "{error}");
    }
}
