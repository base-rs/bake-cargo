// Released under the MIT License.
// Copyright, 2026, by Samuel Williams.

use bake::{Context, Error, Result, Value};
use serde_json::{Value as JsonValue, json};
use std::io::Write;
use std::process::{ChildStdin, Output, Stdio};

use crate::merge_queue;

#[derive(Clone, Debug)]
pub(crate) struct Repository {
    pub owner: String,
    pub name: String,
}

impl Repository {
    pub(crate) fn resolve(context: &Context, value: &str) -> Result<Self> {
        if value.is_empty() {
            return Self::from_origin(context);
        }
        let (owner, name) = value
            .split_once('/')
            .ok_or_else(|| Error::new("repository must use owner/name format"))?;
        Self::new(owner, name)
    }

    pub(crate) fn from_origin(context: &Context) -> Result<Self> {
        let output = context
            .command("git")
            .args(["remote", "get-url", "origin"])
            .output()?;
        if !output.status.success() {
            return Err(Error::new(format!(
                "could not read the origin Git remote: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let remote = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let path = if let Some(path) = remote.strip_prefix("https://github.com/") {
            path
        } else if let Some(path) = remote.strip_prefix("http://github.com/") {
            path
        } else if let Some(path) = remote.strip_prefix("ssh://git@github.com/") {
            path
        } else if let Some(path) = remote.strip_prefix("git@github.com:") {
            path
        } else {
            return Err(Error::new(format!(
                "origin remote {remote:?} is not a github.com repository"
            )));
        };
        let path = path.strip_suffix(".git").unwrap_or(path);
        let (owner, name) = path
            .split_once('/')
            .ok_or_else(|| Error::new("GitHub origin must include owner and repository name"))?;
        if name.contains('/') {
            return Err(Error::new(
                "GitHub origin has more than one repository path component",
            ));
        }
        Self::new(owner, name)
    }

    fn new(owner: &str, name: &str) -> Result<Self> {
        if !valid_repository_part(owner) || !valid_repository_part(name) {
            return Err(Error::new(
                "GitHub owner and repository must contain only letters, numbers, dots, underscores, or hyphens",
            ));
        }
        Ok(Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }

    pub(crate) fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

fn valid_repository_part(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

pub(crate) fn validate_branch(branch: &str) -> Result<()> {
    if valid_repository_part(branch) {
        Ok(())
    } else {
        Err(Error::new(
            "branch must contain only letters, numbers, dots, underscores, or hyphens",
        ))
    }
}

pub(crate) fn effective_checks(checks: &[String]) -> Vec<String> {
    if checks.is_empty() {
        vec!["check".to_owned(), "test-result".to_owned()]
    } else {
        checks.to_vec()
    }
}

pub(crate) fn validate_setup(
    branch: &str,
    approvals: Option<u32>,
    checks: &[String],
    wait_timer: Option<u32>,
    environment: &str,
) -> Result<()> {
    validate_branch(branch)?;
    if approvals.is_some_and(|approvals| approvals > 6) {
        return Err(Error::new(
            "GitHub rulesets allow between zero and six required pull request approvals",
        ));
    }
    if checks.iter().any(|check| check.trim().is_empty()) {
        return Err(Error::new("status check names cannot be empty"));
    }
    if wait_timer.is_some_and(|wait_timer| wait_timer > 43_200) {
        return Err(Error::new(
            "environment wait timer must be between zero and 43,200 minutes",
        ));
    }
    validate_environment(environment)
}

pub(crate) fn validate_environment(environment: &str) -> Result<()> {
    if valid_repository_part(environment) {
        Ok(())
    } else {
        Err(Error::new(
            "environment must contain only letters, numbers, dots, underscores, or hyphens",
        ))
    }
}

const BRANCH_RULESET: &str = "bake-cargo checks";
const TAG_RULESET: &str = "bake-cargo release tags";
/// The names the managed rulesets had before; a ruleset found by one of them
/// is saved under the current name, which renames it.
const FORMER_BRANCH_RULESETS: &[&str] = &["Socketry Cargo checks"];
const FORMER_TAG_RULESETS: &[&str] = &["Socketry Cargo release tags"];

/// A managed ruleset as it will be saved, and the ID of the existing ruleset it replaces.
#[derive(Debug)]
pub(crate) struct PlannedRuleset {
    pub id: Option<u64>,
    pub payload: JsonValue,
}

/// The settings `cargo:setup:github:plan` shows and `cargo:setup:github:apply` saves, from their options, with the required checks already defaulted.
pub(crate) struct Setup<'options> {
    pub branch: &'options str,
    pub approvals: Option<u32>,
    pub checks: &'options [String],
    pub wait_timer: Option<u32>,
    pub environment: &'options str,
    pub merge_queue: bool,
}

/// The managed branch and tag rulesets, built from the requested settings and the repository's existing rulesets.
#[derive(Debug)]
pub(crate) struct PlannedRulesets {
    pub branch: PlannedRuleset,
    pub tag: PlannedRuleset,
}

/// Read the existing managed rulesets and build the ones to save.
///
/// When `approvals` is `None`, an existing branch ruleset keeps its required approvals, and a new one requires none. With `merge_queue`, the branch ruleset has the standard merge queue, replacing any it had, after checking that a job in the queue reports every required check; without it, the ruleset gains none. Rules the managed rulesets do not set, such as a merge queue without `merge_queue`, are kept from the existing rulesets.
pub(crate) fn plan_rulesets(
    context: &Context,
    repository: &Repository,
    setup: &Setup,
) -> Result<PlannedRulesets> {
    let Setup {
        branch,
        approvals,
        checks,
        merge_queue,
        ..
    } = *setup;
    if merge_queue {
        merge_queue::require_reported_checks(context.root(), checks)?;
    }
    let tag_prefix = crate::release_tag::tag_prefix(context)?;
    let existing_branch =
        existing_ruleset(context, repository, BRANCH_RULESET, FORMER_BRANCH_RULESETS)?;
    let existing_tag = existing_ruleset(context, repository, TAG_RULESET, FORMER_TAG_RULESETS)?;
    let existing_branch_rules = existing_branch.as_ref().map(|(_, ruleset)| ruleset);
    let approvals = approvals
        .or_else(|| existing_approvals(existing_branch_rules))
        .unwrap_or(0);
    let mut desired = branch_ruleset(branch, approvals, checks);
    if merge_queue {
        desired["rules"]
            .as_array_mut()
            .expect("managed rulesets list their rules")
            .push(merge_queue::rule());
    }
    Ok(PlannedRulesets {
        branch: PlannedRuleset {
            id: existing_branch.as_ref().map(|(id, _)| *id),
            payload: merge_ruleset(desired, existing_branch_rules),
        },
        tag: PlannedRuleset {
            id: existing_tag.as_ref().map(|(id, _)| *id),
            payload: merge_ruleset(
                tag_ruleset(&tag_prefix),
                existing_tag.as_ref().map(|(_, ruleset)| ruleset),
            ),
        },
    })
}

/// The required approvals of an existing branch ruleset's pull request rule.
fn existing_approvals(existing: Option<&JsonValue>) -> Option<u32> {
    let count = existing?
        .get("rules")?
        .as_array()?
        .iter()
        .find(|rule| rule.get("type").and_then(JsonValue::as_str) == Some("pull_request"))?
        .get("parameters")?
        .get("required_approving_review_count")?
        .as_u64()?;
    u32::try_from(count).ok()
}

/// Keep the rules of an existing ruleset whose types the desired ruleset does not set, such as a merge queue, after the managed rules. A kept merge queue squashes.
fn merge_ruleset(mut desired: JsonValue, existing: Option<&JsonValue>) -> JsonValue {
    let existing_rules = existing
        .and_then(|ruleset| ruleset.get("rules"))
        .and_then(JsonValue::as_array)
        .cloned()
        .unwrap_or_default();
    let rules = desired["rules"]
        .as_array_mut()
        .expect("managed rulesets list their rules");
    let managed = rules
        .iter()
        .filter_map(|rule| rule.get("type").and_then(JsonValue::as_str))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    rules.extend(
        existing_rules
            .into_iter()
            .filter(|rule| {
                rule.get("type")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|kind| !managed.iter().any(|managed| managed == kind))
            })
            .map(|mut rule| {
                // A release is one commit that raises the version, so the merge
                // queue squashes too, like every other merge.
                if rule.get("type").and_then(JsonValue::as_str) == Some("merge_queue")
                    && let Some(parameters) = rule
                        .get_mut("parameters")
                        .and_then(JsonValue::as_object_mut)
                {
                    parameters.insert("merge_method".to_owned(), json!("SQUASH"));
                }
                rule
            }),
    );
    desired
}

pub(crate) fn setup_plan(
    repository: &Repository,
    setup: &Setup,
    rulesets: &PlannedRulesets,
    merge_settings_changes: JsonValue,
) -> Value {
    let mut environment_settings = environment_payload(setup.wait_timer, None);
    environment_settings["name"] = json!(setup.environment);
    environment_settings["deployment_branches"] = json!([setup.branch]);
    environment_settings["required_reviewers"] = json!([]);

    json!({
        "repository": repository.full_name(),
        "branch_ruleset": rulesets.branch.payload,
        "tag_ruleset": rulesets.tag.payload,
        "environment": environment_settings,
        "fork_pr_contributor_approval": {"approval_policy": fork_approval_policy(None)},
        "merge_settings": merge_settings(),
        "merge_settings_changes": merge_settings_changes,
        "preservation": "Unless --merge-queue false is passed, the branch ruleset has the merge queue shown above, replacing the parameters of one it had, and the task first checks that a job of a workflow in the checkout that runs on merge_group reports each required check. Existing managed rulesets keep the rules shown above that this task does not set, including, with --merge-queue false, an existing merge queue, set to squash; and the branch ruleset keeps its required approvals unless --approvals is passed. Their conditions, bypass actors, and the rules this task sets, including the required status checks, are replaced with those shown above, so a ruleset saved by an older version or edited by hand gains the administrator pull request bypass and the release tag update rule. The environment keeps its wait timer unless --wait-timer is passed, and deploys only from the deployment branches above: the task saves that branch policy and reads it back first, and fails with the environment's required reviewers still in place when it finds another policy. Only then does it remove the required reviewers, because merging a release pull request is the decision to publish. An existing all_external_contributors fork approval policy is preserved. The repository's merge settings are saved as shown above; merge_settings_changes lists each one whose current value differs or that GitHub does not report, and is empty when they would not change.",
        "apply": "cargo:setup:github:apply",
    })
}

/// GitHub Actions' app ID. Required checks must come from it, so that a commit status
/// or a check run posted by anyone else with the same name cannot satisfy them.
const GITHUB_ACTIONS_APP: u64 = 15368;

fn branch_ruleset(branch: &str, approvals: u32, checks: &[String]) -> JsonValue {
    // Release notes are generated from squash commit subjects, so pull
    // requests merge only by squashing, matching `merge_settings`.
    let mut rules = vec![json!({
        "type": "pull_request",
        "parameters": {
            "allowed_merge_methods": ["squash"],
            "dismiss_stale_reviews_on_push": true,
            "require_code_owner_review": false,
            "require_last_push_approval": false,
            "required_approving_review_count": approvals,
            "required_review_thread_resolution": true,
        }
    })];
    rules.push(json!({
        "type": "required_status_checks",
        "parameters": {
            "do_not_enforce_on_create": false,
            "required_status_checks": checks.iter().map(|check| json!({"context": check, "integration_id": GITHUB_ACTIONS_APP})).collect::<Vec<_>>(),
            "strict_required_status_checks_policy": true,
        }
    }));
    rules.push(json!({"type": "non_fast_forward"}));

    // GitHub's repository role ID 5 is administrators. Their bypass is an
    // emergency exception: with no required approvals, maintainers merge
    // their own pull requests once checks pass. Restrict the bypass to pull
    // requests so branch rules continue to block direct pushes.
    json!({
        "name": BRANCH_RULESET,
        "target": "branch",
        "enforcement": "active",
        "conditions": {"ref_name": {"include": [format!("refs/heads/{branch}")], "exclude": []}},
        "rules": rules,
        "bypass_actors": [{
            "actor_id": 5,
            "actor_type": "RepositoryRole",
            "bypass_mode": "pull_request",
        }],
    })
}

fn tag_ruleset(prefix: &str) -> JsonValue {
    let mut patterns = vec!["refs/tags/v*".to_owned()];
    if prefix != "v" {
        patterns.push(format!("refs/tags/{prefix}*"));
    }
    // A release tag names the commit that was published, and release
    // artifacts are built from it, so nobody may delete or move one: there
    // are no bypass actors, administrators included. Creation stays open
    // because the publish workflow pushes the tag with its `GITHUB_TOKEN`,
    // which a ruleset cannot reliably name as a bypass actor. A tag created
    // early at another commit is never published over: `cargo:release:publish`
    // refuses a tag at a different commit, and `cargo:release:artifacts:detect`
    // only accepts a tag at a release commit on the release branch.
    json!({
        "name": TAG_RULESET,
        "target": "tag",
        "enforcement": "active",
        "conditions": {"ref_name": {"include": patterns, "exclude": []}},
        "rules": [{"type": "deletion"}, {"type": "update"}],
        "bypass_actors": [],
    })
}

/// The environment's settings other than its required reviewers: the requested or existing wait timer, and a policy that deploys only from the branches the environment's branch policies name. A named branch policy is used because GitHub's "protected branches" environment policy does not recognize branches protected only by rulesets.
fn environment_payload(wait_timer: Option<u32>, existing: Option<&JsonValue>) -> JsonValue {
    let mut payload = json!({});
    let existing_wait_timer = protection_rule(existing, "wait_timer")
        .and_then(|rule| rule.get("wait_timer"))
        .and_then(JsonValue::as_u64);
    if let Some(wait_timer) = wait_timer.or(existing_wait_timer.map(|timer| timer as u32)) {
        payload["wait_timer"] = json!(wait_timer);
    }
    payload["deployment_branch_policy"] = custom_branch_policy();
    payload
}

fn custom_branch_policy() -> JsonValue {
    json!({"protected_branches": false, "custom_branch_policies": true})
}

fn protection_rule<'environment>(
    environment: Option<&'environment JsonValue>,
    kind: &str,
) -> Option<&'environment JsonValue> {
    environment
        .and_then(|environment| environment.get("protection_rules"))
        .and_then(JsonValue::as_array)
        .into_iter()
        .flatten()
        .find(|rule| rule.get("type").and_then(JsonValue::as_str) == Some(kind))
}

fn ensure_deployment_branch(
    context: &Context,
    repository: &Repository,
    environment: &str,
    branch: &str,
) -> Result<JsonValue> {
    let path = format!(
        "repos/{}/environments/{environment}/deployment-branch-policies",
        repository.full_name()
    );
    let existing = github_api(context, "GET", &format!("{path}?per_page=100"), None)?;
    let policies = existing
        .get("branch_policies")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| {
            Error::new("GitHub returned an invalid deployment branch policies response")
        })?;
    if let Some(policy) = policies.iter().find(|policy| {
        policy.get("name").and_then(JsonValue::as_str) == Some(branch)
            && policy.get("type").and_then(JsonValue::as_str) != Some("tag")
    }) {
        return Ok(policy.clone());
    }
    github_api(
        context,
        "POST",
        &path,
        Some(&json!({"name": branch, "type": "branch"})),
    )
}

/// Require maintainer approval before running workflows for first-time
/// contributors' fork pull requests, preserving the stricter policy that
/// requires approval for all external contributors.
fn fork_approval_policy(existing: Option<&str>) -> &'static str {
    if existing == Some(ALL_EXTERNAL_CONTRIBUTORS) {
        ALL_EXTERNAL_CONTRIBUTORS
    } else {
        FIRST_TIME_CONTRIBUTORS
    }
}

