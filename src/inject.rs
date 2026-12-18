//! Injection of the git flow hooks in a repository

use std::fmt;
use std::fs;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use include_dir::{Dir, include_dir};

use crate::branches::{self, Answer, Branch, Repository, Request, Source};
use crate::output::{verbose, warning};

/// Why the hooks could not be injected in a repository
#[derive(Debug)]
pub enum Failure {
    /// Stop processing the repositories
    Fatal(String),
    /// Skip the repository and process the next ones (e.g.: the branches cannot be chosen without asking)
    Skipped(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Failure::Fatal(message) | Failure::Skipped(message) => f.write_str(message),
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Failure {
        Failure::Fatal(message)
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Failure {
        Failure::Fatal(message.to_string())
    }
}

/// The hooks shipped with hook-it, embedded at compile time
static HOOKS: Dir = include_dir!("$CARGO_MANIFEST_DIR/hooks");

/// The folders searched for the language when none are given
const DEFAULT_SOURCES: [&str; 4] = [".", "src", "backend", "src/backend"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Salesforce,
    Node,
    Go,
    Rust,
    Helm,
}

impl Language {
    /// The name of the folder carrying the language specific hooks
    pub fn name(self) -> &'static str {
        match self {
            Language::Salesforce => "salesforce",
            Language::Node => "node",
            Language::Go => "go",
            Language::Rust => "rust",
            Language::Helm => "helm",
        }
    }

    /// Detects the language of the code in the given folder
    pub fn detect(folder: &Path) -> Option<Language> {
        if folder.join("sfdx-project.json").exists() {
            Some(Language::Salesforce)
        } else if folder.join("Cargo.toml").exists() {
            // Before package.json, as a Rust backend may carry its web client at the root
            Some(Language::Rust)
        } else if folder.join("package.json").exists() {
            Some(Language::Node)
        } else if folder.join("go.mod").exists() {
            Some(Language::Go)
        } else {
            None
        }
    }

    /// Finds the language of the repository in the given source folders, the first match wins
    ///
    /// A Helm chart only makes a Helm repository when no other language is found in any of the folders
    pub fn find(repo: &Path, sources: &[&str]) -> Option<Language> {
        sources
            .iter()
            .find_map(|source| Language::detect(&repo.join(source)))
            .or_else(|| {
                sources
                    .iter()
                    .find_map(|source| Language::detect_helm(&repo.join(source)))
            })
    }

    /// Detects a Helm repository (e.g.: an umbrella chart) in the given folder
    ///
    /// Only used when no other language is found, as applications often carry their own chart
    pub fn detect_helm(folder: &Path) -> Option<Language> {
        let has_chart = folder.join("Chart.yaml").is_file()
            || folder.join("chart/Chart.yaml").is_file()
            || fs::read_dir(folder.join("charts")).is_ok_and(|entries| {
                entries
                    .flatten()
                    .any(|entry| entry.path().join("Chart.yaml").is_file())
            });
        has_chart.then_some(Language::Helm)
    }
}

/// The git flow implementations supporting hooks
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    Avh,
    Next,
}

pub struct Injector {
    /// The git executable
    pub git: String,
    /// The hooks folder, relative to the repository
    pub hooks_dir: PathBuf,
    /// The folders, relative to the repository, used to detect the language
    pub sources: Vec<String>,
    /// Copy the hooks from this folder instead of the embedded ones
    pub hooks_source: Option<PathBuf>,
    pub use_pull_requests: bool,
    /// The main (production) branch name to use when initializing git flow
    pub main_branch: Option<String>,
    /// The develop branch name to use when initializing git flow
    pub develop_branch: Option<String>,
    pub noop: bool,
    /// Never ask questions, the repositories needing an answer are skipped
    pub assume_yes: bool,
}

impl Injector {
    pub fn inject(&self, repo: &Path) -> Result<(), Failure> {
        // 0/ validation
        if !repo.is_dir() {
            return Err(format!("Folder {} does not exist", repo.display()).into());
        }
        if !repo.join(".git").is_dir() {
            return Err(format!("Folder {} is not a git repository", repo.display()).into());
        }
        // Use an absolute path, so the hooks path stored in the git config does not depend on the current folder
        let repo = &repo
            .canonicalize()
            .map_err(|err| format!("Failed to resolve {}: {err}", repo.display()))?;
        verbose!("Injecting git hooks into {}", repo.display());

        // 1/ make sure git flow is installed and initialized
        let flavor = self.git_flow_flavor(repo)?;
        verbose!("git flow: {flavor:?}");
        if self.is_git_flow_initialized(repo)? || self.import_shared_config(repo, flavor)? {
            self.check_branches(repo, flavor)?;
        } else {
            verbose!("Initializing git flow in repository {}", repo.display());
            // git-flow-next ignores the git flow AVH branch names when they are not in the repository config
            // (e.g.: gitflow.branch.develop=dev in ~/.gitconfig), and would create main and develop instead
            let (main, develop) = self.resolve_branches(repo)?;
            // git flow silently falls back to, or creates, other branches than the requested ones
            self.prepare_branches(repo, &main, &develop)?;
            let (master, develop) = (main.name, develop.name);
            let mut args: Vec<String> = Vec::new();
            match flavor {
                Flavor::Next => {
                    args.extend(["flow", "init", "-fd", "--tag", "v"].map(String::from));
                    args.extend(["--main".into(), master.clone()]);
                    args.extend(["--develop".into(), develop.clone()]);
                }
                Flavor::Avh => {
                    // git flow AVH has no flags for the branch names, it reads them from the git config.
                    // They are given as temporary overrides (git -c), so a failed initialization does not leave
                    // a gitflow.branch.master behind that would make the repository look initialized
                    args.extend(["-c".into(), format!("gitflow.branch.master={master}")]);
                    args.extend(["-c".into(), format!("gitflow.branch.develop={develop}")]);
                    args.extend(["flow", "init", "-fd", "--tag", "v"].map(String::from));
                }
            }
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            self.git_run(repo, &args).map_err(|err| {
                format!(
                    "Error while initializing git flow in repository {}: {err}",
                    repo.display()
                )
            })?;
            if !self.noop {
                if !self.is_git_flow_initialized(repo)? {
                    return Err(
                        "git flow was not installed properly, please install it manually".into(),
                    );
                }
                // git flow may pick other branches than the requested ones (e.g.: AVH falls back to an existing main)
                let (current_master, current_develop) = self.current_branches(repo, flavor)?;
                if master != current_master || develop != current_develop {
                    return Err(format!(
                        "git flow was initialized in {} with main branch \"{current_master}\" and develop branch \"{current_develop}\" instead of \"{master}\" and \"{develop}\". To change them, run: git flow init -f",
                        repo.display()
                    )
                    .into());
                }
            }
        }
        // Resetting the hooks folder, in case the repo was moved
        let hooks_path = repo.join(&self.hooks_dir);
        // The hooks folder before the reset (e.g.: in the previous location of the repo), as core.hooksPath may still point to it
        let previous_hooks_path = self.git_get(
            repo,
            &["config", "--type=path", "--get", "gitflow.path.hooks"],
        )?;

        // 2/ configure git flow
        verbose!("Configuring gitflow");
        let hooks_path_str = hooks_path.to_string_lossy();
        let use_pull_requests = if self.use_pull_requests {
            "true"
        } else {
            "false"
        };
        self.git_config(repo, "gitflow.path.hooks", &hooks_path_str)?;
        self.git_config(repo, "gitflow.prefix.versiontag", "v")?;
        if flavor == Flavor::Next {
            // git-flow-next stores the tag prefix per branch type
            self.git_config(repo, "gitflow.branch.release.tagprefix", "v")?;
            self.git_config(repo, "gitflow.branch.hotfix.tagprefix", "v")?;
            // Like git flow AVH, always create a merge commit when finishing releases and hotfixes
            self.git_config(repo, "gitflow.release.finish.no-ff", "true")?;
            self.git_config(repo, "gitflow.hotfix.finish.no-ff", "true")?;
        }
        self.git_config(repo, "gitflow.hotfix.finish.message", "Hotfix %tag%")?;
        self.git_config(repo, "gitflow.release.finish.message", "Release %tag%")?;
        self.git_config(repo, "gitflow.use-pull-request", use_pull_requests)?;
        for key in [
            "gitflow.allow-master-commit",
            "gitflow.allow-conflict-commit",
        ] {
            if self.git_get(repo, &["config", "--get", key])?.is_empty() {
                self.git_config(repo, key, "false")?;
            }
        }

        // 3/ find language
        // TODO: Also handle repos with multiple languages, like go and node (web kind of app, that have a backend and a frontend)
        let sources: Vec<&str> = if self.sources.is_empty() {
            DEFAULT_SOURCES.to_vec()
        } else {
            self.sources.iter().map(String::as_str).collect()
        };
        let language = Language::find(repo, &sources)
            .ok_or_else(|| format!("Unable to find language for {}", repo.display()))?;
        verbose!("Language: {}", language.name());

        // 4/ copy hooks
        if !hooks_path.is_dir() {
            if self.noop {
                println!("Would create folder {}", hooks_path.display());
            } else {
                fs::create_dir_all(&hooks_path).map_err(|err| {
                    format!(
                        "Error while creating hooks folder {}: {err}",
                        hooks_path.display()
                    )
                })?;
            }
        }
        // Save the user's own hooks before ours overwrite them, every one of them first, so nothing is overwritten if one cannot be saved
        for folder in ["common", language.name()] {
            for name in self.hook_names(folder)? {
                self.preserve_custom_hook(repo, &hooks_path, &name)?;
            }
        }
        verbose!("Copying hooks");
        for folder in ["common", language.name()] {
            self.copy_hooks(folder, &hooks_path).map_err(|err| {
                format!(
                    "Error while copying {folder} hooks to {}: {err}",
                    hooks_path.display()
                )
            })?;
        }

        // 5/ make sure git runs our hooks, even when the repository has its own hooks folder (e.g.: a committed .githooks)
        self.take_over_hooks_path(repo, &hooks_path, &previous_hooks_path)?;
        Ok(())
    }

