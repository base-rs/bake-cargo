// Released under the MIT License.
// Copyright, 2026, by Samuel Williams.

use bake::{Context, Registry};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use tempfile::TempDir;

pub struct Project {
    directory: TempDir,
}

impl Project {
    pub fn new() -> Self {
        Self {
            directory: tempfile::tempdir().unwrap(),
        }
    }

    pub fn root(&self) -> &Path {
        self.directory.path()
    }

    pub fn context(&self) -> Context {
        Registry::new().context(self.root())
    }

    pub fn write(&self, path: impl AsRef<Path>, contents: &str) -> PathBuf {
        let path = self.root().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    pub fn single_package(&self, name: &str, version: &str) {
        self.write(
            "Cargo.toml",
            &format!("[package]\nname = {name:?}\nversion = {version:?}\nedition = \"2024\"\n"),
        );
        self.write("src/lib.rs", "// fixture\n");
    }

    pub fn executable(&self, name: &str, script: &str) -> PathBuf {
        let path = self.root().join("bin").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    pub fn cargo_proxy(&self, environment: &mut Environment, fail: Option<&str>) -> PathBuf {
        let real_cargo = cargo_path(environment.original("CARGO"));
        let log = self.root().join("cargo-arguments.log");
        let failure = fail.unwrap_or("");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$BAKE_TEST_CARGO_LOG\"\nif [ \"$1\" = metadata ]; then exec {} \"$@\"; fi\nif [ \"$1\" = \"$BAKE_TEST_CARGO_FAILURE\" ]; then echo 'fake cargo failure' >&2; exit 7; fi\nexit 0\n",
            shell_quote(&real_cargo)
        );
        let path = self.executable("cargo-proxy", &script);
        environment.set("CARGO", path.as_os_str());
        environment.set("BAKE_TEST_CARGO_LOG", log.as_os_str());
        environment.set("BAKE_TEST_CARGO_FAILURE", failure);
        path
    }

    pub fn cargo_arguments(&self) -> String {
        fs::read_to_string(self.root().join("cargo-arguments.log")).unwrap_or_default()
    }

    /// Put a `git` ahead on `PATH` that fails for one subcommand and otherwise runs the real git.
    pub fn git_proxy(&self, environment: &mut Environment, fail: Option<&str>) -> PathBuf {
        let real_git = std::env::split_paths(&environment.original("PATH").unwrap_or_default())
            .map(|directory| directory.join("git"))
            .find(|candidate| candidate.is_file())
            .expect("git is installed");
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"$BAKE_TEST_GIT_FAILURE\" ]; then echo 'fake git failure' >&2; exit 7; fi\nexec {} \"$@\"\n",
            shell_quote(&real_git)
        );
        let path = self.executable("git", &script);
        environment.set("BAKE_TEST_GIT_FAILURE", fail.unwrap_or(""));
        environment.prepend_path(&self.root().join("bin"));
        path
    }

    /// Put a `git` ahead on `PATH` that fails when its arguments are exactly `arguments`, and otherwise runs the real git.
    pub fn git_failing(&self, environment: &mut Environment, arguments: &str) {
        let real_git = std::env::split_paths(&environment.original("PATH").unwrap_or_default())
            .map(|directory| directory.join("git"))
            .find(|candidate| candidate.is_file())
            .expect("git is installed");
        let script = format!(
            "#!/bin/sh\nif [ \"$*\" = {} ]; then echo 'fake git failure' >&2; exit 7; fi\nexec {} \"$@\"\n",
            shell_quote(Path::new(arguments)),
            shell_quote(&real_git)
        );
        self.executable("git", &script);
        environment.prepend_path(&self.root().join("bin"));
    }
}

fn cargo_path(value: Option<OsString>) -> PathBuf {
    value
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("cargo"))
}

impl Default for Project {
    fn default() -> Self {
        Self::new()
    }
}

static ENVIRONMENT_LOCK: Mutex<()> = Mutex::new(());

