//! Choice of the main and develop branches when git flow is initialized
//!
//! The main branch is the first branch of gitflow.branch.master, master, main, production that exists,
//! the develop branch is the first branch of gitflow.branch.develop, dev, develop that exists.
//! The local branches are looked at first, then the ones of origin. A missing branch is created from the other one,
//! named after the git config (gitflow.branch.master or gitflow.branch.develop), else main or develop.
//! When the local branches do not tell which branch is which, a lone branch is the main branch,
//! with more branches the user is asked.

use crate::inject::Failure;
use crate::output::verbose;

/// The well-known main branches, by order of preference, after gitflow.branch.master
pub const MAIN_BRANCHES: [&str; 3] = ["master", "main", "production"];
/// The well-known develop branches, by order of preference, after gitflow.branch.develop
pub const DEVELOP_BRANCHES: [&str; 2] = ["dev", "develop"];
/// The main branch to create when gitflow.branch.master is not set
pub const DEFAULT_MAIN_BRANCH: &str = "main";
/// The develop branch to create when gitflow.branch.develop is not set
pub const DEFAULT_DEVELOP_BRANCH: &str = "develop";

/// Where a chosen branch comes from
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The branch exists locally
    Local,
    /// The branch only exists on origin, a local branch tracking it is created
    Remote,
    /// The branch is created from the given branch
    Create(String),
    /// The repository has no branch at all, git flow creates the branch
    GitFlow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    pub name: String,
    pub source: Source,
}

impl Branch {
    fn new(name: &str, source: Source) -> Branch {
        Branch {
            name: name.to_string(),
            source,
        }
    }
}

/// What is known about the repository
pub struct Repository<'a> {
    /// The local branches
    pub local: &'a [String],
    /// The branches of origin (without the origin/ prefix)
    pub remote: &'a [String],
    /// gitflow.branch.master, empty when not set
    pub configured_main: &'a str,
    /// gitflow.branch.develop, empty when not set
    pub configured_develop: &'a str,
}

/// The branches given on the command line
#[derive(Default)]
pub struct Request<'a> {
    pub main: Option<&'a str>,
    pub develop: Option<&'a str>,
}

/// The answer of the user: the main branch, and the develop branch (None to create it)
pub type Answer = (String, Option<String>);