    /// git only runs the hooks of core.hooksPath, which would skip our pre-commit hook
    /// When core.hooksPath points to another folder, it is saved in gitflow.path.custom-hooks and core.hooksPath points to our hooks,
    /// which forward every git hook to the custom folder (our hooks run the custom hook of the same name after their own checks)
    /// The forwarders are installed after our hooks, so core.hooksPath only moves once everything is in place
    /// core.hooksPath is not a custom folder when it points to our hooks, now or before the repo was moved or copied
    /// (previous_hooks_path), or to any folder carrying our pre-commit, as forwarding to it would loop
    fn take_over_hooks_path(
        &self,
        repo: &Path,
        hooks_path: &Path,
        previous_hooks_path: &str,
    ) -> Result<(), String> {
        let is_managed = |folder: &Path| {
            same_folder(folder, hooks_path)
                || (!previous_hooks_path.is_empty()
                    && same_folder(folder, &repo.join(previous_hooks_path)))
                || fs::read(folder.join("pre-commit")).is_ok_and(|contents| is_our_hook(&contents))
        };
        let hooks_path_config =
            self.git_get(repo, &["config", "--type=path", "--get", "core.hooksPath"])?;
        let mut custom_hooks = self.git_get(
            repo,
            &[
                "config",
                "--type=path",
                "--get",
                "gitflow.path.custom-hooks",
            ],
        )?;
        if !hooks_path_config.is_empty() && !is_managed(&repo.join(&hooks_path_config)) {
            custom_hooks = hooks_path_config.clone();
        }
        if custom_hooks.is_empty() {
            // core.hooksPath points to other git flow hooks: in the previous location of the repository (moved or copied),
            // or another folder of git flow hooks (e.g.: in the global config), git would run them instead of the ones just installed
            let configured = repo.join(&hooks_path_config);
            if !hooks_path_config.is_empty() && !same_folder(&configured, hooks_path) {
                let previous = !previous_hooks_path.is_empty()
                    && same_folder(&configured, &repo.join(previous_hooks_path));
                if !previous {
                    // Its other hooks will not run anymore (forwarding to it would run its git flow pre-commit, which loops)
                    let others: Vec<&str> = GIT_HOOKS
                        .iter()
                        .copied()
                        .filter(|name| {
                            fs::read(configured.join(name))
                                .is_ok_and(|contents| !is_forwarder(&contents))
                        })
                        .collect();
                    warning!(
                        "core.hooksPath pointed to the git flow hooks in {}, it now points to {}{}",
                        configured.display(),
                        hooks_path.display(),
                        if others.is_empty() {
                            String::new()
                        } else {
                            format!(
                                ". These hooks from that folder will not run anymore: {}",
                                others.join(", ")
                            )
                        }
                    );
                }
                self.git_config(repo, "core.hooksPath", &hooks_path.to_string_lossy())?;
            }
            return Ok(());
        }
        verbose!("Forwarding the git hooks to {custom_hooks}");
        let custom_path = repo.join(&custom_hooks);
        if is_managed(&custom_path) {
            // e.g.: set by hand to a folder of git flow hooks
            return Err(format!(
                "gitflow.path.custom-hooks ({custom_hooks}) is a git flow hooks folder, forwarding to it would loop. Set it to your own hooks folder (e.g.: git config gitflow.path.custom-hooks .githooks) or remove it (git config --unset gitflow.path.custom-hooks)"
            ));
        }
        let forwarder = self.hook_contents("forward", "forward-hook")?;
        for name in GIT_HOOKS {
            let destination = hooks_path.join(name);
            if let Ok(contents) = fs::read(&destination)
                && !is_forwarder(&contents)
            {
                // Not ours (e.g.: a hook installed by another tool in .git/hooks), leave it alone
                if custom_path.join(name).exists() {
                    warning!(
                        "{} is not a git flow hook, {} will not run. Move it away and run hook-it again",
                        destination.display(),
                        custom_path.join(name).display()
                    );
                }
                continue;
            }
            if self.noop {
                println!("Would write {}", destination.display());
                continue;
            }
            install_file(&destination, &forwarder)
                .map_err(|err| format!("Error while writing {}: {err}", destination.display()))?;
        }
        self.git_config(repo, "gitflow.path.custom-hooks", &custom_hooks)?;
        let hooks_path_str = hooks_path.to_string_lossy();
        if hooks_path_config.is_empty() || !same_folder(&repo.join(&hooks_path_config), hooks_path)
        {
            self.git_config(repo, "core.hooksPath", &hooks_path_str)?;
            warning!(
                "core.hooksPath now points to {hooks_path_str}, the hooks from {custom_hooks} still run (pre-commit, pre-flow-*, post-flow-* and filter-flow-* after the git flow checks). If core.hooksPath changes again (e.g.: husky), run hook-it again"
            );
        }
        Ok(())
    }

    /// Gives the contents of a hook, from the hooks folder given on the command line or the embedded ones
    fn hook_contents(&self, folder: &str, name: &str) -> Result<Vec<u8>, String> {
        match &self.hooks_source {
            Some(source) => {
                let path = source.join(folder).join(name);
                fs::read(&path).map_err(|err| format!("{}: {err}", path.display()))
            }
            None => HOOKS
                .get_file(format!("{folder}/{name}"))
                .map(|file| file.contents().to_vec())
                .ok_or_else(|| format!("No embedded hook {folder}/{name}")),
        }
    }

    /// Finds which git flow is installed, only git flow AVH and git-flow-next support hooks
    fn git_flow_flavor(&self, repo: &Path) -> Result<Flavor, String> {
        let version = self.git_get(repo, &["flow", "version"])?;
        if version.contains("AVH") {
            Ok(Flavor::Avh)
        } else if version.contains("git-flow-next") {
            Ok(Flavor::Next)
        } else {
            Err("git flow AVH edition or git-flow-next is needed for this to work".into())
        }
    }