/// Serialize tests that temporarily alter process environment variables.
/// A subscriber that enables every event and discards it, so tests run the
/// code that records a task's side effects, which `tracing` skips when no
/// subscriber listens.
struct Listening;

impl tracing::Subscriber for Listening {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, _: &tracing::Event<'_>) {}

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn the_listening_subscriber_accepts_spans() {
    tracing::subscriber::with_default(Listening, || {
        let span = tracing::info_span!("task", name = tracing::field::Empty);
        span.record("name", "publish");
        span.follows_from(&tracing::info_span!("release"));
        let _entered = span.enter();
        tracing::info!("Published");
    });
}

fn listen_to_diagnostics() {
    static LISTENING: std::sync::Once = std::sync::Once::new();
    LISTENING.call_once(|| {
        let _ = tracing::subscriber::set_global_default(Listening);
    });
}

pub struct Environment {
    _lock: MutexGuard<'static, ()>,
    original: HashMap<OsString, Option<OsString>>,
}

impl Environment {
    pub fn new() -> Self {
        listen_to_diagnostics();
        Self {
            _lock: ENVIRONMENT_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            original: HashMap::new(),
        }
    }

    pub fn set(&mut self, name: impl AsRef<OsStr>, value: impl AsRef<OsStr>) {
        let name = name.as_ref().to_owned();
        self.original
            .entry(name.clone())
            .or_insert_with(|| std::env::var_os(&name));
        // The environment lock keeps changes from racing with other tests in this crate.
        unsafe { std::env::set_var(name, value) };
    }

    pub fn original(&self, name: impl AsRef<OsStr>) -> Option<OsString> {
        match self.original.get(name.as_ref()) {
            Some(value) => value.clone(),
            None => std::env::var_os(name),
        }
    }

    pub fn remove(&mut self, name: impl AsRef<OsStr>) {
        let name = name.as_ref().to_owned();
        self.original
            .entry(name.clone())
            .or_insert_with(|| std::env::var_os(&name));
        // The environment lock keeps changes from racing with other tests in this crate.
        unsafe { std::env::remove_var(name) };
    }

    pub fn prepend_path(&mut self, directory: &Path) {
        let mut paths = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .collect::<Vec<_>>();
        paths.insert(0, directory.to_owned());
        self.set("PATH", std::env::join_paths(paths).unwrap());
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        for (name, value) in self.original.drain() {
            match value {
                Some(value) => unsafe { std::env::set_var(name, value) },
                None => unsafe { std::env::remove_var(name) },
            }
        }
    }
}

impl Default for Environment {
    fn default() -> Self {
        Self::new()
    }
}

pub fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// Each item of a generated workflow's `steps:` lists, whatever its first key, with the line after
/// it, where a step's timeout belongs.
pub fn workflow_steps(workflow: &str) -> Vec<(&str, &str)> {
    let lines: Vec<&str> = workflow.lines().collect();
    let mut steps = Vec::new();
    let mut in_steps = false;
    for (index, line) in lines.iter().enumerate() {
        if *line == "    steps:" {
            in_steps = true;
        } else if !line.is_empty() && !line.starts_with("      ") {
            in_steps = false;
        } else if in_steps && line.starts_with("      - ") {
            steps.push((*line, lines.get(index + 1).copied().unwrap_or_default()));
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_shell_quotes_project_test_fixtures() {
        let project = Project::default();
        let _environment = Environment::default();

        assert!(project.root().exists());
        assert_eq!(
            shell_quote(Path::new("path/with 'quote")),
            "'path/with '\\''quote'"
        );
    }

    #[test]
    fn cargo_path_uses_the_path_fallback_when_unset() {
        assert_eq!(cargo_path(None), PathBuf::from("cargo"));
        assert_eq!(
            cargo_path(Some(OsString::from("/usr/bin/cargo"))),
            PathBuf::from("/usr/bin/cargo")
        );
    }
}