const FIRST_TIME_CONTRIBUTORS: &str = "first_time_contributors";
const ALL_EXTERNAL_CONTRIBUTORS: &str = "all_external_contributors";

// Release notes are generated from squash commit subjects, and their breaking
// changes from `Breaking:` paragraphs in the commit body, so the repository
// allows only squash merges and builds the merged commit from the pull
// request's title and description rather than from the concatenated messages
// of its review commits. The repository also allows auto-merge, with or
// without a merge queue: a branch that requires one accepts a pull request
// only through it, and `gh pr merge` adds one to the queue only by enabling
// auto-merge; without a queue, `gh pr merge --auto` merges once checks pass.
fn merge_settings() -> JsonValue {
    json!({
        "allow_squash_merge": true,
        "allow_merge_commit": false,
        "allow_rebase_merge": false,
        "squash_merge_commit_title": "PR_TITLE",
        "squash_merge_commit_message": "PR_BODY",
        "allow_auto_merge": true,
    })
}

/// Read the repository and list each managed merge setting whose current value differs from `merge_settings`.
pub(crate) fn plan_merge_settings(context: &Context, repository: &Repository) -> Result<JsonValue> {
    let path = format!("repos/{}", repository.full_name());
    let current = github_api(context, "GET", &path, None)?;
    Ok(merge_settings_changes(&current))
}

/// Each managed merge setting whose value in `current`, a repository as GitHub reports it, differs from `merge_settings`, with its current and desired values. A setting GitHub does not report, which it omits for some tokens, is current as null and listed, so a plan never shows no change for a setting it could not read.
fn merge_settings_changes(current: &JsonValue) -> JsonValue {
    let desired = merge_settings();
    let changes = desired
        .as_object()
        .expect("merge settings are an object")
        .iter()
        .filter_map(|(name, value)| {
            let current = current.get(name).unwrap_or(&JsonValue::Null);
            (current != value)
                .then(|| (name.clone(), json!({"current": current, "desired": value})))
        })
        .collect::<serde_json::Map<_, _>>();
    JsonValue::Object(changes)
}

fn apply_merge_settings(context: &Context, repository: &Repository) -> Result<JsonValue> {
    let path = format!("repos/{}", repository.full_name());
    let body = merge_settings();
    github_api(context, "PATCH", &path, Some(&body))?;
    Ok(body)
}

fn apply_fork_approval(context: &Context, repository: &Repository) -> Result<JsonValue> {
    let path = format!(
        "repos/{}/actions/permissions/fork-pr-contributor-approval",
        repository.full_name()
    );
    let existing = github_api(context, "GET", &path, None)?;
    let policy = fork_approval_policy(existing.get("approval_policy").and_then(JsonValue::as_str));
    let body = json!({"approval_policy": policy});
    github_api(context, "PUT", &path, Some(&body))?;
    Ok(body)
}

fn existing_environment(
    context: &Context,
    repository: &Repository,
    environment: &str,
) -> Result<Option<JsonValue>> {
    let list_path = format!("repos/{}/environments?per_page=100", repository.full_name());
    let response = github_api(context, "GET", &list_path, None)?;
    let environments = response
        .get("environments")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| Error::new("GitHub returned an invalid environments response"))?;
    if !environments
        .iter()
        .any(|existing| existing.get("name").and_then(JsonValue::as_str) == Some(environment))
    {
        return Ok(None);
    }

    let path = format!(
        "repos/{}/environments/{environment}",
        repository.full_name()
    );
    github_api(context, "GET", &path, None).map(Some)
}

pub(crate) fn apply_setup(
    context: &Context,
    repository: &Repository,
    setup: &Setup,
) -> Result<Value> {
    let Setup {
        branch,
        wait_timer,
        environment,
        ..
    } = *setup;
    let names = crate::cargo_support::workspace_packages(context)?
        .into_iter()
        .map(|package| package.name)
        .collect::<Vec<_>>();
    if names.is_empty() {
        return Err(Error::new(
            "the workspace has no publishable packages to protect",
        ));
    }
    let existing_environment = existing_environment(context, repository, environment)?;
    let rulesets = plan_rulesets(context, repository, setup)?;

    let branch_result = save_ruleset(context, repository, &rulesets.branch).map_err(|error| {
        if setup.merge_queue {
            Error::new(format!(
                "{error}; if GitHub refused the merge queue, this repository may not offer one; {}",
                merge_queue::OPT_OUT
            ))
        } else {
            error
        }
    })?;
    let tag_result = save_ruleset(context, repository, &rulesets.tag)?;
    let environment_path = format!(
        "repos/{}/environments/{}",
        repository.full_name(),
        environment
    );
    // Restrict the environment to the branch first. An update without a
    // `reviewers` key keeps the required reviewers, until the restriction is confirmed.
    let environment_body = environment_payload(wait_timer, existing_environment.as_ref());
    let environment_result =
        github_api(context, "PUT", &environment_path, Some(&environment_body))?;
    let deployment_branch = ensure_deployment_branch(context, repository, environment, branch)?;
    let saved = confirm_branch_policy(context, repository, environment, branch)?;
    let reviewers_removed = if protection_rule(Some(&saved), "required_reviewers").is_some() {
        remove_reviewers(context, &environment_path, wait_timer, &saved, environment)?;
        true
    } else {
        false
    };
    let fork_approval_result = apply_fork_approval(context, repository)?;
    let merge_settings_result = apply_merge_settings(context, repository)?;

    Ok(json!({
        "repository": repository.full_name(),
        "branch_ruleset": branch_result,
        "tag_ruleset": tag_result,
        "environment": environment_result,
        "deployment_branch": deployment_branch,
        "required_reviewers_removed": reviewers_removed,
        "fork_pr_contributor_approval": fork_approval_result,
        "merge_settings": merge_settings_result,
    }))
}