    /// Warns when the branches given on the command line differ from the ones of an initialized repository
    /// The branches are not changed, as existing feature/release/hotfix branches depend on them
    fn check_branches(&self, repo: &Path, flavor: Flavor) -> Result<(), String> {
        if self.main_branch.is_none() && self.develop_branch.is_none() {
            return Ok(());
        }
        let (master, develop) = self.current_branches(repo, flavor)?;
        let differs = |wanted: &Option<String>, current: &str| {
            wanted.as_deref().is_some_and(|wanted| wanted != current)
        };
        if differs(&self.main_branch, &master) || differs(&self.develop_branch, &develop) {
            warning!(
                "git flow is already initialized in {} with main branch \"{master}\" and develop branch \"{develop}\", ignoring --main/--develop. To change them, run: git flow init -f",
                repo.display()
            );
        }
        Ok(())
    }

    /// Finds the main and develop branches of an initialized repository, like the hooks do (see functions.sh)
    /// git-flow-next: the main branch is the base branch without parent, the develop branch is the parent of features
    /// git flow AVH: gitflow.branch.master and gitflow.branch.develop
    fn current_branches(&self, repo: &Path, flavor: Flavor) -> Result<(String, String), String> {
        let is_next = flavor == Flavor::Next
            && self.git_get(
                repo,
                &["config", "--local", "--bool", "gitflow.initialized"],
            )? == "true";
        if !is_next {
            return Ok((
                self.git_get(repo, &["config", "--get", "gitflow.branch.master"])?,
                self.git_get(repo, &["config", "--get", "gitflow.branch.develop"])?,
            ));
        }
        let types = self.git_get(
            repo,
            &[
                "config",
                "--local",
                "--get-regexp",
                r"^gitflow\.branch\..*\.type$",
            ],
        )?;
        let mut master = String::new();
        for line in types.lines() {
            let Some((key, "base")) = line.split_once(' ') else {
                continue;
            };
            let Some(name) = key
                .strip_prefix("gitflow.branch.")
                .and_then(|key| key.strip_suffix(".type"))
            else {
                continue;
            };
            let parent_key = format!("gitflow.branch.{name}.parent");
            if self
                .git_get(repo, &["config", "--get", &parent_key])?
                .is_empty()
            {
                master = name.to_string();
                break;
            }
        }
        let develop = self.git_get(repo, &["config", "--get", "gitflow.branch.feature.parent"])?;
        Ok((master, develop))
    }

    /// Finds the main and develop branches to initialize git flow with (see branches::choose)
    /// The user is asked when the branches cannot be told apart
    fn resolve_branches(&self, repo: &Path) -> Result<(Branch, Branch), Failure> {
        let local = self.branch_names(repo, "refs/heads/")?;
        let remote = self.branch_names(repo, "refs/remotes/origin/")?;
        // The git config is ignored when the command line gives the branch, so an invalid value there does not matter
        let configured = |key: &str, requested: &Option<String>| match requested {
            Some(_) => Ok(String::new()),
            None => self.git_get(repo, &["config", "--get", key]),
        };
        let configured_main = configured("gitflow.branch.master", &self.main_branch)?;
        let configured_develop = configured("gitflow.branch.develop", &self.develop_branch)?;
        // Like --main and --develop, as the names end up in git commands
        for (key, name) in [
            ("gitflow.branch.master", &configured_main),
            ("gitflow.branch.develop", &configured_develop),
        ] {
            if !name.is_empty() && !self.is_valid_branch_name(repo, name)? {
                return Err(Failure::Fatal(format!(
                    "{key} is set to \"{name}\" in your git config, which is not a valid branch name"
                )));
            }
        }
        verbose!(
            "Local branches: {}, branches on origin: {}",
            list_or_none(&local),
            list_or_none(&remote)
        );
        branches::choose(
            &Repository {
                local: &local,
                remote: &remote,
                configured_main: &configured_main,
                configured_develop: &configured_develop,
            },
            &Request {
                main: self.main_branch.as_deref(),
                develop: self.develop_branch.as_deref(),
            },
            |branches, create| self.ask_branches(repo, branches, create),
        )
    }

    /// Tells if git accepts the name as a branch name (e.g.: -D or a..b are refused)
    fn is_valid_branch_name(&self, repo: &Path, name: &str) -> Result<bool, String> {
        Command::new(&self.git)
            .arg("-C")
            .arg(repo)
            .args(["check-ref-format", "--branch", name])
            .output()
            .map(|output| output.status.success())
            .map_err(|err| format!("Failed to run {}: {err}", self.git))
    }

    /// The branches under the given prefix (e.g.: refs/heads/), without it
    fn branch_names(&self, repo: &Path, prefix: &str) -> Result<Vec<String>, String> {
        let output = self.git_get(repo, &["for-each-ref", "--format=%(refname)", prefix])?;
        Ok(output
            .lines()
            .filter_map(|line| line.strip_prefix(prefix))
            .filter(|name| *name != "HEAD")
            .map(String::from)
            .collect())
    }

    /// Asks the user which branches are the main and develop branches
    /// The repository is skipped when nobody can answer (no terminal, or --yes), giving up stops hook-it
    fn ask_branches(
        &self,
        repo: &Path,
        branches: &[String],
        create: Option<&str>,
    ) -> Result<Answer, Failure> {
        if self.assume_yes || !std::io::stdin().is_terminal() {
            return Err(Failure::Skipped(format!(
                "Cannot tell the main and develop branches of {} apart ({}), run hook-it again in a terminal, or with --main and --develop",
                repo.display(),
                branches.join(", ")
            )));
        }
        let gave_up = || {
            Failure::Fatal(format!(
                "No branches were chosen for {}, giving up",
                repo.display()
            ))
        };
        eprintln!(
            "Cannot tell the main and develop branches of {} apart, its branches are:",
            repo.display()
        );
        for (index, branch) in branches.iter().enumerate() {
            eprintln!("  {}) {branch}", index + 1);
        }
        let main = prompt_branch(
            "Which one is the main (production) branch?",
            branches,
            None,
            None,
        )?
        .ok_or_else(gave_up)?;
        let Some(create) = create else {
            return Ok((main, None));
        };
        match prompt_branch(
            "Which one is the develop branch?",
            branches,
            Some(&main),
            Some(&format!("c to create {create} from {main}")),
        )? {
            Some(develop) if develop.is_empty() => Ok((main, None)),
            Some(develop) => Ok((main, Some(develop))),
            None => Err(gave_up()),
        }
    }