/// Chooses the main and develop branches, explaining each decision in verbose mode
/// ask is called with the local branches when they do not tell which branch is which,
/// and with the develop branch to create if the user does not choose one (None when the develop branch was requested)
pub fn choose(
    repo: &Repository,
    request: &Request,
    ask: impl FnOnce(&[String], Option<&str>) -> Result<Answer, Failure>,
) -> Result<(Branch, Branch), Failure> {
    let main_names = candidates(repo.configured_main, &MAIN_BRANCHES);
    let develop_names = candidates(repo.configured_develop, &DEVELOP_BRANCHES);
    let main_default = or_default(repo.configured_main, DEFAULT_MAIN_BRANCH);
    let develop_default = or_default(repo.configured_develop, DEFAULT_DEVELOP_BRANCH);
    let is_local = |name: &str| repo.local.iter().any(|branch| branch == name);
    let is_remote = |name: &str| repo.remote.iter().any(|branch| branch == name);
    let explain = |kind: &str, branch: &Branch, why: &str| {
        let name = &branch.name;
        let configured = match kind {
            "Main" if name == repo.configured_main => " (gitflow.branch.master)",
            "Develop" if name == repo.configured_develop => " (gitflow.branch.develop)",
            "Main" if repo.configured_main.is_empty() && name == DEFAULT_MAIN_BRANCH => {
                " (the default, gitflow.branch.master is not set)"
            }
            "Develop" if repo.configured_develop.is_empty() && name == DEFAULT_DEVELOP_BRANCH => {
                " (the default, gitflow.branch.develop is not set)"
            }
            _ => "",
        };
        verbose!("{kind} branch: \"{name}\"{configured}, {why}");
    };

    if let (Some(main), Some(develop)) = (request.main, request.develop)
        && main == develop
    {
        return Err(identical(main));
    }

    // A repository without any branch (e.g.: git init, then git fetch): take the branches of origin,
    // otherwise git flow creates them, as there is nothing to create them from
    // The develop branch given on the command line cannot be the main branch
    let requested_develop = request.develop.unwrap_or("");

    if repo.local.is_empty() {
        // Without a main branch on origin, the main branch is created from the develop branch of origin once checked out,
        // otherwise git flow creates it (git flow AVH refuses a repository with commits but without its main branch)
        let develop_on_origin = match request.develop {
            Some(name) => is_remote(name).then_some(name),
            None => find(
                &develop_names,
                repo.remote,
                request.main.unwrap_or(&main_default),
            ),
        };
        let missing_main = |name: &str, why: &str| {
            let main = match develop_on_origin {
                Some(develop) => Branch::new(name, Source::Create(develop.to_string())),
                None => Branch::new(name, Source::GitFlow),
            };
            let how = match develop_on_origin {
                Some(develop) => {
                    format!("it will be created from {develop}, checked out from origin")
                }
                None => "git flow will create it".to_string(),
            };
            explain(
                "Main",
                &main,
                &format!("{why}{how}, as the repository has no branch yet"),
            );
            main
        };
        let main = match request.main {
            Some(name) if is_remote(name) => {
                let main = Branch::new(name, Source::Remote);
                explain(
                    "Main",
                    &main,
                    "from the command line, found on origin, it will be checked out",
                );
                main
            }
            Some(name) => missing_main(name, "from the command line, "),
            None => match find(&main_names, repo.remote, requested_develop) {
                Some(name) => {
                    let main = Branch::new(name, Source::Remote);
                    explain(
                        "Main",
                        &main,
                        "found on origin, it will be checked out as the repository has no branch yet",
                    );
                    main
                }
                None => missing_main(
                    &main_default,
                    &format!("none of {} is on origin, ", main_names.join(", ")),
                ),
            },
        };
        let missing = |name: &str| match main.source {
            Source::Remote => Branch::new(name, Source::Create(main.name.clone())),
            _ => Branch::new(name, Source::GitFlow),
        };
        let develop = match request.develop {
            Some(name) if is_remote(name) => {
                let develop = Branch::new(name, Source::Remote);
                explain(
                    "Develop",
                    &develop,
                    "from the command line, found on origin, a local branch will track it",
                );
                develop
            }
            Some(name) => {
                let develop = missing(name);
                explain(
                    "Develop",
                    &develop,
                    &format!(
                        "from the command line, it will be created from {}",
                        main.name
                    ),
                );
                develop
            }
            None => match find(&develop_names, repo.remote, &main.name) {
                Some(name) => {
                    let develop = Branch::new(name, Source::Remote);
                    explain(
                        "Develop",
                        &develop,
                        "found on origin, a local branch will track it",
                    );
                    develop
                }
                None => {
                    let develop = missing(&develop_default);
                    explain(
                        "Develop",
                        &develop,
                        &format!(
                            "it will be created from {}, as none of {} is on origin",
                            main.name,
                            develop_names.join(", ")
                        ),
                    );
                    develop
                }
            },
        };
        if main.name == develop.name {
            return Err(identical(&main.name));
        }
        return Ok((main, develop));
    }

    // The branches given on the command line, or found locally
    let mut main = match request.main {
        Some(name) if is_local(name) => {
            let main = Branch::new(name, Source::Local);
            explain("Main", &main, "from the command line, found locally");
            Some(main)
        }
        Some(name) if is_remote(name) => {
            let main = Branch::new(name, Source::Remote);
            explain(
                "Main",
                &main,
                "from the command line, found on origin only, a local branch will track it",
            );
            Some(main)
        }
        // A typo would create a new production branch
        Some(name) => {
            return Err(Failure::Fatal(format!(
                "The main branch \"{name}\" exists neither locally nor on origin, create it first"
            )));
        }
        None => find(&main_names, repo.local, requested_develop).map(|name| {
            let main = Branch::new(name, Source::Local);
            explain("Main", &main, "found locally");
            main
        }),
    };
    let mut develop = match request.develop {
        Some(name) if is_local(name) => {
            let develop = Branch::new(name, Source::Local);
            explain("Develop", &develop, "from the command line, found locally");
            Some(develop)
        }
        Some(name) if is_remote(name) => {
            let develop = Branch::new(name, Source::Remote);
            explain(
                "Develop",
                &develop,
                "from the command line, found on origin only, a local branch will track it",
            );
            Some(develop)
        }
        // Created from the main branch below
        Some(_) => None,
        None => {
            let excluded = main.as_ref().map_or("", |main| main.name.as_str());
            find(&develop_names, repo.local, excluded).map(|name| {
                let develop = Branch::new(name, Source::Local);
                explain("Develop", &develop, "found locally");
                develop
            })
        }
    };

    // The local branches do not tell which branch is which
    if main.is_none() && develop.is_none() {
        if let [lone] = repo.local {
            let lone = Branch::new(lone, Source::Local);
            explain(
                "Main",
                &lone,
                &format!(
                    "the only local branch, none of {} or {} exists locally",
                    main_names.join(", "),
                    develop_names.join(", ")
                ),
            );
            main = Some(lone);
        } else {
            verbose!(
                "None of {} or {} exists locally, asking which branches to use",
                main_names.join(", "),
                develop_names.join(", ")
            );
            let create = request
                .develop
                .is_none()
                .then_some(develop_default.as_str());
            let (main_name, develop_name) = ask(repo.local, create)?;
            let chosen = Branch::new(&main_name, Source::Local);
            explain("Main", &chosen, "chosen by you");
            main = Some(chosen);
            if request.develop.is_none() {
                let chosen = match develop_name {
                    Some(name) => Branch::new(&name, Source::Local),
                    // Even when origin has a develop branch: the user chose to create one
                    None => Branch::new(&develop_default, Source::Create(main_name.clone())),
                };
                let why = match &chosen.source {
                    Source::Create(from) => {
                        format!("chosen by you, it will be created from {from}")
                    }
                    _ => "chosen by you".to_string(),
                };
                explain("Develop", &chosen, &why);
                develop = Some(chosen);
            }
        }
    }

    // A missing main branch: from origin, else created from the develop branch
    let main = match main {
        Some(main) => main,
        None => {
            let from = develop
                .as_ref()
                .map(|develop| develop.name.clone())
                .unwrap_or_default();
            match find(&main_names, repo.remote, &from) {
                Some(name) => {
                    let main = Branch::new(name, Source::Remote);
                    explain(
                        "Main",
                        &main,
                        "found on origin only, a local branch will track it",
                    );
                    main
                }
                None => {
                    let main = Branch::new(&main_default, Source::Create(from.clone()));
                    explain(
                        "Main",
                        &main,
                        &format!(
                            "it will be created from {from}, as none of {} exists locally or on origin",
                            main_names.join(", ")
                        ),
                    );
                    main
                }
            }
        }
    };

    // A missing develop branch: from origin, else created from the main branch
    let develop = match develop {
        Some(develop) => develop,
        None => match request.develop {
            Some(name) => {
                let develop = Branch::new(name, Source::Create(main.name.clone()));
                explain(
                    "Develop",
                    &develop,
                    &format!(
                        "from the command line, it will be created from {}",
                        main.name
                    ),
                );
                develop
            }
            None => match find(&develop_names, repo.remote, &main.name) {
                Some(name) => {
                    let develop = Branch::new(name, Source::Remote);
                    explain(
                        "Develop",
                        &develop,
                        "found on origin only, a local branch will track it",
                    );
                    develop
                }
                None => {
                    let develop = Branch::new(&develop_default, Source::Create(main.name.clone()));
                    explain(
                        "Develop",
                        &develop,
                        &format!(
                            "it will be created from {}, as none of {} exists locally or on origin",
                            main.name,
                            develop_names.join(", ")
                        ),
                    );
                    develop
                }
            },
        },
    };

    // git flow needs two different branches (git flow AVH refuses them, git-flow-next would mix them up)
    if main.name == develop.name {
        return Err(identical(&main.name));
    }
    Ok((main, develop))
}