/// Read the environment back and require that it deploys only from `branch`, returning it. Otherwise fail, leaving its required reviewers in place.
fn confirm_branch_policy(
    context: &Context,
    repository: &Repository,
    environment: &str,
    branch: &str,
) -> Result<JsonValue> {
    let path = format!(
        "repos/{}/environments/{environment}",
        repository.full_name()
    );
    let saved = github_api(context, "GET", &path, None)?;
    let unconfirmed = |reason: String| {
        Error::new(format!(
            "environment {environment} in {} {reason}, so it was left with its required reviewers. Delete its other deployment branch and tag policies at https://github.com/{}/settings/environments so that it deploys only from {branch}, then run cargo:setup:github:apply again",
            repository.full_name(),
            repository.full_name()
        ))
    };
    if saved.get("deployment_branch_policy") != Some(&custom_branch_policy()) {
        return Err(unconfirmed(format!(
            "does not deploy only from selected branches (GitHub reports {})",
            saved
                .get("deployment_branch_policy")
                .unwrap_or(&JsonValue::Null)
        )));
    }
    let policies = github_api(
        context,
        "GET",
        &format!("{path}/deployment-branch-policies?per_page=100"),
        None,
    )?;
    let policies = policies
        .get("branch_policies")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| {
            Error::new("GitHub returned an invalid deployment branch policies response")
        })?;
    let others = policies
        .iter()
        .filter(|policy| {
            policy.get("name").and_then(JsonValue::as_str) != Some(branch)
                || policy.get("type").and_then(JsonValue::as_str) == Some("tag")
        })
        .map(|policy| {
            format!(
                "{} {}",
                policy
                    .get("type")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("branch"),
                policy
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
            )
        })
        .collect::<Vec<_>>();
    if !others.is_empty() {
        return Err(unconfirmed(format!(
            "also deploys from {}",
            others.join(", ")
        )));
    }
    if policies.is_empty() {
        return Err(unconfirmed(format!("has no {branch} branch policy")));
    }
    Ok(saved)
}

/// Remove the environment's required reviewers, and read it back to confirm that GitHub did.
fn remove_reviewers(
    context: &Context,
    path: &str,
    wait_timer: Option<u32>,
    saved: &JsonValue,
    environment: &str,
) -> Result<()> {
    let mut body = environment_payload(wait_timer, Some(saved));
    body["reviewers"] = JsonValue::Null;
    github_api(context, "PUT", path, Some(&body))?;
    let updated = github_api(context, "GET", path, None)?;
    if protection_rule(Some(&updated), "required_reviewers").is_some() {
        return Err(Error::new(format!(
            "GitHub kept the required reviewers of environment {environment} after they were removed; remove them in the environment's settings"
        )));
    }
    Ok(())
}

/// Find the repository ruleset with a managed name, or one of its former names, and read its rules, which GitHub's ruleset list leaves out.
fn existing_ruleset(
    context: &Context,
    repository: &Repository,
    name: &str,
    former_names: &[&str],
) -> Result<Option<(u64, JsonValue)>> {
    let path = format!("repos/{}/rulesets?per_page=100", repository.full_name());
    let existing = github_api(context, "GET", &path, None)?;
    let rulesets = existing
        .as_array()
        .ok_or_else(|| Error::new("GitHub returned an invalid rulesets response"))?;
    let matches: Vec<_> = rulesets
        .iter()
        .filter(|ruleset| {
            ruleset
                .get("name")
                .and_then(JsonValue::as_str)
                .is_some_and(|found| found == name || former_names.contains(&found))
        })
        .collect();
    if matches.len() > 1 {
        return Err(Error::new(format!(
            "multiple GitHub rulesets are named {name:?} or one of its former names {former_names:?}; delete all but one"
        )));
    }

    let Some(existing) = matches.first() else {
        return Ok(None);
    };
    let identifier = existing
        .get("id")
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| Error::new(format!("GitHub ruleset {name:?} has no numeric ID")))?;
    let path = format!("repos/{}/rulesets/{identifier}", repository.full_name());
    let ruleset = github_api(context, "GET", &path, None)?;
    Ok(Some((identifier, ruleset)))
}

/// Replace the existing managed ruleset, or create it.
fn save_ruleset(
    context: &Context,
    repository: &Repository,
    ruleset: &PlannedRuleset,
) -> Result<JsonValue> {
    if let Some(identifier) = ruleset.id {
        let path = format!("repos/{}/rulesets/{identifier}", repository.full_name());
        github_api(context, "PUT", &path, Some(&ruleset.payload))
    } else {
        let path = format!("repos/{}/rulesets", repository.full_name());
        github_api(context, "POST", &path, Some(&ruleset.payload))
    }
}

pub(crate) fn github_api(
    context: &Context,
    method: &str,
    path: &str,
    body: Option<&JsonValue>,
) -> Result<JsonValue> {
    let mut command = context.command("gh");
    command.args(["api", "--method", method, path]);
    if body.is_some() {
        command.args(["--input", "-"]).stdin(Stdio::piped());
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| Error::new(format!("could not start GitHub CLI `gh`: {error}")))?;
    if let Some(body) = body {
        write_api_input(child.stdin.take(), body)?;
    }
    let response = read_api_response(method, path, || child.wait_with_output())?;
    if method != "GET" {
        tracing::info!(method, path, "Changed GitHub repository settings");
    }
    Ok(response)
}