    /// Makes sure the chosen branches exist locally, as git flow silently falls back to, or creates, other ones:
    /// git flow AVH picks an existing branch (e.g.: --main production picks main when production does not exist),
    /// git-flow-next creates the missing main branch from HEAD (a typo would create a new production branch)
    /// Branches that only exist on origin are created locally, tracking origin, missing branches are created from the other one
    fn prepare_branches(&self, repo: &Path, main: &Branch, develop: &Branch) -> Result<(), String> {
        // A branch created from the other one comes after it
        let ordered = match main.source {
            Source::Create(_) => [develop, main],
            _ => [main, develop],
        };
        // In a repository without any branch (e.g.: git init, then git fetch), the main branch is checked out from origin,
        // otherwise git flow would create a new initial commit, unrelated to the history of origin
        let mut unborn = self.git_get(repo, &["branch", "--list"])?.is_empty();
        // The start points are full refs, as short names can be ambiguous (e.g.: a tag named like the branch,
        // or a local branch named origin/main), and git refuses ambiguous names
        for branch in ordered {
            let name = &branch.name;
            let remote_ref = format!("refs/remotes/origin/{name}");
            match &branch.source {
                Source::Local | Source::GitFlow => {}
                Source::Remote if unborn => {
                    verbose!("Checking out the branch {name} from origin/{name}");
                    self.git_run(
                        repo,
                        &["checkout", "--quiet", "-b", name, "--track", &remote_ref],
                    )?;
                    unborn = false;
                }
                Source::Remote => {
                    verbose!("Creating the local branch {name}, tracking origin/{name}");
                    self.git_run(
                        repo,
                        &["branch", "--quiet", "--track", "--", name, &remote_ref],
                    )?;
                }
                Source::Create(from) => {
                    verbose!("Creating the branch {name} from {from}");
                    // -- so a branch name cannot be taken for an option (e.g.: -D would delete the branch)
                    self.git_run(
                        repo,
                        &[
                            "branch",
                            "--quiet",
                            "--no-track",
                            "--",
                            name,
                            &format!("refs/heads/{from}"),
                        ],
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Tells if git flow is initialized, git flow AVH sets gitflow.branch.master, git-flow-next sets gitflow.initialized
    /// Only gitflow.branch.master is checked for git flow AVH, as many repositories keep gitflow.branch.develop in the global config
    fn is_git_flow_initialized(&self, repo: &Path) -> Result<bool, String> {
        Ok(!self
            .git_get(repo, &["config", "--local", "gitflow.branch.master"])?
            .is_empty()
            || self.git_get(
                repo,
                &["config", "--local", "--bool", "gitflow.initialized"],
            )? == "true")
    }

    /// Copies the git-flow-next configuration shared in the repository (.gitflow, from git flow init --shared) into the local config
    /// git-flow-next reads .gitflow by itself, but git flow init ignores it and the hooks only read the git config,
    /// so a fresh clone would get git flow's default branches instead of the shared ones
    /// Tells if the configuration was imported
    fn import_shared_config(&self, repo: &Path, flavor: Flavor) -> Result<bool, String> {
        let shared = repo.join(".gitflow");
        if flavor != Flavor::Next || !shared.is_file() {
            return Ok(false);
        }
        let shared_str = shared.to_string_lossy();
        if self.git_get(
            repo,
            &[
                "config",
                "--file",
                &shared_str,
                "--bool",
                "gitflow.initialized",
            ],
        )? != "true"
        {
            return Ok(false);
        }
        verbose!("Importing the shared git flow configuration from {shared_str}");
        let entries = self.git_get(repo, &["config", "--file", &shared_str, "--list", "-z"])?;
        let mut skipped = Vec::new();
        for entry in entries.split('\0').filter(|entry| !entry.is_empty()) {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
            if is_shareable_key(key) {
                self.git_config(repo, key, value)?;
            } else {
                skipped.push(key);
            }
        }
        if !skipped.is_empty() {
            warning!(
                "Ignored these settings from {shared_str}, only the branch configuration is imported, set them yourself if you trust them: {}",
                skipped.join(", ")
            );
        }
        Ok(true)
    }

    /// Copies the user's own hook to <name>.local, before ours overwrites it (e.g.: pre-commit to pre-commit.local)
    /// Our hook runs <name>.local after its own checks
    /// A hook that is ours, from any version (i.e.: when upgrading), is not a custom hook and is simply replaced
    /// It is copied, not moved, so the user's hook stays in place if installing ours fails
    /// gitflow.path.<name> is updated when it points to the replaced hook, as it would point to ours afterwards
    fn preserve_custom_hook(
        &self,
        repo: &Path,
        hooks_path: &Path,
        name: &str,
    ) -> Result<(), String> {
        let hook = hooks_path.join(name);
        // Look at the entry itself, without following it: a dangling symlink still is the user's hook
        match fs::symlink_metadata(&hook) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(format!("Cannot check {}: {err}", hook.display())),
            Ok(_) => {}
        }
        let link = fs::read_link(&hook).ok();
        let contents = match fs::read(&hook) {
            Ok(contents) if is_our_hook(&contents) => return Ok(()),
            Ok(contents) => Some(contents),
            // A dangling symlink is saved as is
            Err(_) if link.is_some() => None,
            // It would be replaced without a backup
            Err(err) => {
                return Err(format!(
                    "Cannot read {} to save it before installing the git flow {name} hook: {err}",
                    hook.display()
                ));
            }
        };
        let local = hooks_path.join(format!("{name}.local"));
        // Never write onto an existing <name>.local, not even a dangling symlink (it would be written through)
        let local_exists = fs::symlink_metadata(&local).is_ok();
        // Saved by a previous run that could not install our hooks: the same symlink, or a copy of the same contents
        let already_saved = local_exists
            && match &link {
                Some(target) => {
                    fs::read_link(&local).is_ok_and(|local_target| &local_target == target)
                }
                None => {
                    !local.is_symlink()
                        && fs::read(&local)
                            .is_ok_and(|local_contents| Some(local_contents) == contents)
                }
            };
        match (local_exists, already_saved) {
            (_, true) => {}
            (true, false) => {
                return Err(format!(
                    "{} is not a git flow hook and {} already exists, move one of them away first",
                    hook.display(),
                    local.display()
                ));
            }
            (false, _) if self.noop => {
                println!("Would copy {} to {}", hook.display(), local.display());
            }
            (false, _) => {
                preserve_file(&hook, &local).map_err(|err| {
                    format!(
                        "Error while copying {} to {}: {err}",
                        hook.display(),
                        local.display()
                    )
                })?;
                if is_executable(&hook) {
                    warning!(
                        "Saved your {name} hook as {}, it will run after the git flow {name} hook",
                        local.display()
                    );
                } else {
                    warning!(
                        "Saved your {name} hook as {}, it is not executable, so like before it will not run (chmod +x to turn it on)",
                        local.display()
                    );
                }
            }
        }
        let key = format!("gitflow.path.{name}");
        let configured = self.git_get(repo, &["config", "--type=path", "--get", &key])?;
        if !configured.is_empty() && same_entry(&repo.join(&configured), &hook) {
            self.git_config(repo, &key, &local.to_string_lossy())?;
        }
        Ok(())
    }

    /// The names of the hooks of the given folder (common or a language), without the shell libraries they load (functions.sh, ...)
    fn hook_names(&self, folder: &str) -> Result<Vec<String>, String> {
        let names: Vec<String> = match &self.hooks_source {
            Some(source) => {
                let source = source.join(folder);
                fs::read_dir(&source)
                    .map_err(|err| format!("{}: {err}", source.display()))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|err| err.to_string())?
                    .into_iter()
                    .filter(|entry| entry.path().is_file())
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            }
            None => HOOKS
                .get_dir(folder)
                .ok_or_else(|| format!("No embedded hooks for {folder}"))?
                .files()
                .filter_map(|file| file.path().file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .collect(),
        };
        let mut names: Vec<String> = names
            .into_iter()
            .filter(|name| !name.ends_with(".sh"))
            .collect();
        names.sort();
        Ok(names)
    }

    /// Copies the hooks of the given folder (common or a language) into the hooks path
    fn copy_hooks(&self, folder: &str, hooks_path: &Path) -> Result<(), String> {
        match &self.hooks_source {
            Some(source) => {
                let source = source.join(folder);
                let mut entries = fs::read_dir(&source)
                    .map_err(|err| format!("{}: {err}", source.display()))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|err| err.to_string())?;
                entries.sort_by_key(|entry| entry.file_name());
                for entry in entries.iter().filter(|entry| entry.path().is_file()) {
                    let destination = hooks_path.join(entry.file_name());
                    if self.noop {
                        println!(
                            "Would copy {} to {}",
                            entry.path().display(),
                            destination.display()
                        );
                        continue;
                    }
                    fs::read(entry.path())
                        .and_then(|contents| install_file(&destination, &contents))
                        .map_err(|err| err.to_string())?;
                }
            }
            None => {
                let dir = HOOKS
                    .get_dir(folder)
                    .ok_or_else(|| format!("No embedded hooks for {folder}"))?;
                let mut files: Vec<_> = dir.files().collect();
                files.sort_by_key(|file| file.path());
                for file in files {
                    let name = file.path().file_name().expect("embedded files have a name");
                    let destination = hooks_path.join(name);
                    if self.noop {
                        println!("Would write {}", destination.display());
                        continue;
                    }
                    install_file(&destination, file.contents()).map_err(|err| err.to_string())?;
                }
            }
        }
        Ok(())
    }

    /// Runs git and returns its trimmed output, an unset configuration key gives an empty string
    fn git_get(&self, repo: &Path, args: &[&str]) -> Result<String, String> {
        let output = Command::new(&self.git)
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .map_err(|err| format!("Failed to run {}: {err}", self.git))?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Runs git, or only displays the command in noop mode
    fn git_run(&self, repo: &Path, args: &[&str]) -> Result<(), String> {
        if self.noop {
            println!(
                "Would run: {} -C {} {}",
                self.git,
                repo.display(),
                args.join(" ")
            );
            return Ok(());
        }
        let status = Command::new(&self.git)
            .arg("-C")
            .arg(repo)
            .args(args)
            .status()
            .map_err(|err| format!("Failed to run {}: {err}", self.git))?;
        match status.success() {
            true => Ok(()),
            false => Err(format!(
                "{} {} failed with {status}",
                self.git,
                args.join(" ")
            )),
        }
    }

    fn git_config(&self, repo: &Path, key: &str, value: &str) -> Result<(), String> {
        self.git_run(repo, &["config", key, value])
    }
}

/// The git hooks forwarded to gitflow.path.custom-hooks (see githooks(5)), pre-commit is ours and runs the custom one itself
const GIT_HOOKS: [&str; 27] = [
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "pre-merge-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "pre-rebase",
    "post-checkout",
    "post-merge",
    "pre-push",
    "pre-receive",
    "update",
    "proc-receive",
    "post-receive",
    "post-update",
    "reference-transaction",
    "push-to-checkout",
    "pre-auto-gc",
    "post-rewrite",
    "sendemail-validate",
    "fsmonitor-watchman",
    "p4-changelist",
    "p4-prepare-changelist",
    "p4-post-changelist",
    "p4-pre-submit",
    "post-index-change",
];

/// The branches, separated by commas, or "none"
fn list_or_none(branches: &[String]) -> String {
    if branches.is_empty() {
        "none".into()
    } else {
        branches.join(", ")
    }
}

/// Asks for a branch by its number until the answer is valid
/// Returns None when the user gives up (q, or end of input), an empty name for the extra choice (c)
fn prompt_branch(
    question: &str,
    branches: &[String],
    excluded: Option<&str>,
    extra: Option<&str>,
) -> Result<Option<String>, String> {
    let stdin = std::io::stdin();
    loop {
        let extra_text = extra.map(|extra| format!(", {extra}")).unwrap_or_default();
        eprint!(
            "{question} [1-{}{extra_text}, q to give up]: ",
            branches.len()
        );
        std::io::stderr()
            .flush()
            .map_err(|err| format!("Failed to write the question: {err}"))?;
        let mut answer = String::new();
        let read = stdin
            .lock()
            .read_line(&mut answer)
            .map_err(|err| format!("Failed to read the answer: {err}"))?;
        let answer = answer.trim();
        if read == 0 || answer.eq_ignore_ascii_case("q") {
            return Ok(None);
        }
        if extra.is_some() && answer.eq_ignore_ascii_case("c") {
            return Ok(Some(String::new()));
        }
        match answer.parse::<usize>() {
            Ok(number) if (1..=branches.len()).contains(&number) => {
                let branch = &branches[number - 1];
                if Some(branch.as_str()) == excluded {
                    eprintln!("{branch} is already the main branch");
                    continue;
                }
                return Ok(Some(branch.clone()));
            }
            _ => eprintln!(
                "Please answer with a number between 1 and {}",
                branches.len()
            ),
        }
    }
}

/// Tells if the setting can be imported from a committed .gitflow file: only the branch configuration of git-flow-next
/// The other settings (e.g.: gitflow.path.pre-commit, gitflow.allow-master-commit) would let any repository run its own scripts
/// on commit or turn the checks off, without the developer opting in
fn is_shareable_key(key: &str) -> bool {
    const BRANCH_KEYS: [&str; 10] = [
        "type",
        "parent",
        "startpoint",
        "upstreamstrategy",
        "downstreamstrategy",
        "prefix",
        "autoupdate",
        "tag",
        "tagprefix",
        "worktree",
    ];
    if key == "gitflow.version" || key == "gitflow.initialized" {
        return true;
    }
    // Branch names can contain dots (e.g.: gitflow.branch.v1.x.type), the setting is the last part
    key.strip_prefix("gitflow.branch.")
        .and_then(|rest| rest.rsplit_once('.'))
        .is_some_and(|(name, setting)| !name.is_empty() && BRANCH_KEYS.contains(&setting))
}

/// Tells if the hook is one of our forwarders
fn is_forwarder(contents: &[u8]) -> bool {
    String::from_utf8_lossy(contents).contains("# gitflow-hooks: forwarder")
}

/// Tells if both paths are the same folder, when they exist, or the same path otherwise
fn same_folder(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// Tells if the hook is one of ours (any version): they all load our functions.sh,
/// but the first post-flow-feature-publish and post-flow-release-publish (up to v1.0.7), recognized by their message
fn is_our_hook(contents: &[u8]) -> bool {
    let contents = String::from_utf8_lossy(contents);
    contents.contains("\"$HOOKS_DIR\"/functions.sh")
        || contents
            .contains("branch after the PR is merged. It will be deleted automatically when the")
}

/// Saves a hook under another name, a symlink stays a symlink to the same target (e.g.: a committed .githooks/pre-commit),
/// so the changes of its target still apply. Elsewhere than on Unix, the contents and permissions are copied
fn preserve_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Ok(target) = fs::read_link(source) {
        // Both are in the same folder, so a relative target stays valid
        return std::os::unix::fs::symlink(target, destination);
    }
    fs::copy(source, destination).map(|_| ())
}

/// Tells if both paths name the same entry of the same folder, without following the entry itself if it is a symlink
fn same_entry(left: &Path, right: &Path) -> bool {
    left.file_name() == right.file_name()
        && match (left.parent(), right.parent()) {
            (Some(left), Some(right)) => same_folder(left, right),
            _ => false,
        }
}

/// Writes an executable hook through a temporary file renamed over the destination:
/// a symlink is replaced, not written through (it could point to a committed hook, e.g.: .githooks/pre-commit),
/// and the previous file stays in place if writing fails
fn install_file(destination: &Path, contents: &[u8]) -> std::io::Result<()> {
    let name = destination
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = destination.with_file_name(format!(".{name}.hook-it.tmp"));
    let _ = fs::remove_file(&temporary);
    let result = fs::write(&temporary, contents)
        .and_then(|_| make_executable(&temporary))
        .and_then(|_| fs::rename(&temporary, destination));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Tells if git would run the hook, git ignores the hooks that are not executable (on Windows, they all are)
#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    true
}

#[cfg(unix)]
fn make_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn injector() -> Injector {
        Injector {
            git: "git".into(),
            hooks_dir: ".git/hooks".into(),
            sources: Vec::new(),
            hooks_source: None,
            use_pull_requests: false,
            main_branch: None,
            develop_branch: None,
            noop: false,
            assume_yes: false,
        }
    }

    fn temp_hooks(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hook-it-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn detects_helm_repositories() {
        let dir = temp_hooks("helm-root");
        assert_eq!(Language::detect_helm(&dir), None);
        fs::write(dir.join("Chart.yaml"), "apiVersion: v2\n").unwrap();
        assert_eq!(Language::detect_helm(&dir), Some(Language::Helm));
        fs::remove_dir_all(&dir).unwrap();

        for chart in ["chart", "charts/myapp"] {
            let dir = temp_hooks("helm-sub");
            fs::create_dir_all(dir.join(chart)).unwrap();
            fs::write(dir.join(chart).join("Chart.yaml"), "apiVersion: v2\n").unwrap();
            assert_eq!(Language::detect_helm(&dir), Some(Language::Helm), "{chart}");
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn prefers_the_application_language_over_its_chart() {
        let dir = temp_hooks("helm-go");
        fs::create_dir_all(dir.join("chart")).unwrap();
        fs::write(dir.join("chart/Chart.yaml"), "apiVersion: v2\n").unwrap();
        assert_eq!(Language::find(&dir, &DEFAULT_SOURCES), Some(Language::Helm));
        // The chart at the root does not hide the code in a source folder
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/go.mod"), "module example.com/app\n").unwrap();
        assert_eq!(Language::find(&dir, &DEFAULT_SOURCES), Some(Language::Go));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recognizes_our_pre_commit() {
        let ours = HOOKS.get_file("common/pre-commit").unwrap().contents();
        assert!(is_our_hook(ours));
        assert!(!is_our_hook(b"#!/bin/sh\nmake lint\n"));
    }

    #[test]
    fn recognizes_our_forwarder() {
        let forwarder = injector().hook_contents("forward", "forward-hook").unwrap();
        assert!(is_forwarder(&forwarder));
        assert!(!is_our_hook(&forwarder));
        assert!(!is_forwarder(b"#!/bin/sh\nctags -R\n"));
        assert!(!GIT_HOOKS.contains(&"pre-commit"));
    }

    #[test]
    fn our_hooks_folder_is_not_a_custom_one() {
        let dir = temp_hooks("managed");
        let ours = HOOKS.get_file("common/pre-commit").unwrap().contents();
        fs::write(dir.join("pre-commit"), ours).unwrap();
        // A hooks folder from the previous location of the repository, which carries our pre-commit
        assert!(fs::read(dir.join("pre-commit")).is_ok_and(|contents| is_our_hook(&contents)));
        assert!(same_folder(&dir, &dir.join(".")));
        assert!(!same_folder(&dir, &dir.join("missing")));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn imports_only_the_branch_configuration() {
        assert!(is_shareable_key("gitflow.initialized"));
        assert!(is_shareable_key("gitflow.branch.feature.parent"));
        assert!(is_shareable_key("gitflow.branch.v1.x.type"));
        assert!(!is_shareable_key("gitflow.path.pre-commit"));
        assert!(!is_shareable_key("gitflow.path.hooks"));
        assert!(!is_shareable_key("gitflow.allow-master-commit"));
        assert!(!is_shareable_key("gitflow.branch.feature.hook"));
        assert!(!is_shareable_key("gitflow.branch.type"));
    }

    #[cfg(unix)]
    #[test]
    fn replaces_symlinks_instead_of_writing_through() {
        let dir = temp_hooks("symlink");
        fs::create_dir_all(dir.join("shared")).unwrap();
        fs::write(dir.join("shared/pre-commit"), "#!/bin/sh\nteam\n").unwrap();
        std::os::unix::fs::symlink("shared/pre-commit", dir.join("pre-commit")).unwrap();
        preserve_file(&dir.join("pre-commit"), &dir.join("pre-commit.local")).unwrap();
        install_file(&dir.join("pre-commit"), b"#!/bin/sh\nours\n").unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("shared/pre-commit")).unwrap(),
            "#!/bin/sh\nteam\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("pre-commit")).unwrap(),
            "#!/bin/sh\nours\n"
        );
        assert!(!dir.join("pre-commit").is_symlink());
        assert_eq!(
            fs::read_link(dir.join("pre-commit.local")).unwrap(),
            PathBuf::from("shared/pre-commit")
        );
        assert!(!dir.join(".pre-commit.hook-it.tmp").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn saves_a_dangling_pre_commit_symlink() {
        let dir = temp_hooks("dangling");
        std::os::unix::fs::symlink("missing/pre-commit", dir.join("pre-commit")).unwrap();
        injector()
            .preserve_custom_hook(&dir, &dir, "pre-commit")
            .unwrap();
        assert_eq!(
            fs::read_link(dir.join("pre-commit.local")).unwrap(),
            PathBuf::from("missing/pre-commit")
        );
        // A second run (e.g.: after a failed installation) accepts it
        injector()
            .preserve_custom_hook(&dir, &dir, "pre-commit")
            .unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn never_writes_through_a_dangling_local() {
        let dir = temp_hooks("dangling-local");
        fs::write(dir.join("pre-commit"), "#!/bin/sh\nmake lint\n").unwrap();
        std::os::unix::fs::symlink("target", dir.join("pre-commit.local")).unwrap();
        assert!(
            injector()
                .preserve_custom_hook(&dir, &dir, "pre-commit")
                .is_err()
        );
        assert!(!dir.join("target").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_to_replace_an_unreadable_pre_commit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_hooks("unreadable");
        fs::write(dir.join("pre-commit"), "#!/bin/sh\nmake lint\n").unwrap();
        fs::set_permissions(dir.join("pre-commit"), fs::Permissions::from_mode(0o000)).unwrap();
        // root reads anything, nothing to check then
        if fs::read(dir.join("pre-commit")).is_err() {
            assert!(
                injector()
                    .preserve_custom_hook(&dir, &dir, "pre-commit")
                    .is_err()
            );
            assert!(!dir.join("pre-commit.local").exists());
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn copies_custom_pre_commit() {
        let dir = temp_hooks("custom");
        fs::write(dir.join("pre-commit"), "#!/bin/sh\nmake lint\n").unwrap();
        injector()
            .preserve_custom_hook(&dir, &dir, "pre-commit")
            .unwrap();
        // Still in place, in case installing our hooks fails
        assert!(dir.join("pre-commit").exists());
        assert_eq!(
            fs::read_to_string(dir.join("pre-commit.local")).unwrap(),
            "#!/bin/sh\nmake lint\n"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keeps_our_pre_commit() {
        let dir = temp_hooks("ours");
        let ours = HOOKS.get_file("common/pre-commit").unwrap().contents();
        fs::write(dir.join("pre-commit"), ours).unwrap();
        injector()
            .preserve_custom_hook(&dir, &dir, "pre-commit")
            .unwrap();
        assert!(dir.join("pre-commit").exists());
        assert!(!dir.join("pre-commit.local").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn accepts_a_previous_copy() {
        let dir = temp_hooks("retry");
        fs::write(dir.join("pre-commit"), "#!/bin/sh\nmake lint\n").unwrap();
        fs::write(dir.join("pre-commit.local"), "#!/bin/sh\nmake lint\n").unwrap();
        injector()
            .preserve_custom_hook(&dir, &dir, "pre-commit")
            .unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_to_overwrite_existing_local() {
        let dir = temp_hooks("both");
        fs::write(dir.join("pre-commit"), "#!/bin/sh\nmake lint\n").unwrap();
        fs::write(dir.join("pre-commit.local"), "#!/bin/sh\nmake test\n").unwrap();
        assert!(
            injector()
                .preserve_custom_hook(&dir, &dir, "pre-commit")
                .is_err()
        );
        assert!(dir.join("pre-commit").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recognizes_all_our_hooks() {
        let injector = injector();
        for folder in ["common", "go", "helm", "node", "rust", "salesforce"] {
            for name in injector.hook_names(folder).unwrap() {
                let contents = HOOKS
                    .get_file(format!("{folder}/{name}"))
                    .unwrap()
                    .contents();
                assert!(
                    is_our_hook(contents),
                    "{folder}/{name} is not recognized as ours"
                );
            }
        }
    }

    #[test]
    fn recognizes_our_legacy_publish_hooks() {
        // post-flow-feature-publish up to v1.0.7, it did not load functions.sh
        let legacy = concat!(
            "#!/usr/bin/env bash\n",
            "branch=$(git rev-parse --abbrev-ref HEAD)\n",
            "  echo \"Do not delete the feature branch after the PR is merged. It will be deleted automatically when the feature is finished.\"\n",
        );
        assert!(is_our_hook(legacy.as_bytes()));
    }

    #[test]
    fn lists_the_hooks_without_the_libraries() {
        let names = injector().hook_names("common").unwrap();
        assert!(names.contains(&"pre-commit".to_string()));
        assert!(names.contains(&"post-flow-release-start".to_string()));
        assert!(names.contains(&"filter-flow-release-start-version".to_string()));
        assert!(!names.iter().any(|name| name.ends_with(".sh")));
        assert!(injector().hook_names("go").unwrap().is_empty());
    }

    #[test]
    fn copies_any_custom_hook() {
        let dir = temp_hooks("custom-flow");
        fs::write(dir.join("post-flow-release-start"), "#!/bin/sh\nnotify\n").unwrap();
        injector()
            .preserve_custom_hook(&dir, &dir, "post-flow-release-start")
            .unwrap();
        assert!(dir.join("post-flow-release-start").exists());
        assert_eq!(
            fs::read_to_string(dir.join("post-flow-release-start.local")).unwrap(),
            "#!/bin/sh\nnotify\n"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn upgrades_our_hooks_without_saving_them() {
        let dir = temp_hooks("upgrade");
        let ours = HOOKS
            .get_file("common/pre-flow-release-finish")
            .unwrap()
            .contents();
        fs::write(dir.join("pre-flow-release-finish"), ours).unwrap();
        injector()
            .preserve_custom_hook(&dir, &dir, "pre-flow-release-finish")
            .unwrap();
        assert!(!dir.join("pre-flow-release-finish.local").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Runs git in the folder for the tests, without the user's global config
    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    /// Creates a repository with the given branches, configured like ~/.gitconfig with master and dev
    /// The configuration is local, so the tests do not depend on the user's global config
    fn temp_repo(name: &str, branches: &[&str]) -> PathBuf {
        let dir = temp_hooks(name);
        git(&dir, &["init", "-q", "-b", branches[0]]);
        git(&dir, &["commit", "-q", "--allow-empty", "-m", "init"]);
        for branch in &branches[1..] {
            git(&dir, &["branch", branch]);
        }
        git(&dir, &["config", "gitflow.branch.master", "master"]);
        git(&dir, &["config", "gitflow.branch.develop", "dev"]);
        dir
    }

    #[test]
    fn finish_hooks_check_chart_release_versions_by_default() {
        let dir = temp_repo("finish-chart-version", &["master"]);
        let hooks = Path::new(env!("CARGO_MANIFEST_DIR")).join("hooks/common");
        let helm_hooks = temp_hooks("finish-chart-helm-hooks");
        for file in [
            "functions.sh",
            "pre-flow-release-finish",
            "pre-flow-hotfix-finish",
        ] {
            fs::copy(hooks.join(file), helm_hooks.join(file)).unwrap();
        }
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("hooks/helm/functions-lang.sh"),
            helm_hooks.join("functions-lang.sh"),
        )
        .unwrap();
        fs::create_dir_all(dir.join("chart")).unwrap();
        fs::create_dir_all(dir.join("nested")).unwrap();
        git(&dir, &["config", "gitflow.use-pull-request", "false"]);

        let commit = || {
            git(&dir, &["add", "--all"]);
            git(&dir, &["commit", "-q", "--allow-empty", "-m", "chart"]);
        };
        let run = |hook: &str, branch: &str, helm: bool| {
            let hooks = if helm { &helm_hooks } else { &hooks };
            Command::new("bash")
                .arg(hooks.join(format!("pre-flow-{hook}-finish")))
                .args(["1.2.3", "", branch])
                .current_dir(dir.join("nested"))
                .env("HOOKS_DIR", hooks)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap()
        };

        fs::write(dir.join("chart/Chart.yaml"), "version: 1.2.3-dev\n").unwrap();
        commit();
        git(&dir, &["branch", "release/invalid"]);
        fs::write(dir.join("chart/Chart.yaml"), "version: 1.2.3\n").unwrap();
        commit();
        for hook in ["release", "hotfix"] {
            let result = run(hook, "release/invalid", false);
            assert!(
                !result.status.success(),
                "{hook}: prerelease on another branch accepted"
            );
            assert!(String::from_utf8_lossy(&result.stderr).contains("without a suffix"));
        }
        fs::write(dir.join("chart/Chart.yaml"), "version: 1.2.3-rc\n").unwrap();
        assert!(
            run("release", "master", false).status.success(),
            "uncommitted change affected check"
        );
        fs::remove_file(dir.join("chart/Chart.yaml")).unwrap();
        assert!(
            run("hotfix", "master", false).status.success(),
            "deleted working-tree chart affected check"
        );
        assert!(
            !run("release", "missing", false).status.success(),
            "missing branch accepted"
        );

        for version in ["1.2.3-rc.1", "1.2.3+build", "not-a-version", ""] {
            fs::write(
                dir.join("chart/Chart.yaml"),
                format!("version: {version}\n"),
            )
            .unwrap();
            commit();
            assert!(
                !run("release", "master", false).status.success(),
                "accepted {version:?}"
            );
        }
        for version in ["01.2.3", "1.02.3", "1.2.03", "00.0.0", "\"1.02.3\""] {
            fs::write(
                dir.join("chart/Chart.yaml"),
                format!("version: {version}\n"),
            )
            .unwrap();
            commit();
            for hook in ["release", "hotfix"] {
                let result = run(hook, "master", false);
                assert!(!result.status.success(), "{hook} accepted {version:?}");
                assert!(String::from_utf8_lossy(&result.stderr).contains("leading zeroes"));
            }
        }
        fs::write(dir.join("chart/Chart.yaml"), "appVersion: 1.2.3\n").unwrap();
        commit();
        assert!(
            !run("release", "master", false).status.success(),
            "missing version accepted"
        );
        for version in [
            "0.0.0",
            "10.0.10",
            "1.2.3",
            "\"1.2.3\" # release",
            "'1.2.3'",
        ] {
            fs::write(
                dir.join("chart/Chart.yaml"),
                format!("appVersion: 1.2.3-dev\nversion: {version}\n"),
            )
            .unwrap();
            commit();
            assert!(
                run("release", "master", false).status.success(),
                "rejected {version:?}"
            );
        }
        git(&dir, &["config", "gitflow.path.chart", "other-chart"]);
        assert!(
            run("release", "master", false).status.success(),
            "absent chart rejected"
        );
        fs::create_dir_all(dir.join("other-chart")).unwrap();
        fs::write(dir.join("other-chart/Chart.yaml"), "version: 1.0.0-rc\n").unwrap();
        commit();
        assert!(
            !run("release", "master", false).status.success(),
            "configured chart ignored"
        );
        git(
            &dir,
            &[
                "config",
                "gitflow.path.chart",
                dir.join("other-chart").to_str().unwrap(),
            ],
        );
        assert!(
            !run("release", "master", false).status.success(),
            "absolute chart path ignored"
        );

        git(&dir, &["config", "--unset", "gitflow.path.chart"]);
        fs::remove_file(dir.join("chart/Chart.yaml")).unwrap();
        fs::remove_file(dir.join("other-chart/Chart.yaml")).unwrap();
        fs::write(dir.join("Chart.yaml"), "version: 1.0.0-rc\n").unwrap();
        commit();
        assert!(
            !run("release", "master", true).status.success(),
            "root Helm chart ignored"
        );
        git(&dir, &["branch", "release/root-chart"]);
        fs::write(dir.join("chart/Chart.yaml"), "version: 1.0.0\n").unwrap();
        commit();
        assert!(
            run("release", "master", true).status.success(),
            "default chart did not take priority"
        );
        fs::remove_file(dir.join("chart/Chart.yaml")).unwrap();
        fs::remove_file(dir.join("Chart.yaml")).unwrap();
        fs::create_dir_all(dir.join("charts/myapp")).unwrap();
        fs::write(dir.join("charts/myapp/Chart.yaml"), "version: 1.0.0-rc\n").unwrap();
        commit();
        assert!(
            !run("hotfix", "master", true).status.success(),
            "nested Helm chart ignored"
        );
        let result = run("release", "release/root-chart", true);
        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr)
                .contains("Chart.yaml on branch release/root-chart")
        );
        fs::write(dir.join("custom.yaml"), "version: 1.0.0-rc\n").unwrap();
        fs::write(dir.join("charts/myapp/Chart.yaml"), "version: 1.0.0\n").unwrap();
        commit();
        git(&dir, &["config", "gitflow.path.versionfile", "custom.yaml"]);
        assert!(
            !run("release", "master", true).status.success(),
            "configured Helm version file ignored"
        );
        git(
            &dir,
            &["config", "gitflow.path.versionfile", "missing.yaml"],
        );
        assert!(
            !run("release", "master", true).status.success(),
            "missing Helm version file accepted"
        );
        git(
            &dir,
            &[
                "config",
                "gitflow.chart-version-must-follow-simver",
                "false",
            ],
        );
        assert!(
            run("release", "master", true).status.success(),
            "explicitly disabled check ran"
        );
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&helm_hooks).unwrap();
    }

    fn local_branch_exists(dir: &Path, branch: &str) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    fn rev(dir: &Path, reference: &str) -> String {
        injector()
            .git_get(dir, &["rev-parse", "--verify", reference])
            .unwrap()
    }

    fn resolved(branches: &(Branch, Branch)) -> (&str, &str) {
        (branches.0.name.as_str(), branches.1.name.as_str())
    }

    #[test]
    fn reads_the_branches_of_the_repository() {
        let dir = temp_repo("read-branches", &["production", "dev", "main", "develop"]);
        let branches = injector().resolve_branches(&dir).unwrap();
        assert_eq!(resolved(&branches), ("main", "dev"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tracks_the_develop_branch_of_origin() {
        let origin = temp_repo("origin-branches", &["production", "develop"]);
        let dir = temp_hooks("origin-clone");
        git(&dir, &["clone", "-q", &origin.to_string_lossy(), "."]);
        git(&dir, &["config", "gitflow.branch.master", "master"]);
        git(&dir, &["config", "gitflow.branch.develop", "dev"]);
        let injector = injector();
        let (main, develop) = injector.resolve_branches(&dir).unwrap();
        assert_eq!(
            (main.name.as_str(), develop.name.as_str()),
            ("production", "develop")
        );
        injector.prepare_branches(&dir, &main, &develop).unwrap();
        assert_eq!(
            rev(&dir, "refs/heads/develop"),
            rev(&origin, "refs/heads/develop")
        );
        assert!(!local_branch_exists(&dir, "dev"));
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&origin).unwrap();
    }

    #[test]
    fn checks_out_origin_in_a_repository_without_branches() {
        let origin = temp_repo("unborn-origin", &["main", "develop"]);
        let dir = temp_hooks("unborn-clone");
        git(&dir, &["init", "-q", "-b", "main"]);
        git(
            &dir,
            &["remote", "add", "origin", &origin.to_string_lossy()],
        );
        git(&dir, &["fetch", "-q", "origin"]);
        git(&dir, &["config", "gitflow.branch.master", "master"]);
        git(&dir, &["config", "gitflow.branch.develop", "dev"]);
        let injector = injector();
        let (main, develop) = injector.resolve_branches(&dir).unwrap();
        assert_eq!(
            (main.name.as_str(), develop.name.as_str()),
            ("main", "develop")
        );
        injector.prepare_branches(&dir, &main, &develop).unwrap();
        // The local branches are the ones of origin, not new ones
        assert_eq!(
            rev(&dir, "refs/heads/main"),
            rev(&origin, "refs/heads/main")
        );
        assert_eq!(
            rev(&dir, "refs/heads/develop"),
            rev(&origin, "refs/heads/develop")
        );
        assert_eq!(rev(&dir, "HEAD"), rev(&origin, "refs/heads/main"));
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&origin).unwrap();
    }

    #[test]
    fn creates_the_missing_main_branch_from_develop() {
        let dir = temp_repo("missing-main", &["dev"]);
        let injector = injector();
        let (main, develop) = injector.resolve_branches(&dir).unwrap();
        assert_eq!(
            (main.name.as_str(), develop.name.as_str()),
            ("master", "dev")
        );
        injector.prepare_branches(&dir, &main, &develop).unwrap();
        assert_eq!(rev(&dir, "refs/heads/master"), rev(&dir, "refs/heads/dev"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn skips_the_repository_when_nobody_can_answer() {
        let dir = temp_repo("cannot-ask", &["bar", "foo"]);
        let injector = Injector {
            assume_yes: true,
            ..injector()
        };
        assert!(matches!(
            injector.resolve_branches(&dir),
            Err(Failure::Skipped(_))
        ));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_invalid_configured_branch_names() {
        let dir = temp_repo("invalid-names", &["dev", "feature/x"]);
        git(&dir, &["checkout", "-q", "feature/x"]);
        git(&dir, &["config", "gitflow.branch.master", "-D"]);
        assert!(matches!(
            injector().resolve_branches(&dir),
            Err(Failure::Fatal(_))
        ));
        assert!(local_branch_exists(&dir, "dev"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn branch_names_are_never_options() {
        let dir = temp_repo("not-options", &["dev", "feature/x"]);
        git(&dir, &["checkout", "-q", "feature/x"]);
        let main = Branch {
            name: "-D".into(),
            source: Source::Create("dev".into()),
        };
        let develop = Branch {
            name: "dev".into(),
            source: Source::Local,
        };
        assert!(injector().prepare_branches(&dir, &main, &develop).is_err());
        assert!(local_branch_exists(&dir, "dev"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_command_line_overrides_invalid_configured_branch_names() {
        let dir = temp_repo("override-invalid-names", &["main", "develop"]);
        git(&dir, &["config", "gitflow.branch.master", "-D"]);
        git(&dir, &["config", "gitflow.branch.develop", "bad..name"]);
        let both = Injector {
            main_branch: Some("main".into()),
            develop_branch: Some("develop".into()),
            ..injector()
        };
        let branches = both.resolve_branches(&dir).unwrap();
        assert_eq!(resolved(&branches), ("main", "develop"));
        // Only the overridden one is ignored
        let main_only = Injector {
            main_branch: Some("main".into()),
            ..injector()
        };
        assert!(matches!(
            main_only.resolve_branches(&dir),
            Err(Failure::Fatal(_))
        ));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn prepares_branches_with_ambiguous_names() {
        let origin = temp_repo("ambiguous-origin", &["dev", "production"]);
        let dir = temp_hooks("ambiguous-clone");
        git(
            &dir,
            &["clone", "-q", "-b", "dev", &origin.to_string_lossy(), "."],
        );
        // A tag named like the develop branch, on another commit, and a local branch named like the remote one
        git(&dir, &["commit", "-q", "--allow-empty", "-m", "tagged"]);
        git(&dir, &["tag", "dev"]);
        git(&dir, &["reset", "-q", "--hard", "origin/dev"]);
        git(&dir, &["branch", "origin/production", "refs/heads/dev"]);
        let main = Branch {
            name: "production".into(),
            source: Source::Remote,
        };
        let develop = Branch {
            name: "dev".into(),
            source: Source::Local,
        };
        injector().prepare_branches(&dir, &main, &develop).unwrap();
        assert_eq!(
            rev(&dir, "refs/heads/production"),
            rev(&origin, "refs/heads/production")
        );
        let upstream = injector()
            .git_get(&dir, &["config", "--get", "branch.production.merge"])
            .unwrap();
        assert_eq!(upstream, "refs/heads/production");
        // Creating a branch from dev uses the branch, not the tag
        let main = Branch {
            name: "trunk".into(),
            source: Source::Create("dev".into()),
        };
        injector().prepare_branches(&dir, &main, &develop).unwrap();
        assert_eq!(rev(&dir, "refs/heads/trunk"), rev(&dir, "refs/heads/dev"));
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&origin).unwrap();
    }
}