/// The configured branch (if set) followed by the well-known ones, without duplicates
fn candidates(configured: &str, known: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for name in std::iter::once(configured).chain(known.iter().copied()) {
        if !name.is_empty() && !names.iter().any(|known| known == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// The first candidate among the branches, except the excluded one
fn find<'a>(candidates: &'a [String], branches: &[String], excluded: &str) -> Option<&'a str> {
    candidates
        .iter()
        .find(|name| *name != excluded && branches.contains(name))
        .map(String::as_str)
}

fn or_default(configured: &str, default: &str) -> String {
    if configured.is_empty() {
        default.to_string()
    } else {
        configured.to_string()
    }
}

fn identical(name: &str) -> Failure {
    Failure::Fatal(format!(
        "The main and develop branches are both \"{name}\", choose another one with --main or --develop, or fix gitflow.branch.master and gitflow.branch.develop in your git config"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(branches: &[&str]) -> Vec<String> {
        branches.iter().map(|branch| branch.to_string()).collect()
    }

    /// Chooses the branches with my settings (master and dev), the user is never asked
    fn configured(local: &[&str], remote: &[&str]) -> Result<(Branch, Branch), Failure> {
        choose_with("master", "dev", local, remote, &Request::default())
    }

    /// Chooses the branches without settings, the user is never asked
    fn unconfigured(local: &[&str], remote: &[&str]) -> Result<(Branch, Branch), Failure> {
        choose_with("", "", local, remote, &Request::default())
    }

    fn choose_with(
        main: &str,
        develop: &str,
        local: &[&str],
        remote: &[&str],
        request: &Request,
    ) -> Result<(Branch, Branch), Failure> {
        let (local, remote) = (names(local), names(remote));
        let repo = Repository {
            local: &local,
            remote: &remote,
            configured_main: main,
            configured_develop: develop,
        };
        choose(&repo, request, |_, _| {
            panic!("the user should not be asked")
        })
    }

    fn branch(name: &str, source: Source) -> Branch {
        Branch::new(name, source)
    }

    fn create(name: &str, from: &str) -> Branch {
        Branch::new(name, Source::Create(from.into()))
    }

    // no git config settings, no origin, one branch

    #[test]
    fn unconfigured_lone_main_creates_develop() {
        let branches = unconfigured(&["production"], &[]).unwrap();
        assert_eq!(
            branches,
            (
                branch("production", Source::Local),
                create("develop", "production")
            )
        );
    }

    #[test]
    fn unconfigured_lone_branch_is_the_main_branch() {
        let branches = unconfigured(&["foo"], &[]).unwrap();
        assert_eq!(
            branches,
            (branch("foo", Source::Local), create("develop", "foo"))
        );
    }

    #[test]
    fn unconfigured_lone_develop_creates_main() {
        let branches = unconfigured(&["dev"], &[]).unwrap();
        assert_eq!(
            branches,
            (create("main", "dev"), branch("dev", Source::Local))
        );
    }

    // no git config settings, origin is configured, one branch

    #[test]
    fn unconfigured_lone_main_tracks_develop_from_origin() {
        let branches = unconfigured(&["production"], &["production", "develop"]).unwrap();
        assert_eq!(
            branches,
            (
                branch("production", Source::Local),
                branch("develop", Source::Remote)
            )
        );
    }

    #[test]
    fn unconfigured_lone_main_creates_develop_missing_on_origin() {
        let branches = unconfigured(&["main"], &["main", "feature/x"]).unwrap();
        assert_eq!(
            branches,
            (branch("main", Source::Local), create("develop", "main"))
        );
    }

    #[test]
    fn unconfigured_lone_develop_tracks_main_from_origin() {
        let branches = unconfigured(&["develop"], &["develop", "production"]).unwrap();
        assert_eq!(
            branches,
            (
                branch("production", Source::Remote),
                branch("develop", Source::Local)
            )
        );
    }

    #[test]
    fn unconfigured_lone_develop_creates_main_missing_on_origin() {
        let branches = unconfigured(&["develop"], &["develop"]).unwrap();
        assert_eq!(
            branches,
            (create("main", "develop"), branch("develop", Source::Local))
        );
    }

    // no git config settings, 2 branches (or more)

    #[test]
    fn unconfigured_main_and_develop_are_used() {
        let branches = unconfigured(&["develop", "production"], &[]).unwrap();
        assert_eq!(
            branches,
            (
                branch("production", Source::Local),
                branch("develop", Source::Local)
            )
        );
    }

    #[test]
    fn follows_the_order_of_preference() {
        let branches =
            unconfigured(&["develop", "dev", "main", "master", "production"], &[]).unwrap();
        assert_eq!(
            branches,
            (
                branch("master", Source::Local),
                branch("dev", Source::Local)
            )
        );
    }

    #[test]
    fn main_and_a_feature_branch_is_like_a_lone_main() {
        let branches = unconfigured(&["feature/x", "main"], &["develop"]).unwrap();
        assert_eq!(
            branches,
            (
                branch("main", Source::Local),
                branch("develop", Source::Remote)
            )
        );
    }

    #[test]
    fn asks_when_the_branches_cannot_be_told_apart() {
        let (local, remote) = (names(&["bar", "foo"]), names(&[]));
        let repo = Repository {
            local: &local,
            remote: &remote,
            configured_main: "",
            configured_develop: "",
        };
        let ask = |branches: &[String], create: Option<&str>| {
            assert_eq!(branches, ["bar", "foo"]);
            assert_eq!(create, Some("develop"));
            Ok(("foo".to_string(), Some("bar".to_string())))
        };
        let branches = choose(&repo, &Request::default(), ask).unwrap();
        assert_eq!(
            branches,
            (branch("foo", Source::Local), branch("bar", Source::Local))
        );
    }

    #[test]
    fn asks_and_creates_develop() {
        let (local, remote) = (names(&["bar", "foo"]), names(&[]));
        let repo = Repository {
            local: &local,
            remote: &remote,
            configured_main: "master",
            configured_develop: "dev",
        };
        let ask = |_: &[String], create: Option<&str>| {
            assert_eq!(create, Some("dev"));
            Ok(("bar".to_string(), None))
        };
        let branches = choose(&repo, &Request::default(), ask).unwrap();
        assert_eq!(
            branches,
            (branch("bar", Source::Local), create("dev", "bar"))
        );
    }

    #[test]
    fn giving_up_stops() {
        let (local, remote) = (names(&["bar", "foo"]), names(&[]));
        let repo = Repository {
            local: &local,
            remote: &remote,
            configured_main: "",
            configured_develop: "",
        };
        let ask = |_: &[String], _: Option<&str>| Err(Failure::Fatal("gave up".into()));
        assert!(matches!(
            choose(&repo, &Request::default(), ask),
            Err(Failure::Fatal(_))
        ));
    }

    // git config settings, no origin, one branch

    #[test]
    fn configured_lone_main_creates_the_configured_develop() {
        let branches = configured(&["production"], &[]).unwrap();
        assert_eq!(
            branches,
            (
                branch("production", Source::Local),
                create("dev", "production")
            )
        );
    }

    #[test]
    fn configured_lone_develop_creates_the_configured_main() {
        let branches = configured(&["develop"], &[]).unwrap();
        assert_eq!(
            branches,
            (
                create("master", "develop"),
                branch("develop", Source::Local)
            )
        );
    }

    // git config settings, origin is configured, one branch

    #[test]
    fn configured_lone_main_tracks_develop_from_origin() {
        let branches = configured(&["production"], &["production", "develop"]).unwrap();
        assert_eq!(
            branches,
            (
                branch("production", Source::Local),
                branch("develop", Source::Remote)
            )
        );
    }

    #[test]
    fn configured_lone_main_creates_the_configured_develop_missing_on_origin() {
        let branches = configured(&["production"], &["production"]).unwrap();
        assert_eq!(
            branches,
            (
                branch("production", Source::Local),
                create("dev", "production")
            )
        );
    }

    #[test]
    fn configured_lone_develop_tracks_main_from_origin() {
        let branches = configured(&["dev"], &["dev", "main"]).unwrap();
        assert_eq!(
            branches,
            (branch("main", Source::Remote), branch("dev", Source::Local))
        );
    }

    #[test]
    fn configured_lone_develop_creates_the_configured_main_missing_on_origin() {
        let branches = configured(&["dev"], &["dev"]).unwrap();
        assert_eq!(
            branches,
            (create("master", "dev"), branch("dev", Source::Local))
        );
    }

    // git config settings, origin is configured, 2 branches (or more)

    #[test]
    fn configured_branches_come_first() {
        let branches = choose_with(
            "trunk",
            "next",
            &["dev", "master", "next", "trunk"],
            &[],
            &Request::default(),
        )
        .unwrap();
        assert_eq!(
            branches,
            (
                branch("trunk", Source::Local),
                branch("next", Source::Local)
            )
        );
    }

    #[test]
    fn configured_main_and_develop_are_used() {
        let branches = configured(&["dev", "master"], &["dev", "master"]).unwrap();
        assert_eq!(
            branches,
            (
                branch("master", Source::Local),
                branch("dev", Source::Local)
            )
        );
    }

    // repositories without branches

    #[test]
    fn empty_repository_takes_the_branches_of_origin() {
        let branches = configured(&[], &["main", "develop"]).unwrap();
        assert_eq!(
            branches,
            (
                branch("main", Source::Remote),
                branch("develop", Source::Remote)
            )
        );
    }

    #[test]
    fn empty_repository_lets_git_flow_create_the_branches() {
        let branches = configured(&[], &[]).unwrap();
        assert_eq!(
            branches,
            (
                branch("master", Source::GitFlow),
                branch("dev", Source::GitFlow)
            )
        );
    }

    // command line

    #[test]
    fn command_line_branches_win() {
        let request = Request {
            main: Some("production"),
            develop: Some("next"),
        };
        let branches = choose_with(
            "master",
            "dev",
            &["dev", "master", "production"],
            &[],
            &request,
        )
        .unwrap();
        assert_eq!(
            branches,
            (
                branch("production", Source::Local),
                create("next", "production")
            )
        );
    }

    #[test]
    fn refuses_a_missing_requested_main() {
        let request = Request {
            main: Some("prodution"),
            develop: None,
        };
        let result = choose_with("master", "dev", &["production"], &[], &request);
        assert!(matches!(result, Err(Failure::Fatal(_))));
    }

    #[test]
    fn refuses_identical_branches() {
        assert!(
            choose_with(
                "master",
                "production",
                &["production"],
                &[],
                &Request::default()
            )
            .is_err()
        );
        let request = Request {
            main: Some("production"),
            develop: Some("production"),
        };
        assert!(choose_with("", "", &["production"], &[], &request).is_err());
    }

    // Review of 680f275

    #[test]
    fn the_requested_develop_branch_is_not_the_main_branch() {
        let request = Request {
            main: None,
            develop: Some("master"),
        };
        let branches = choose_with("", "", &["master", "production"], &[], &request).unwrap();
        assert_eq!(
            branches,
            (
                branch("production", Source::Local),
                branch("master", Source::Local)
            )
        );
        let branches = choose_with("", "", &[], &["master", "production"], &request).unwrap();
        assert_eq!(
            branches,
            (
                branch("production", Source::Remote),
                branch("master", Source::Remote)
            )
        );
    }

    #[test]
    fn empty_repository_creates_main_from_the_develop_branch_of_origin() {
        let branches = configured(&[], &["develop"]).unwrap();
        assert_eq!(
            branches,
            (
                create("master", "develop"),
                branch("develop", Source::Remote)
            )
        );
        let request = Request {
            main: Some("trunk"),
            develop: None,
        };
        let branches = choose_with("", "", &[], &["dev"], &request).unwrap();
        assert_eq!(
            branches,
            (create("trunk", "dev"), branch("dev", Source::Remote))
        );
    }

    #[test]
    fn creating_develop_when_asked_ignores_origin() {
        let (local, remote) = (names(&["bar", "foo"]), names(&["develop"]));
        let repo = Repository {
            local: &local,
            remote: &remote,
            configured_main: "master",
            configured_develop: "dev",
        };
        let ask = |_: &[String], _: Option<&str>| Ok(("foo".to_string(), None));
        let branches = choose(&repo, &Request::default(), ask).unwrap();
        assert_eq!(
            branches,
            (branch("foo", Source::Local), create("dev", "foo"))
        );
    }
}