fn read_api_response(
    method: &str,
    path: &str,
    wait: impl FnOnce() -> std::io::Result<Output>,
) -> Result<JsonValue> {
    let output = wait()?;
    if !output.status.success() {
        return Err(Error::new(format!(
            "GitHub API request {method} {path} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    if output.stdout.is_empty() {
        return Ok(JsonValue::Null);
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| Error::new(format!("could not parse GitHub API response: {error}")))
}

fn write_api_input<T: serde::Serialize>(stdin: Option<ChildStdin>, body: &T) -> Result<()> {
    let contents = serde_json::to_vec(body)?;
    stdin
        .ok_or_else(|| Error::new("could not open GitHub CLI input"))?
        .write_all(&contents)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Environment, Project, shell_quote};
    use std::process::Command;

    fn with_fake_gh(project: &Project, environment: &mut Environment, script: &str) {
        project.executable("gh", script);
        environment.prepend_path(&project.root().join("bin"));
    }

    fn initialize_origin(project: &Project, url: &str) {
        assert!(
            Command::new("git")
                .current_dir(project.root())
                .args(["init", "--quiet"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .current_dir(project.root())
                .args(["remote", "add", "origin", url])
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn defaults_to_publish_and_test_workflow_checks() {
        assert_eq!(
            effective_checks(&[]),
            vec!["check".to_owned(), "test-result".to_owned()]
        );
        assert_eq!(
            effective_checks(&["custom check".to_owned()]),
            vec!["custom check".to_owned()]
        );
    }

    #[test]
    fn new_environments_deploy_only_from_named_branches_without_reviewers() {
        let payload = environment_payload(None, None);

        assert_eq!(
            payload,
            json!({"deployment_branch_policy": {"protected_branches": false, "custom_branch_policies": true}})
        );
        assert!(payload.get("reviewers").is_none());
        assert!(payload.get("prevent_self_review").is_none());
        assert!(payload.get("name").is_none());
    }

    #[test]
    fn validates_repository_setup_inputs() {
        assert!(validate_setup("main", Some(1), &[], None, "crates-io").is_ok());
        assert!(validate_setup("main", None, &["check".to_owned()], Some(0), "crates-io").is_ok());
        assert!(validate_setup("main", Some(6), &[], Some(43_200), "crates-io").is_ok());
        assert!(validate_setup("feature/release", Some(1), &[], None, "crates-io").is_err());
        assert!(
            validate_setup("main", Some(7), &[], None, "crates-io")
                .unwrap_err()
                .to_string()
                .contains("between zero and six")
        );
        assert!(
            validate_setup("main", Some(1), &[" ".to_owned()], None, "crates-io")
                .unwrap_err()
                .to_string()
                .contains("status check names cannot be empty")
        );
        assert!(
            validate_setup("main", Some(1), &[], Some(43_201), "crates-io")
                .unwrap_err()
                .to_string()
                .contains("between zero and 43,200 minutes")
        );
        assert!(validate_setup("main", Some(1), &[], None, "crates/io").is_err());
        assert!(validate_setup("main", Some(1), &[], None, "").is_err());
    }

    #[test]
    fn resolves_and_validates_github_repository_names() {
        let _environment = Environment::new();
        let project = Project::new();
        let context = project.context();

        let repository = Repository::resolve(&context, "socketry/example").unwrap();
        assert_eq!(repository.full_name(), "socketry/example");
        assert!(Repository::resolve(&context, "").is_err());
        assert!(Repository::resolve(&context, "missing-slash").is_err());
        assert!(Repository::resolve(&context, "socketry/nested/repository").is_err());
        assert!(Repository::resolve(&context, "bad owner/example").is_err());
        assert!(validate_branch("release/1.2.3").is_err());
        assert!(validate_branch("main").is_ok());
    }

    #[test]
    fn reads_supported_github_origin_url_forms() {
        let _environment = Environment::new();
        for url in [
            "https://github.com/socketry/example.git",
            "http://github.com/socketry/example",
            "ssh://git@github.com/socketry/example.git",
            "git@github.com:socketry/example.git",
        ] {
            let project = Project::new();
            initialize_origin(&project, url);
            assert_eq!(
                Repository::from_origin(&project.context())
                    .unwrap()
                    .full_name(),
                "socketry/example"
            );
        }
    }

    #[test]
    fn reports_an_origin_command_failure_for_a_git_repository_without_origin() {
        let mut environment = Environment::new();
        let project = Project::new();
        assert!(
            Command::new("git")
                .current_dir(project.root())
                .args(["init", "--quiet"])
                .status()
                .unwrap()
                .success()
        );

        assert!(
            Repository::from_origin(&project.context())
                .unwrap_err()
                .to_string()
                .contains("could not read the origin Git remote")
        );

        environment.set("PATH", project.root().as_os_str());
        assert!(Repository::from_origin(&project.context()).is_err());
    }

    #[test]
    fn rejects_non_github_and_malformed_origin_urls() {
        let _environment = Environment::new();
        for url in [
            "https://example.com/socketry/example",
            "https://github.com/socketry",
            "https://github.com/socketry/nested/example",
            "https://github.com/bad owner/example",
        ] {
            let project = Project::new();
            initialize_origin(&project, url);
            assert!(
                Repository::from_origin(&project.context()).is_err(),
                "{url}"
            );
        }
    }

    #[test]
    fn github_api_handles_json_empty_responses_and_errors() {
        let mut environment = Environment::new();
        let project = Project::new();
        with_fake_gh(
            &project,
            &mut environment,
            "#!/bin/sh\ncase \"$*\" in\n  'api --method GET json') printf '%s' '{\"ok\":true}' ;;\n  'api --method GET empty') : ;;\n  'api --method GET invalid') printf '{' ;;\n  'api --method GET failure') echo denied >&2; exit 4 ;;\n  'api --method PUT update --input -') cat >/dev/null; printf '%s' '{\"updated\":true}' ;;\n  *) echo unexpected-request >&2; exit 1 ;;\nesac\n",
        );
        let context = project.context();
        assert_eq!(
            github_api(&context, "GET", "json", None).unwrap()["ok"],
            true
        );
        assert!(
            github_api(&context, "GET", "empty", None)
                .unwrap()
                .is_null()
        );
        assert!(
            github_api(&context, "GET", "invalid", None)
                .unwrap_err()
                .to_string()
                .contains("could not parse GitHub API response")
        );
        assert!(
            github_api(&context, "GET", "failure", None)
                .unwrap_err()
                .to_string()
                .contains("denied")
        );
        assert_eq!(
            github_api(&context, "PUT", "update", Some(&json!({"x": 1}))).unwrap()["updated"],
            true
        );
    }

    #[test]
    fn github_api_reports_an_unavailable_cli() {
        let mut environment = Environment::new();
        let project = Project::new();
        environment.set("PATH", project.root().as_os_str());
        assert!(
            github_api(&project.context(), "GET", "users/test", None)
                .unwrap_err()
                .to_string()
                .contains("could not start GitHub CLI")
        );
    }

    #[test]
    fn reports_a_failure_while_waiting_for_the_github_cli() {
        assert!(
            read_api_response("GET", "fixture", || {
                Err(std::io::Error::other("wait failed"))
            })
            .unwrap_err()
            .to_string()
            .contains("wait failed")
        );
    }

    #[test]
    fn reports_missing_github_cli_input() {
        let mut environment = Environment::new();
        assert!(
            write_api_input(None, &json!({}))
                .unwrap_err()
                .to_string()
                .contains("could not open GitHub CLI input")
        );

        let project = Project::new();
        let ready = project.root().join("reader-closed");
        let script = format!("exec 0<&-; touch {}; sleep 1", shell_quote(&ready));
        let mut child = Command::new("sh")
            .args(["-c", script.as_str()])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        for _ in 0..200 {
            if ready.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            ready.exists(),
            "child closed stdin before the test timed out"
        );
        let error =
            write_api_input(child.stdin.take(), &json!({"value": "closed pipe"})).unwrap_err();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(error.to_string().contains("Broken pipe"));

        with_fake_gh(&project, &mut environment, "#!/bin/sh\nexec 0<&-\n");
        assert!(
            github_api(
                &project.context(),
                "PUT",
                "closed-pipe",
                Some(&json!({"x": "x".repeat(1024 * 1024)})),
            )
            .unwrap_err()
            .to_string()
            .contains("Broken pipe")
        );

        struct FailsSerialization;

        impl serde::Serialize for FailsSerialization {
            fn serialize<S>(&self, _serializer: S) -> std::result::Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                Err(serde::ser::Error::custom("injected serialization failure"))
            }
        }

        assert!(
            write_api_input(None, &FailsSerialization)
                .unwrap_err()
                .to_string()
                .contains("injected serialization failure")
        );
    }

    #[test]
    fn keeps_the_existing_wait_timer_and_restricts_the_branch_policy() {
        let custom = json!({"protected_branches": false, "custom_branch_policies": true});
        for existing in [
            json!({
                "protection_rules": [{"type": "wait_timer", "wait_timer": 15}],
                "deployment_branch_policy": {"protected_branches": true, "custom_branch_policies": false}
            }),
            json!({
                "protection_rules": [{"type": "wait_timer", "wait_timer": 15}],
                "deployment_branch_policy": null
            }),
            json!({"protection_rules": [{"type": "wait_timer", "wait_timer": 15}]}),
        ] {
            let payload = environment_payload(None, Some(&existing));

            assert_eq!(
                payload,
                json!({"wait_timer": 15, "deployment_branch_policy": custom}),
                "{existing}"
            );
        }
    }

    #[test]
    fn explicit_wait_timer_overrides_the_existing_one() {
        let existing = json!({
            "protection_rules": [{"type": "wait_timer", "wait_timer": 15}],
            "deployment_branch_policy": {"protected_branches": true, "custom_branch_policies": false}
        });

        assert_eq!(
            environment_payload(Some(30), Some(&existing))["wait_timer"],
            30
        );
        assert_eq!(environment_payload(Some(0), None)["wait_timer"], 0);
    }

    #[test]
    fn ignores_wait_timer_rules_without_a_numeric_timer() {
        for existing in [
            json!({}),
            json!({"protection_rules": {}}),
            json!({"protection_rules": [{}, {"type": 7}, {"type": "branch_policy"}]}),
            json!({"protection_rules": [{"type": "wait_timer"}]}),
            json!({"protection_rules": [{"type": "wait_timer", "wait_timer": "15"}]}),
        ] {
            assert!(
                environment_payload(None, Some(&existing))
                    .get("wait_timer")
                    .is_none(),
                "{existing}"
            );
        }
    }

    #[test]
    fn finds_an_environment_protection_rule_by_type() {
        let environment = json!({
            "protection_rules": [
                {"type": "wait_timer", "wait_timer": 5},
                {"type": "required_reviewers", "reviewers": []}
            ]
        });

        assert_eq!(
            protection_rule(Some(&environment), "required_reviewers"),
            Some(&json!({"type": "required_reviewers", "reviewers": []}))
        );
        assert_eq!(protection_rule(Some(&environment), "branch_policy"), None);
        assert_eq!(protection_rule(Some(&json!({})), "wait_timer"), None);
        assert_eq!(
            protection_rule(Some(&json!({"protection_rules": null})), "wait_timer"),
            None
        );
        assert_eq!(protection_rule(None, "wait_timer"), None);
    }

    #[test]
    fn restricting_an_environment_leaves_its_reviewers_alone() {
        let existing = json!({
            "protection_rules": [
                {"type": "wait_timer", "wait_timer": 15},
                {"type": "required_reviewers", "prevent_self_review": true, "reviewers": [
                    {"type": "User", "reviewer": {"id": 7, "login": "maintainer"}}
                ]}
            ],
            "deployment_branch_policy": {"protected_branches": true, "custom_branch_policies": false}
        });
        // GitHub keeps the required reviewers of an update without a `reviewers` key.
        assert_eq!(
            environment_payload(None, Some(&existing)),
            json!({
                "wait_timer": 15,
                "deployment_branch_policy": {"protected_branches": false, "custom_branch_policies": true}
            })
        );
    }

    #[test]
    fn discovers_existing_environments_and_rejects_malformed_lists() {
        let mut environment = Environment::new();
        let project = Project::new();
        with_fake_gh(
            &project,
            &mut environment,
            "#!/bin/sh\ncase \"$3 $4\" in\n  'GET repos/socketry/example/environments?per_page=100') printf '%s' '{\"environments\":[{\"name\":\"crates-io\"}]}' ;;\n  'GET repos/socketry/example/environments/crates-io') printf '%s' '{\"name\":\"crates-io\"}' ;;\n  *) echo unexpected-request >&2; exit 1 ;;\nesac\n",
        );
        let repository = Repository {
            owner: "socketry".to_owned(),
            name: "example".to_owned(),
        };
        assert_eq!(
            existing_environment(&project.context(), &repository, "crates-io").unwrap(),
            Some(json!({"name": "crates-io"}))
        );

        let malformed = Project::new();
        with_fake_gh(
            &malformed,
            &mut environment,
            "#!/bin/sh\nprintf '%s' '{\"environments\":null}'\n",
        );
        assert!(
            existing_environment(&malformed.context(), &repository, "crates-io")
                .unwrap_err()
                .to_string()
                .contains("invalid environments response")
        );

        let failed = Project::new();
        with_fake_gh(
            &failed,
            &mut environment,
            "#!/bin/sh\necho environment lookup denied >&2; exit 1\n",
        );
        assert!(
            existing_environment(&failed.context(), &repository, "crates-io")
                .unwrap_err()
                .to_string()
                .contains("environment lookup denied")
        );
    }

    #[test]
    fn reads_and_saves_rulesets_by_their_managed_name() {
        let mut environment = Environment::new();
        let project = Project::new();
        with_fake_gh(
            &project,
            &mut environment,
            "#!/bin/sh\ncase \"$3 $4\" in\n  'GET repos/socketry/example/rulesets?per_page=100') printf '%s' '[]' ;;\n  'POST repos/socketry/example/rulesets') cat > requested-ruleset.json; printf '%s' '{\"id\":7}' ;;\n  *) echo unexpected-request >&2; exit 1 ;;\nesac\n",
        );
        let repository = Repository {
            owner: "socketry".to_owned(),
            name: "example".to_owned(),
        };
        assert!(
            existing_ruleset(
                &project.context(),
                &repository,
                BRANCH_RULESET,
                FORMER_BRANCH_RULESETS
            )
            .unwrap()
            .is_none()
        );
        let created = PlannedRuleset {
            id: None,
            payload: branch_ruleset("main", 1, &[]),
        };
        assert_eq!(
            save_ruleset(&project.context(), &repository, &created).unwrap(),
            json!({"id": 7})
        );
        let requested: JsonValue = serde_json::from_slice(
            &std::fs::read(project.root().join("requested-ruleset.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(requested, created.payload);

        let existing = Project::new();
        with_fake_gh(
            &existing,
            &mut environment,
            "#!/bin/sh\ncase \"$3 $4\" in\n  'GET repos/socketry/example/rulesets?per_page=100') printf '%s' '[{\"name\":\"Other\",\"id\":41},{\"name\":\"Socketry Cargo checks\",\"id\":42}]' ;;\n  'GET repos/socketry/example/rulesets/42') printf '%s' '{\"id\":42,\"rules\":[]}' ;;\n  'PUT repos/socketry/example/rulesets/42') cat >/dev/null; printf '%s' '{\"updated\":true}' ;;\n  *) echo unexpected-request >&2; exit 1 ;;\nesac\n",
        );
        assert_eq!(
            existing_ruleset(
                &existing.context(),
                &repository,
                BRANCH_RULESET,
                FORMER_BRANCH_RULESETS
            )
            .unwrap(),
            Some((42, json!({"id": 42, "rules": []})))
        );
        // Found by its former name, it is saved under the current one.
        let updated = PlannedRuleset {
            id: Some(42),
            payload: branch_ruleset("main", 1, &[]),
        };
        assert_eq!(updated.payload["name"], BRANCH_RULESET);
        assert_eq!(
            save_ruleset(&existing.context(), &repository, &updated).unwrap(),
            json!({"updated": true})
        );
    }

    #[test]
    fn rejects_duplicate_missing_id_and_malformed_ruleset_responses() {
        let mut environment = Environment::new();
        let repository = Repository {
            owner: "socketry".to_owned(),
            name: "example".to_owned(),
        };
        for (response, expected) in [
            (
                "[{\"name\":\"bake-cargo checks\",\"id\":42},{\"name\":\"Socketry Cargo checks\",\"id\":43}]",
                "multiple GitHub rulesets",
            ),
            ("[{\"name\":\"bake-cargo checks\"}]", "no numeric ID"),
            ("{}", "invalid rulesets response"),
        ] {
            let project = Project::new();
            with_fake_gh(
                &project,
                &mut environment,
                &format!("#!/bin/sh\nprintf '%s' '{response}'\n"),
            );
            assert!(
                existing_ruleset(
                    &project.context(),
                    &repository,
                    BRANCH_RULESET,
                    FORMER_BRANCH_RULESETS
                )
                .unwrap_err()
                .to_string()
                .contains(expected)
            );
        }

        let unreadable = Project::new();
        with_fake_gh(
            &unreadable,
            &mut environment,
            "#!/bin/sh\ncase \"$3 $4\" in\n  'GET repos/socketry/example/rulesets?per_page=100') printf '%s' '[{\"name\":\"Socketry Cargo checks\",\"id\":42}]' ;;\n  *) echo ruleset read denied >&2; exit 1 ;;\nesac\n",
        );
        assert!(
            existing_ruleset(
                &unreadable.context(),
                &repository,
                BRANCH_RULESET,
                FORMER_BRANCH_RULESETS
            )
            .unwrap_err()
            .to_string()
            .contains("ruleset read denied")
        );
    }

    /// The setup of `main` with the `check` required check and no merge queue, which the tests vary.
    fn unqueued() -> Setup<'static> {
        static CHECKS: std::sync::LazyLock<Vec<String>> =
            std::sync::LazyLock::new(|| vec!["check".to_owned()]);
        Setup {
            branch: "main",
            approvals: None,
            checks: &CHECKS,
            wait_timer: None,
            environment: "crates-io",
            merge_queue: false,
        }
    }

    /// GitHub's details of a branch ruleset with a merge queue and one required approval, as saved by an earlier setup that also allowed rebase merges.
    fn existing_branch_ruleset_with_merge_queue() -> JsonValue {
        json!({
            "id": 42,
            "name": "Socketry Cargo checks",
            "target": "branch",
            "enforcement": "active",
            "rules": [
                {"type": "pull_request", "parameters": {
                    "allowed_merge_methods": ["squash", "rebase"],
                    "required_approving_review_count": 1,
                    "required_review_thread_resolution": true,
                }},
                {"type": "required_status_checks", "parameters": {
                    "required_status_checks": [{"context": "old"}],
                }},
                {"type": "non_fast_forward"},
                {"type": "merge_queue", "parameters": {
                    "merge_method": "SQUASH",
                    "max_entries_to_build": 5,
                    "min_entries_to_merge": 1,
                    "max_entries_to_merge": 5,
                    "min_entries_to_merge_wait_minutes": 5,
                    "grouping_strategy": "ALLGREEN",
                    "check_response_timeout_minutes": 60,
                }},
            ],
        })
    }

    #[test]
    fn plans_squash_only_rulesets_that_keep_a_merge_queue_and_required_approvals() {
        let mut environment = Environment::new();
        let project = Project::new();
        project.single_package("fixture", "1.2.3");
        project.cargo_proxy(&mut environment, None);
        let branch_details = existing_branch_ruleset_with_merge_queue().to_string();
        let tag_details = json!({
            "id": 43,
            "rules": [{"type": "deletion"}, {"type": "required_signatures"}],
        })
        .to_string();
        with_fake_gh(
            &project,
            &mut environment,
            &format!(
                "#!/bin/sh\ncase \"$3 $4\" in\n  'GET repos/socketry/example/rulesets?per_page=100') printf '%s' '[{{\"name\":\"Socketry Cargo checks\",\"id\":42}},{{\"name\":\"Socketry Cargo release tags\",\"id\":43}}]' ;;\n  'GET repos/socketry/example/rulesets/42') printf '%s' '{branch_details}' ;;\n  'GET repos/socketry/example/rulesets/43') printf '%s' '{tag_details}' ;;\n  *) echo unexpected-request >&2; exit 1 ;;\nesac\n"
            ),
        );
        let repository = Repository {
            owner: "socketry".to_owned(),
            name: "example".to_owned(),
        };
        let checks = effective_checks(&[]);

        let unqueued = Setup {
            checks: &checks,
            ..unqueued()
        };
        let rulesets = plan_rulesets(&project.context(), &repository, &unqueued).unwrap();
        assert_eq!(rulesets.branch.id, Some(42));
        assert_eq!(rulesets.tag.id, Some(43));
        let mut expected = branch_ruleset("main", 1, &checks);
        expected["rules"]
            .as_array_mut()
            .unwrap()
            .push(existing_branch_ruleset_with_merge_queue()["rules"][3].clone());
        assert_eq!(rulesets.branch.payload, expected);
        let pull_request = &rulesets.branch.payload["rules"][0]["parameters"];
        assert_eq!(pull_request["allowed_merge_methods"], json!(["squash"]));
        assert_eq!(pull_request["required_approving_review_count"], 1);
        assert_eq!(
            rulesets.branch.payload["rules"][3]["parameters"]["merge_method"],
            "SQUASH"
        );
        assert_eq!(
            rulesets.tag.payload["rules"],
            json!([{"type": "deletion"}, {"type": "update"}, {"type": "required_signatures"}])
        );

        // An explicit approval count replaces the existing one; the merge queue stays.
        let approved = Setup {
            approvals: Some(0),
            ..unqueued
        };
        let rulesets = plan_rulesets(&project.context(), &repository, &approved).unwrap();
        assert_eq!(
            rulesets.branch.payload["rules"][0]["parameters"]["required_approving_review_count"],
            0
        );
        assert_eq!(rulesets.branch.payload["rules"][3]["type"], "merge_queue");
    }

    #[test]
    fn plans_the_standard_merge_queue_in_place_of_an_existing_one() {
        let mut environment = Environment::new();
        let project = Project::new();
        project.single_package("fixture", "1.2.3");
        project.cargo_proxy(&mut environment, None);
        let mut existing = existing_branch_ruleset_with_merge_queue();
        existing["rules"][3]["parameters"]["merge_method"] = json!("MERGE");
        existing["rules"][3]["parameters"]["max_entries_to_build"] = json!(2);
        with_fake_gh(
            &project,
            &mut environment,
            &format!(
                "#!/bin/sh\ncase \"$3 $4\" in\n  'GET repos/socketry/example/rulesets?per_page=100') printf '%s' '[{{\"name\":\"bake-cargo checks\",\"id\":42}}]' ;;\n  'GET repos/socketry/example/rulesets/42') printf '%s' '{existing}' ;;\n  *) echo unexpected-request >&2; exit 1 ;;\nesac\n"
            ),
        );
        let repository = Repository {
            owner: "socketry".to_owned(),
            name: "example".to_owned(),
        };
        let queues = |rulesets: &PlannedRulesets| {
            rulesets.branch.payload["rules"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|rule| rule["type"] == "merge_queue")
                .cloned()
                .collect::<Vec<_>>()
        };
        let queued = Setup {
            merge_queue: true,
            ..unqueued()
        };

        // The workflows are checked first, so a refusal makes no request.
        let error = plan_rulesets(&project.context(), &repository, &queued)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("runs on merge_group reports \"check\""),
            "{error}"
        );

        project.write(
            ".github/workflows/publish.yml",
            "on: [pull_request, merge_group]\njobs:\n  check:\n",
        );
        let rulesets = plan_rulesets(&project.context(), &repository, &queued).unwrap();
        assert_eq!(queues(&rulesets), [merge_queue::rule()]);

        // Without a queue, the existing one is kept, set to squash.
        let rulesets = plan_rulesets(&project.context(), &repository, &unqueued()).unwrap();
        let kept = &queues(&rulesets)[0]["parameters"];
        assert_eq!(kept["merge_method"], "SQUASH");
        assert_eq!(kept["max_entries_to_build"], 2);
    }

    #[test]
    fn plans_new_rulesets_with_no_required_approvals() {
        let mut environment = Environment::new();
        let project = Project::new();
        project.single_package("fixture", "1.2.3");
        project.cargo_proxy(&mut environment, None);
        with_fake_gh(
            &project,
            &mut environment,
            "#!/bin/sh\ncase \"$3 $4\" in\n  'GET repos/socketry/example/rulesets?per_page=100') printf '%s' '[]' ;;\n  *) echo unexpected-request >&2; exit 1 ;;\nesac\n",
        );
        let repository = Repository {
            owner: "socketry".to_owned(),
            name: "example".to_owned(),
        };
        let rulesets = plan_rulesets(&project.context(), &repository, &unqueued()).unwrap();
        assert_eq!(rulesets.branch.id, None);
        assert_eq!(rulesets.tag.id, None);
        assert_eq!(
            rulesets.branch.payload,
            branch_ruleset("main", 0, &["check".to_owned()])
        );
        assert_eq!(rulesets.tag.payload, tag_ruleset("v"));
    }

    #[test]
    fn reads_required_approvals_only_from_a_valid_pull_request_rule() {
        assert_eq!(
            existing_approvals(Some(&existing_branch_ruleset_with_merge_queue())),
            Some(1)
        );
        assert_eq!(existing_approvals(None), None);
        for existing in [
            json!({}),
            json!({"rules": {}}),
            json!({"rules": [{"type": "non_fast_forward"}]}),
            json!({"rules": [{"type": "pull_request"}]}),
            json!({"rules": [{"type": "pull_request", "parameters": {}}]}),
            json!({"rules": [{"type": "pull_request", "parameters": {"required_approving_review_count": "1"}}]}),
            json!({"rules": [{"type": "pull_request", "parameters": {"required_approving_review_count": 4_294_967_296_u64}}]}),
        ] {
            assert_eq!(existing_approvals(Some(&existing)), None, "{existing}");
        }
    }

    #[test]
    fn keeps_only_typed_rules_the_managed_ruleset_does_not_set() {
        let desired = tag_ruleset("v");
        assert_eq!(merge_ruleset(desired.clone(), None), desired);
        assert_eq!(merge_ruleset(desired.clone(), Some(&json!({}))), desired);
        let merged = merge_ruleset(
            desired,
            Some(&json!({"rules": [
                {"type": "deletion"},
                {"parameters": {}},
                {"type": 7},
                {"type": "creation"},
            ]})),
        );
        assert_eq!(
            merged["rules"],
            json!([{"type": "deletion"}, {"type": "update"}, {"type": "creation"}])
        );
    }

    #[test]
    fn a_kept_merge_queue_squashes() {
        let desired = branch_ruleset("main", 0, &["check".to_owned()]);
        let merged = merge_ruleset(
            desired.clone(),
            Some(&json!({"rules": [
                {"type": "merge_queue", "parameters": {"merge_method": "REBASE", "grouping_strategy": "ALLGREEN"}},
            ]})),
        );
        assert_eq!(
            merged["rules"][3],
            json!({"type": "merge_queue", "parameters": {"merge_method": "SQUASH", "grouping_strategy": "ALLGREEN"}})
        );
        // A rule that GitHub reports without parameters is kept as it is.
        let merged = merge_ruleset(desired, Some(&json!({"rules": [{"type": "merge_queue"}]})));
        assert_eq!(merged["rules"][3], json!({"type": "merge_queue"}));
    }

    #[test]
    fn builds_setup_plan_and_preserves_requested_settings() {
        let repository = Repository {
            owner: "socketry".to_owned(),
            name: "example".to_owned(),
        };
        let rulesets = PlannedRulesets {
            branch: PlannedRuleset {
                id: Some(42),
                payload: branch_ruleset("main", 2, &["test".to_owned()]),
            },
            tag: PlannedRuleset {
                id: None,
                payload: tag_ruleset("base-v"),
            },
        };
        let plan = setup_plan(
            &repository,
            &Setup {
                wait_timer: Some(10),
                ..unqueued()
            },
            &rulesets,
            json!({"allow_auto_merge": {"current": false, "desired": true}}),
        );

        assert_eq!(plan["repository"], "socketry/example");
        assert!(plan.get("reviewers").is_none());
        assert_eq!(
            plan["environment"],
            json!({
                "name": "crates-io",
                "wait_timer": 10,
                "deployment_branch_policy": {"protected_branches": false, "custom_branch_policies": true},
                "deployment_branches": ["main"],
                "required_reviewers": [],
            })
        );
        assert_eq!(
            plan["tag_ruleset"]["conditions"]["ref_name"]["include"],
            json!(["refs/tags/v*", "refs/tags/base-v*"])
        );
        assert_eq!(
            plan["branch_ruleset"]["rules"][0]["parameters"]["required_approving_review_count"],
            2
        );
        assert_eq!(
            plan["fork_pr_contributor_approval"]["approval_policy"],
            "first_time_contributors"
        );
        assert_eq!(
            plan["merge_settings"],
            json!({
                "allow_squash_merge": true,
                "allow_merge_commit": false,
                "allow_rebase_merge": false,
                "squash_merge_commit_title": "PR_TITLE",
                "squash_merge_commit_message": "PR_BODY",
                "allow_auto_merge": true,
            })
        );
        assert_eq!(
            plan["merge_settings_changes"],
            json!({"allow_auto_merge": {"current": false, "desired": true}})
        );
        let preservation = plan["preservation"].as_str().unwrap();
        assert!(
            preservation.contains("keeps its wait timer unless --wait-timer is passed"),
            "{preservation}"
        );
        assert!(
            preservation.contains("fails with the environment's required reviewers still in place"),
            "{preservation}"
        );
        assert!(
            preservation.contains("Only then does it remove the required reviewers"),
            "{preservation}"
        );
        assert!(
            preservation.contains(
                    "merge_settings_changes lists each one whose current value differs or that GitHub does not report"
                ),
            "{preservation}"
        );
        assert_eq!(plan["apply"], "cargo:setup:github:apply");

        let plan = setup_plan(
            &repository,
            &Setup {
                branch: "release",
                environment: "production",
                ..unqueued()
            },
            &rulesets,
            json!({}),
        );
        assert_eq!(
            plan["environment"],
            json!({
                "name": "production",
                "deployment_branch_policy": {"protected_branches": false, "custom_branch_policies": true},
                "deployment_branches": ["release"],
                "required_reviewers": [],
            })
        );
    }

    #[test]
    fn lists_only_the_merge_settings_that_differ() {
        // A repository as GitHub reports it, with unmanaged fields too.
        let mut current = json!({
            "full_name": "socketry/example",
            "allow_squash_merge": true,
            "allow_merge_commit": false,
            "allow_rebase_merge": false,
            "squash_merge_commit_title": "PR_TITLE",
            "squash_merge_commit_message": "PR_BODY",
            "allow_auto_merge": true,
            "delete_branch_on_merge": false,
        });
        assert_eq!(merge_settings_changes(&current), json!({}));

        current["allow_auto_merge"] = json!(false);
        current["allow_merge_commit"] = json!(true);
        current
            .as_object_mut()
            .unwrap()
            .remove("squash_merge_commit_message");
        assert_eq!(
            merge_settings_changes(&current),
            json!({
                "allow_auto_merge": {"current": false, "desired": true},
                "allow_merge_commit": {"current": true, "desired": false},
                "squash_merge_commit_message": {"current": null, "desired": "PR_BODY"},
            })
        );
    }

    /// A fake `gh` for `apply_setup` in `socketry/example` with environment `crates-io`. It logs each request to `requests.log`, and answers from fixture files in its directory: the environment list from `environments.json` (none when absent), the Nth read of the environment from `environment-N.json`, the Nth read of its deployment branch policies from `branch-policies-N.json`, and ruleset `ID` from `ruleset-ID.json`. It saves the body of the Nth environment update as `environment-update-N.json`, and of the other changes as `*-request.json`. The request named by `BAKE_TEST_SETUP_FAILURE`, such as `environment-update-2` for the second environment update, fails.
    const SETUP_GH: &str = r#"#!/bin/sh
printf '%s\n' "$3 $4" >> requests.log
next() {
  count=$(cat "count-$1" 2>/dev/null || echo 0)
  count=$((count + 1))
  printf '%s' "$count" > "count-$1"
  if [ "$1-$count" = "$BAKE_TEST_SETUP_FAILURE" ]; then echo 'injected failure' >&2; exit 1; fi
}
case "$3 $4" in
  'GET repos/socketry/example/environments?per_page=100')
    next environments
    if [ -f environments.json ]; then cat environments.json; else printf '%s' '{"environments":[]}'; fi ;;
  'GET repos/socketry/example/environments/crates-io')
    next environment
    cat "environment-$count.json" ;;
  'PUT repos/socketry/example/environments/crates-io')
    cat > environment-request.json
    next environment-update
    mv environment-request.json "environment-update-$count.json"
    printf '%s' '{"name":"crates-io"}' ;;
  'GET repos/socketry/example/environments/crates-io/deployment-branch-policies?per_page=100')
    next branch-policies
    cat "branch-policies-$count.json" ;;
  'POST repos/socketry/example/environments/crates-io/deployment-branch-policies')
    cat > deployment-branch-request.json
    next deployment-branch-create
    printf '%s' '{"id":1,"name":"main","type":"branch"}' ;;
  'GET repos/socketry/example/rulesets?per_page=100')
    next rulesets
    if [ -f rulesets.json ]; then cat rulesets.json; else printf '%s' '[]'; fi ;;
  'GET repos/socketry/example/rulesets/'*)
    next ruleset
    cat "ruleset-${4##*/}.json" ;;
  'POST repos/socketry/example/rulesets')
    cat >/dev/null
    next ruleset-save
    printf '%s' '{"created":true}' ;;
  'PUT repos/socketry/example/rulesets/'*)
    cat > "ruleset-${4##*/}-request.json"
    next ruleset-save
    printf '%s' '{"updated":true}' ;;
  'GET repos/socketry/example/actions/permissions/fork-pr-contributor-approval')
    next fork-approval-read
    if [ -f fork-approval.json ]; then cat fork-approval.json; else printf '%s' '{"approval_policy":"first_time_contributors"}'; fi ;;
  'PUT repos/socketry/example/actions/permissions/fork-pr-contributor-approval')
    cat > fork-approval-request.json
    next fork-approval-update ;;
  'PATCH repos/socketry/example')
    cat > merge-settings-request.json
    next merge-settings
    printf '%s' '{"full_name":"socketry/example"}' ;;
  *) echo unexpected-request >&2; exit 1 ;;
esac
"#;

    /// A single-package project with `SETUP_GH` on `PATH` and the given fixture files.
    fn setup_project(environment: &mut Environment, fixtures: &[(&str, JsonValue)]) -> Project {
        let project = Project::new();
        project.single_package("fixture", "1.2.3");
        project.cargo_proxy(environment, None);
        with_fake_gh(&project, environment, SETUP_GH);
        for (name, contents) in fixtures {
            project.write(name, &contents.to_string());
        }
        project
    }

    /// Apply the setup to `socketry/example` with one required approval and the `check` required check.
    fn apply_with(project: &Project, wait_timer: Option<u32>, merge_queue: bool) -> Result<Value> {
        apply_setup(
            &project.context(),
            &Repository {
                owner: "socketry".to_owned(),
                name: "example".to_owned(),
            },
            &Setup {
                approvals: Some(1),
                wait_timer,
                merge_queue,
                ..unqueued()
            },
        )
    }

    fn apply_example(project: &Project, wait_timer: Option<u32>) -> Result<Value> {
        apply_with(project, wait_timer, false)
    }

    #[test]
    fn suggests_the_opt_out_when_saving_a_merge_queue_fails() {
        let mut environment = Environment::new();
        environment.set("BAKE_TEST_SETUP_FAILURE", "ruleset-save-1");
        let project = setup_project(&mut environment, &[]);
        project.write(
            ".github/workflows/publish.yml",
            "on: [pull_request, merge_group]\njobs:\n  check:\n",
        );
        let error = apply_with(&project, None, true).unwrap_err().to_string();
        assert!(
            error.contains("injected failure; if GitHub refused the merge queue, this repository may not offer one"),
            "{error}"
        );
        assert!(error.ends_with("pass --merge-queue false"), "{error}");

        let error = apply_example(&project, None).unwrap_err().to_string();
        assert!(!error.contains("merge queue"), "{error}");
    }

    fn requested(project: &Project, name: &str) -> JsonValue {
        serde_json::from_slice(&std::fs::read(project.root().join(name)).unwrap()).unwrap()
    }

    fn requests(project: &Project) -> Vec<String> {
        std::fs::read_to_string(project.root().join("requests.log"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn custom_policy() -> JsonValue {
        json!({"protected_branches": false, "custom_branch_policies": true})
    }

    fn main_branch_policy() -> JsonValue {
        json!({"total_count": 1, "branch_policies": [{"id": 1, "name": "main", "type": "branch"}]})
    }

    /// An existing environment as GitHub reports it, with a wait timer, required reviewers, and the given deployment branch policy.
    fn environment_with_reviewers(policy: JsonValue) -> JsonValue {
        json!({
            "name": "crates-io",
            "protection_rules": [
                {"id": 1, "type": "wait_timer", "wait_timer": 5},
                {"id": 2, "type": "required_reviewers", "prevent_self_review": true, "reviewers": [
                    {"type": "User", "reviewer": {"id": 77, "login": "maintainer"}},
                    {"type": "Team", "reviewer": {"id": 9, "slug": "releasers"}}
                ]}
            ],
            "deployment_branch_policy": policy,
        })
    }

    fn environment_without_reviewers() -> JsonValue {
        json!({
            "name": "crates-io",
            "protection_rules": [{"id": 1, "type": "wait_timer", "wait_timer": 5}],
            "deployment_branch_policy": custom_policy(),
        })
    }

    /// The update that restricts the environment to its branch policies, which keeps its reviewers by not naming them.
    fn kept_reviewers_update(wait_timer: u32) -> JsonValue {
        json!({
            "wait_timer": wait_timer,
            "deployment_branch_policy": custom_policy(),
        })
    }

    /// The fixtures of an existing environment with required reviewers, which GitHub restricts to `main` and then removes the reviewers from.
    fn existing_environment_fixtures() -> Vec<(&'static str, JsonValue)> {
        vec![
            (
                "environments.json",
                json!({"total_count": 1, "environments": [{"name": "crates-io"}]}),
            ),
            (
                "environment-1.json",
                environment_with_reviewers(
                    json!({"protected_branches": true, "custom_branch_policies": false}),
                ),
            ),
            ("branch-policies-1.json", main_branch_policy()),
            (
                "environment-2.json",
                environment_with_reviewers(custom_policy()),
            ),
            ("branch-policies-2.json", main_branch_policy()),
            ("environment-3.json", environment_without_reviewers()),
        ]
    }

    #[test]
    fn applies_rulesets_and_a_new_environment_without_hitting_github() {
        let mut environment = Environment::new();
        let project = setup_project(
            &mut environment,
            &[
                (
                    "environment-1.json",
                    json!({"name": "crates-io", "protection_rules": [], "deployment_branch_policy": custom_policy()}),
                ),
                (
                    "branch-policies-1.json",
                    json!({"total_count": 0, "branch_policies": []}),
                ),
                ("branch-policies-2.json", main_branch_policy()),
            ],
        );

        let result = apply_example(&project, None).unwrap();
        assert_eq!(result["repository"], "socketry/example");
        assert_eq!(result["branch_ruleset"]["created"], true);
        assert_eq!(result["tag_ruleset"]["created"], true);
        assert_eq!(result["environment"], json!({"name": "crates-io"}));
        // A new environment gets no reviewers and no wait timer, and is saved once.
        assert_eq!(
            requested(&project, "environment-update-1.json"),
            json!({"deployment_branch_policy": custom_policy()})
        );
        assert!(!project.root().join("environment-update-2.json").exists());
        assert_eq!(result["required_reviewers_removed"], false);
        // Without a main policy, the deployment branch is created.
        assert_eq!(
            requested(&project, "deployment-branch-request.json"),
            json!({"name": "main", "type": "branch"})
        );
        assert_eq!(
            result["deployment_branch"],
            json!({"id": 1, "name": "main", "type": "branch"})
        );
        assert_eq!(
            requested(&project, "fork-approval-request.json"),
            json!({"approval_policy": "first_time_contributors"})
        );
        assert_eq!(
            result["fork_pr_contributor_approval"],
            json!({"approval_policy": "first_time_contributors"})
        );
        let merge_settings_body = requested(&project, "merge-settings-request.json");
        assert_eq!(
            merge_settings_body,
            json!({
                "allow_squash_merge": true,
                "allow_merge_commit": false,
                "allow_rebase_merge": false,
                "squash_merge_commit_title": "PR_TITLE",
                "squash_merge_commit_message": "PR_BODY",
                "allow_auto_merge": true,
            })
        );
        assert_eq!(result["merge_settings"], merge_settings_body);
        assert_eq!(
            requests(&project),
            [
                "GET repos/socketry/example/environments?per_page=100",
                "GET repos/socketry/example/rulesets?per_page=100",
                "GET repos/socketry/example/rulesets?per_page=100",
                "POST repos/socketry/example/rulesets",
                "POST repos/socketry/example/rulesets",
                "PUT repos/socketry/example/environments/crates-io",
                "GET repos/socketry/example/environments/crates-io/deployment-branch-policies?per_page=100",
                "POST repos/socketry/example/environments/crates-io/deployment-branch-policies",
                "GET repos/socketry/example/environments/crates-io",
                "GET repos/socketry/example/environments/crates-io/deployment-branch-policies?per_page=100",
                "GET repos/socketry/example/actions/permissions/fork-pr-contributor-approval",
                "PUT repos/socketry/example/actions/permissions/fork-pr-contributor-approval",
                "PATCH repos/socketry/example",
            ]
        );
    }

    #[test]
    fn apply_setup_reports_failures_from_each_github_stage() {
        let mut environment = Environment::new();
        let mut fixtures = existing_environment_fixtures();
        fixtures[2] = (
            "branch-policies-1.json",
            json!({"total_count": 0, "branch_policies": []}),
        );

        let project = setup_project(&mut environment, &fixtures);
        assert_eq!(
            apply_example(&project, None).unwrap()["required_reviewers_removed"],
            true
        );

        for failure in [
            "environments-1",
            "environment-1",
            "rulesets-1",
            "rulesets-2",
            "ruleset-save-1",
            "ruleset-save-2",
            "environment-update-1",
            "branch-policies-1",
            "deployment-branch-create-1",
            "environment-2",
            "branch-policies-2",
            "environment-update-2",
            "environment-3",
            "fork-approval-read-1",
            "fork-approval-update-1",
            "merge-settings-1",
        ] {
            let project = setup_project(&mut environment, &fixtures);
            environment.set("BAKE_TEST_SETUP_FAILURE", failure);
            let error = apply_example(&project, None).unwrap_err().to_string();
            assert!(
                error.contains("injected failure"),
                "failure stage {failure}: {error}"
            );
            // The setup stops at the failed request.
            assert!(
                !project.root().join("merge-settings-request.json").exists()
                    || failure == "merge-settings-1",
                "failure stage {failure}"
            );
        }

        let project = setup_project(&mut environment, &fixtures);
        environment.set("BAKE_TEST_SETUP_FAILURE", "");
        let failed_cargo = project.executable(
            "cargo-failed",
            "#!/bin/sh\necho metadata denied >&2; exit 1\n",
        );
        environment.set("CARGO", failed_cargo.as_os_str());
        assert!(
            apply_example(&project, None)
                .unwrap_err()
                .to_string()
                .contains("metadata denied")
        );
        assert!(!project.root().join("requests.log").exists());
    }

    #[test]
    fn updates_existing_rulesets_and_removes_reviewers_once_the_branch_policy_is_confirmed() {
        let mut environment = Environment::new();
        for (wait_timer, expected_wait_timer) in [(None, 5), (Some(30), 30)] {
            let mut fixtures = existing_environment_fixtures();
            fixtures.extend([
                (
                    "rulesets.json",
                    json!([
                        {"name": "Socketry Cargo checks", "id": 42},
                        {"name": "Socketry Cargo release tags", "id": 43}
                    ]),
                ),
                (
                    "ruleset-42.json",
                    existing_branch_ruleset_with_merge_queue(),
                ),
                ("ruleset-43.json", json!({"rules": [{"type": "deletion"}]})),
                (
                    "fork-approval.json",
                    json!({"approval_policy": "all_external_contributors"}),
                ),
            ]);
            let project = setup_project(&mut environment, &fixtures);

            let result = apply_example(&project, wait_timer).unwrap();
            // The first update restricts the environment to its branch policies and keeps
            // its reviewers and, without --wait-timer, its wait timer.
            assert_eq!(
                requested(&project, "environment-update-1.json"),
                kept_reviewers_update(expected_wait_timer)
            );
            // The existing main policy is reused rather than created again.
            assert!(
                !project
                    .root()
                    .join("deployment-branch-request.json")
                    .exists()
            );
            assert_eq!(
                result["deployment_branch"],
                json!({"id": 1, "name": "main", "type": "branch"})
            );
            // Once the policy is confirmed, the second update removes the reviewers.
            assert_eq!(
                requested(&project, "environment-update-2.json"),
                json!({
                    "wait_timer": expected_wait_timer,
                    "deployment_branch_policy": custom_policy(),
                    "reviewers": null,
                })
            );
            assert_eq!(result["required_reviewers_removed"], true);
            assert_eq!(
                requests(&project),
                [
                    "GET repos/socketry/example/environments?per_page=100",
                    "GET repos/socketry/example/environments/crates-io",
                    "GET repos/socketry/example/rulesets?per_page=100",
                    "GET repos/socketry/example/rulesets/42",
                    "GET repos/socketry/example/rulesets?per_page=100",
                    "GET repos/socketry/example/rulesets/43",
                    "PUT repos/socketry/example/rulesets/42",
                    "PUT repos/socketry/example/rulesets/43",
                    "PUT repos/socketry/example/environments/crates-io",
                    "GET repos/socketry/example/environments/crates-io/deployment-branch-policies?per_page=100",
                    "GET repos/socketry/example/environments/crates-io",
                    "GET repos/socketry/example/environments/crates-io/deployment-branch-policies?per_page=100",
                    "PUT repos/socketry/example/environments/crates-io",
                    "GET repos/socketry/example/environments/crates-io",
                    "GET repos/socketry/example/actions/permissions/fork-pr-contributor-approval",
                    "PUT repos/socketry/example/actions/permissions/fork-pr-contributor-approval",
                    "PATCH repos/socketry/example",
                ]
            );
            assert_eq!(
                requested(&project, "fork-approval-request.json"),
                json!({"approval_policy": "all_external_contributors"})
            );

            // The branch ruleset becomes squash-only, keeps its merge queue, and,
            // without --approvals, keeps its required approval.
            let branch_body = requested(&project, "ruleset-42-request.json");
            let mut expected = branch_ruleset("main", 1, &["check".to_owned()]);
            expected["rules"]
                .as_array_mut()
                .unwrap()
                .push(existing_branch_ruleset_with_merge_queue()["rules"][3].clone());
            assert_eq!(branch_body, expected);
            let tag_body = requested(&project, "ruleset-43-request.json");
            assert_eq!(tag_body, tag_ruleset("v"));
            // Both rulesets were found by their former names, and are renamed.
            assert_eq!(branch_body["name"], "bake-cargo checks");
            assert_eq!(tag_body["name"], "bake-cargo release tags");
        }
    }

    #[test]
    fn keeps_an_existing_environment_without_reviewers_to_one_update() {
        let mut environment = Environment::new();
        let project = setup_project(
            &mut environment,
            &[
                (
                    "environments.json",
                    json!({"environments": [{"name": "other"}, {"name": "crates-io"}]}),
                ),
                (
                    "environment-1.json",
                    json!({
                        "name": "crates-io",
                        "protection_rules": [{"type": "wait_timer", "wait_timer": 5}],
                        "deployment_branch_policy": null,
                    }),
                ),
                (
                    "branch-policies-1.json",
                    json!({"branch_policies": [{"name": "main"}]}),
                ),
                ("environment-2.json", environment_without_reviewers()),
                (
                    "branch-policies-2.json",
                    json!({"branch_policies": [{"name": "main"}]}),
                ),
            ],
        );

        let result = apply_example(&project, None).unwrap();
        assert_eq!(
            requested(&project, "environment-update-1.json"),
            json!({"wait_timer": 5, "deployment_branch_policy": custom_policy()})
        );
        assert!(!project.root().join("environment-update-2.json").exists());
        assert_eq!(result["required_reviewers_removed"], false);
        // A policy GitHub lists without a type is a branch policy.
        assert_eq!(result["deployment_branch"], json!({"name": "main"}));
        assert_eq!(
            requests(&project)
                .iter()
                .filter(|request| *request == "PUT repos/socketry/example/environments/crates-io")
                .count(),
            1
        );
    }

    #[test]
    fn keeps_the_required_reviewers_when_the_branch_policy_is_not_confirmed() {
        let mut environment = Environment::new();
        let left = "so it was left with its required reviewers. Delete its other deployment branch and tag policies at https://github.com/socketry/example/settings/environments so that it deploys only from main, then run cargo:setup:github:apply again";
        for (saved_policy, policies, expected) in [
            (
                json!({"protected_branches": true, "custom_branch_policies": false}),
                main_branch_policy(),
                format!(
                    "environment crates-io in socketry/example does not deploy only from selected branches (GitHub reports {{\"custom_branch_policies\":false,\"protected_branches\":true}}), {left}"
                ),
            ),
            (
                JsonValue::Null,
                main_branch_policy(),
                format!(
                    "environment crates-io in socketry/example does not deploy only from selected branches (GitHub reports null), {left}"
                ),
            ),
            (
                json!({"protected_branches": false, "custom_branch_policies": true, "extra": true}),
                main_branch_policy(),
                "does not deploy only from selected branches".to_owned(),
            ),
            (
                custom_policy(),
                json!({"branch_policies": [
                    {"name": "main", "type": "branch"},
                    {"name": "release", "type": "branch"}
                ]}),
                format!(
                    "environment crates-io in socketry/example also deploys from branch release, {left}"
                ),
            ),
            (
                custom_policy(),
                json!({"branch_policies": [
                    {"name": "main", "type": "branch"},
                    {"name": "main", "type": "tag"}
                ]}),
                format!(
                    "environment crates-io in socketry/example also deploys from tag main, {left}"
                ),
            ),
            (
                custom_policy(),
                json!({"branch_policies": [{"name": "v*", "type": "tag"}, {}]}),
                format!(
                    "environment crates-io in socketry/example also deploys from tag v*, branch , {left}"
                ),
            ),
            (
                custom_policy(),
                json!({"total_count": 0, "branch_policies": []}),
                format!(
                    "environment crates-io in socketry/example has no main branch policy, {left}"
                ),
            ),
            (
                custom_policy(),
                json!({}),
                "GitHub returned an invalid deployment branch policies response".to_owned(),
            ),
        ] {
            let mut fixtures = existing_environment_fixtures();
            fixtures[3] = (
                "environment-2.json",
                environment_with_reviewers(saved_policy),
            );
            fixtures[4] = ("branch-policies-2.json", policies);
            let project = setup_project(&mut environment, &fixtures);

            let error = apply_example(&project, None).unwrap_err().to_string();
            assert!(error.contains(&expected), "{error}");
            // The reviewers were kept by the only environment update, and nothing
            // after the read-back was requested.
            assert_eq!(
                requested(&project, "environment-update-1.json"),
                kept_reviewers_update(5)
            );
            assert!(!project.root().join("environment-update-2.json").exists());
            let requests = requests(&project);
            assert_eq!(
                requests
                    .iter()
                    .filter(
                        |request| *request == "PUT repos/socketry/example/environments/crates-io"
                    )
                    .count(),
                1
            );
            assert!(
                !requests
                    .iter()
                    .any(|request| request.contains("fork-pr-contributor-approval")),
                "{requests:?}"
            );
        }
    }

    #[test]
    fn fails_when_github_keeps_the_required_reviewers_after_removing_them() {
        let mut environment = Environment::new();
        let mut fixtures = existing_environment_fixtures();
        fixtures[5] = (
            "environment-3.json",
            environment_with_reviewers(custom_policy()),
        );
        let project = setup_project(&mut environment, &fixtures);

        let error = apply_example(&project, None).unwrap_err().to_string();
        assert!(
            error.contains("GitHub kept the required reviewers of environment crates-io after they were removed; remove them in the environment's settings"),
            "{error}"
        );
        assert_eq!(
            requested(&project, "environment-update-2.json")["reviewers"],
            JsonValue::Null
        );
        assert!(
            requested(&project, "environment-update-2.json")
                .as_object()
                .unwrap()
                .contains_key("reviewers")
        );
        assert_eq!(
            requests(&project).last().unwrap(),
            "GET repos/socketry/example/environments/crates-io"
        );
    }

    #[test]
    fn adds_the_deployment_branch_only_when_it_is_missing() {
        let mut environment = Environment::new();
        let repository = Repository {
            owner: "socketry".to_owned(),
            name: "example".to_owned(),
        };
        let path = "repos/socketry/example/environments/crates-io/deployment-branch-policies";

        let existing = Project::new();
        with_fake_gh(
            &existing,
            &mut environment,
            &format!(
                "#!/bin/sh\ncase \"$3 $4\" in\n  'GET {path}?per_page=100') printf '%s' '{{\"branch_policies\":[{{\"name\":\"main\",\"type\":\"branch\"}}]}}' ;;\n  *) echo unexpected-request >&2; exit 1 ;;\nesac\n"
            ),
        );
        assert_eq!(
            ensure_deployment_branch(&existing.context(), &repository, "crates-io", "main")
                .unwrap()["type"],
            "branch"
        );

        let tag_only = Project::new();
        with_fake_gh(
            &tag_only,
            &mut environment,
            &format!(
                "#!/bin/sh\ncase \"$3 $4\" in\n  'GET {path}?per_page=100') printf '%s' '{{\"branch_policies\":[{{\"name\":\"main\",\"type\":\"tag\"}},{{\"name\":\"release\",\"type\":\"branch\"}}]}}' ;;\n  'POST {path}') cat >/dev/null; printf '%s' '{{\"created\":true}}' ;;\n  *) echo unexpected-request >&2; exit 1 ;;\nesac\n"
            ),
        );
        assert_eq!(
            ensure_deployment_branch(&tag_only.context(), &repository, "crates-io", "main")
                .unwrap()["created"],
            true
        );

        let malformed = Project::new();
        with_fake_gh(
            &malformed,
            &mut environment,
            "#!/bin/sh\nprintf '%s' '{}'\n",
        );
        assert!(
            ensure_deployment_branch(&malformed.context(), &repository, "crates-io", "main")
                .unwrap_err()
                .to_string()
                .contains("invalid deployment branch policies response")
        );
    }

    #[test]
    fn requires_fork_approval_without_loosening_a_stricter_policy() {
        assert_eq!(fork_approval_policy(None), "first_time_contributors");
        assert_eq!(
            fork_approval_policy(Some("first_time_contributors_new_to_github")),
            "first_time_contributors"
        );
        assert_eq!(
            fork_approval_policy(Some("all_external_contributors")),
            "all_external_contributors"
        );
    }

    #[test]
    fn refuses_to_protect_a_workspace_with_no_publishable_packages() {
        let _cargo_environment = Environment::new();
        let project = Project::new();
        project.write(
            "Cargo.toml",
            "[workspace]\nmembers = []\nresolver = \"3\"\n",
        );
        let repository = Repository {
            owner: "socketry".to_owned(),
            name: "example".to_owned(),
        };

        assert!(
            apply_setup(
                &project.context(),
                &repository,
                &Setup {
                    approvals: Some(1),
                    ..unqueued()
                },
            )
            .unwrap_err()
            .to_string()
            .contains("no publishable packages")
        );
    }

    #[test]
    fn plans_ruleset_and_tag_protection_shapes() {
        let branch = branch_ruleset("main", 0, &["test".to_owned()]);
        assert_eq!(branch["name"], "bake-cargo checks");
        assert_eq!(
            branch["rules"][0]["parameters"]["allowed_merge_methods"],
            json!(["squash"])
        );
        assert_eq!(
            branch["conditions"]["ref_name"]["include"][0],
            "refs/heads/main"
        );
        assert_eq!(
            branch["rules"][1]["parameters"]["required_status_checks"][0],
            json!({"context": "test", "integration_id": 15368})
        );
        assert_eq!(
            branch["bypass_actors"],
            json!([{
                "actor_id": 5,
                "actor_type": "RepositoryRole",
                "bypass_mode": "pull_request",
            }])
        );
        let tag = tag_ruleset("v");
        assert_eq!(
            tag["conditions"]["ref_name"]["include"],
            json!(["refs/tags/v*"])
        );
        assert_eq!(
            tag["rules"],
            json!([{"type": "deletion"}, {"type": "update"}])
        );
        assert_eq!(tag["bypass_actors"], json!([]));
    }
}
