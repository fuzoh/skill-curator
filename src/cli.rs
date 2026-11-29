//! Command-line surface: argument parsing and dispatch only.
//!
//! Parsing stays thin; each command delegates to library modules that own the
//! behaviour.

use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

use crate::Error;
use crate::collection::machine::default_machine_config_path;
use crate::collection::{Collection, load_machine_config};
use crate::install::{self, state::default_state_path};
use crate::materialize::{self, Options};
use crate::rewrite::{Agent, Editor, Runner, Staging};
use crate::safety::{HomeDir, Name, PathError};
use crate::source::{Git, SourceCache};
use crate::status;
use crate::update::{self, AgentRewrite, Gate, Selection, Session};

/// Download, adapt, and maintain third-party agent Skills in a user-owned
/// Collection.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(name = "skill-curator", version, arg_required_else_help = true)]
pub struct Cli {
    /// Collection directory holding the Manifest, lock, intents, Skills, and
    /// Fragments.
    #[arg(long, global = true, value_name = "PATH")]
    pub collection: Option<PathBuf>,

    /// Machine-local file that enables, disables, or relocates Destinations on
    /// this machine.
    #[arg(long, global = true, value_name = "PATH")]
    pub machine_config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

/// The v1 commands.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Report Collection drift, Destination drift, and fetched upstream
    /// updates, without writing anything or contacting any Source.
    Status,
    /// Fetch Sources and classify upstream changes without modifying any state.
    Check(SelectArgs),
    /// Move Skills to new Revisions, reviewing agent-assisted changes one Skill
    /// at a time.
    Update(UpdateArgs),
    /// Replay local Adaptation and Composition changes at the pinned Revision,
    /// without fetching.
    Materialize(MaterializeArgs),
    /// Copy accepted Skills and assembled Fragments to the enabled
    /// Destinations.
    Install(InstallArgs),
}

/// Options of `install`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Args)]
pub struct InstallArgs {
    /// Preview additions, updates, removals, and manual edits without
    /// writing anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Overwrite or delete Skills and instruction files that skill-curator
    /// installed and that were edited in a Destination since, and forget
    /// those it can no longer prune safely, leaving them in place. Files
    /// skill-curator did not install are never touched.
    #[arg(long)]
    pub force: bool,
    /// Install from this Collection although skill-curator last installed
    /// from another one on this machine. What only the other Collection
    /// installed is then pruned.
    #[arg(long)]
    pub switch_collection: bool,
}

/// Choices for Skills whose files in `skills/<name>/` were edited by hand.
#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct MaterializeArgs {
    /// Accept the manual edits of Skill SKILL into lock.toml (repeatable).
    #[arg(long, value_name = "SKILL", value_parser = parse_name)]
    pub accept: Vec<Name>,
    /// Discard the manual edits of Skill SKILL and rebuild its deterministic
    /// Adaptation at the pinned Revision (repeatable).
    #[arg(long, value_name = "SKILL", value_parser = parse_name)]
    pub reset: Vec<Name>,
}

/// The Skills `check` and `update` work on; all upstream Skills by default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct SelectArgs {
    /// Only Skills taking content from Source SOURCE (repeatable)
    #[arg(long = "source", value_name = "SOURCE", value_parser = parse_name)]
    pub sources: Vec<Name>,
    /// Only Skill SKILL (repeatable)
    #[arg(long = "skill", value_name = "SKILL", value_parser = parse_name)]
    pub skills: Vec<Name>,
}

impl SelectArgs {
    /// The selection these options make.
    #[must_use]
    pub fn selection(&self) -> Selection {
        Selection {
            sources: self.sources.clone(),
            skills: self.skills.clone(),
        }
    }
}

/// Options of `update`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct UpdateArgs {
    /// Who performs agent-assisted rewrites.
    #[command(flatten)]
    pub agent: AgentArgs,
    /// Fetch and classify like `check`, without changing anything
    #[arg(long)]
    pub dry_run: bool,
    /// Which Skills to update.
    #[command(flatten)]
    pub select: SelectArgs,
}

/// Choice of the agent that performs agent-assisted rewrites. Without a
/// flag, the `agent` setting of machine.toml applies, else `pi`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct AgentArgs {
    /// Agent that performs agent-assisted rewrites, started in each staging
    /// directory [default: the `agent` setting of machine.toml, else pi]
    #[arg(long, value_enum, value_name = "AGENT")]
    pub agent: Option<Agent>,
    /// Perform agent-assisted rewrites yourself: print each staging directory
    /// and wait for confirmation instead of starting an agent (same as
    /// `--agent manual`)
    #[arg(long, conflicts_with = "agent")]
    pub manual: bool,
}

impl AgentArgs {
    /// The agent chosen on the command line, if any.
    #[must_use]
    pub fn choice(&self) -> Option<Agent> {
        if self.manual {
            Some(Agent::Manual)
        } else {
            self.agent
        }
    }
}

fn parse_name(raw: &str) -> Result<Name, PathError> {
    Name::new(raw)
}

impl Command {
    /// Name of the command as typed on the command line.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Check(_) => "check",
            Self::Update(_) => "update",
            Self::Materialize(_) => "materialize",
            Self::Install(_) => "install",
        }
    }
}

/// Executes the parsed command line.
///
/// # Errors
///
/// Returns an [`Error`] when the command fails or leaves Skills, paths, or
/// overview items needing attention.
pub fn run(cli: &Cli) -> Result<(), Error> {
    match &cli.command {
        Command::Status => run_status(cli),
        Command::Materialize(args) => run_materialize(cli, args),
        Command::Install(args) => run_install(cli, *args),
        Command::Check(args) => run_check(cli, args),
        Command::Update(args) if args.dry_run => run_check(cli, &args.select),
        Command::Update(args) => run_update(cli, args),
    }
}

fn run_status(cli: &Cli) -> Result<(), Error> {
    let root = collection_root(cli)?;
    let home = home_dir("locates the Source cache and the Destinations")?;
    let machine_config = machine_config_path(cli, &home)?;
    let install_state = install_state_path(&home)?;
    let collection = Collection::load(&root)?;
    let cache = source_cache(&home);
    let context = status::Context {
        cache: &cache,
        machine_config: &machine_config,
        home: &home,
        install_state: &install_state,
    };
    let report = status::status(&collection, &context);
    print!("{}", report.render());
    match report.pending() {
        0 => Ok(()),
        count => Err(Error::StatusUnresolved { count }),
    }
}

fn run_materialize(cli: &Cli, args: &MaterializeArgs) -> Result<(), Error> {
    let root = collection_root(cli)?;
    let cache = source_cache(&home_dir("locates the Source cache")?);
    let collection = Collection::load(&root)?;
    let options = Options {
        accept: args.accept.clone(),
        reset: args.reset.clone(),
    };
    let report = materialize::materialize(&collection, &cache, &options)?;
    for (name, outcome) in &report.skills {
        println!("{}", outcome.describe(name));
    }
    match report.pending() {
        0 => Ok(()),
        count => Err(Error::Unresolved { count }),
    }
}

fn run_install(cli: &Cli, args: InstallArgs) -> Result<(), Error> {
    let root = collection_root(cli)?;
    let home = home_dir("locates the Destinations")?;
    let machine_config = machine_config_path(cli, &home)?;
    let state = install_state_path(&home)?;
    let collection = Collection::load(&root)?;
    let destinations = collection.destinations(&machine_config, &home)?;
    let options = install::Options {
        dry_run: args.dry_run,
        force: args.force,
        switch_collection: args.switch_collection,
    };
    let report = install::install(&collection, &destinations, &state, options)?;
    for warning in &report.warnings {
        eprintln!("skill-curator: warning: {warning}");
    }
    for item in &report.items {
        if item.outcome != install::Outcome::Unchanged {
            println!("{}", item.describe(report.dry_run));
        }
    }
    println!("{}", report.summary());
    match report.pending() {
        0 => Ok(()),
        count => Err(Error::InstallUnresolved { count }),
    }
}

fn run_check(cli: &Cli, args: &SelectArgs) -> Result<(), Error> {
    let root = collection_root(cli)?;
    let cache = source_cache(&home_dir("locates the Source cache")?);
    let collection = Collection::load(&root)?;
    let plan = update::check(&collection, &cache, &args.selection())?;
    let stdout = io::stdout();
    plan.write_table(&mut stdout.lock())
        .map_err(update::UpdateError::Terminal)?;
    match plan.pending() {
        0 => Ok(()),
        count => Err(Error::Unresolved { count }),
    }
}

fn run_update(cli: &Cli, args: &UpdateArgs) -> Result<(), Error> {
    let root = collection_root(cli)?;
    let home = home_dir("locates the Source cache")?;
    let cache = source_cache(&home);
    let collection = Collection::load(&root)?;
    let machine_config = cli.machine_config.clone().or_else(|| {
        default_machine_config_path(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            Some(home.as_path().as_os_str()),
        )
    });
    let configured = match machine_config {
        Some(path) => load_machine_config(&path)?.agent,
        None => None,
    };
    let runner = Runner::new(Agent::select(args.agent.choice(), configured));
    let staging_root = Staging::default_root(std::env::var_os("XDG_CACHE_HOME").as_deref(), &home);
    let gate = Gate::default();
    gate.exit_on_interrupt()
        .map_err(|err| Error::Interrupt(err.to_string()))?;

    let plan = update::check(&collection, &cache, &args.select.selection())?;
    let mut rewriter = AgentRewrite {
        runner: &runner,
        staging_root: &staging_root,
    };
    let stdin = io::stdin();
    let mut terminal_in = stdin.lock();
    let stdout = io::stdout();
    let mut terminal_out = stdout.lock();
    let mut session = Session {
        rewriter: &mut rewriter,
        editor: Editor::from_env(
            std::env::var_os("VISUAL").as_deref(),
            std::env::var_os("EDITOR").as_deref(),
        ),
        staging_root: &staging_root,
        terminal_in: &mut terminal_in,
        terminal_out: &mut terminal_out,
        gate,
    };
    let report = update::update(&collection, plan, &mut session)?;
    drop(session);
    if !report.skills.is_empty() {
        writeln!(terminal_out).map_err(update::UpdateError::Terminal)?;
    }
    for (name, outcome) in &report.skills {
        writeln!(terminal_out, "{}", outcome.describe(name))
            .map_err(update::UpdateError::Terminal)?;
    }
    if report.stopped {
        return Err(Error::Stopped {
            left: report.not_reached(),
        });
    }
    match report.unresolved() {
        0 => Ok(()),
        count => Err(Error::Unresolved { count }),
    }
}

/// The Collection directory: `--collection`, or the working directory.
fn collection_root(cli: &Cli) -> Result<PathBuf, Error> {
    match &cli.collection {
        Some(root) => Ok(root.clone()),
        None => std::env::current_dir().map_err(|err| Error::Environment {
            message: format!("cannot read the working directory: {err}; pass `--collection`"),
        }),
    }
}

/// `machine.toml`: `--machine-config`, else its XDG location.
fn machine_config_path(cli: &Cli, home: &HomeDir) -> Result<PathBuf, Error> {
    match &cli.machine_config {
        Some(path) => Ok(path.clone()),
        None => default_machine_config_path(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            Some(home.as_path().as_os_str()),
        )
        .ok_or_else(|| Error::Environment {
            message: "cannot locate machine.toml; pass `--machine-config`".to_owned(),
        }),
    }
}

/// The ownership state of `install`, at its XDG location.
fn install_state_path(home: &HomeDir) -> Result<PathBuf, Error> {
    default_state_path(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        Some(home.as_path().as_os_str()),
    )
    .ok_or_else(|| Error::Environment {
        message:
            "cannot locate the install state; set `XDG_STATE_HOME` or `HOME` to an absolute path"
                .to_owned(),
    })
}

/// The home directory from `HOME`, which `purpose` describes.
fn home_dir(purpose: &str) -> Result<HomeDir, Error> {
    std::env::var_os("HOME")
        .ok_or_else(|| Error::Environment {
            message: format!("`HOME` is not set; it {purpose}"),
        })
        .and_then(|home| {
            HomeDir::new(home).map_err(|err| Error::Environment {
                message: format!("`HOME` is not usable: {err}; it {purpose}"),
            })
        })
}

/// The Source cache under `$XDG_CACHE_HOME`, or `~/.cache`.
fn source_cache(home: &HomeDir) -> SourceCache {
    let root = SourceCache::default_root(std::env::var_os("XDG_CACHE_HOME").as_deref(), home);
    SourceCache::new(root, Git::system())
}

/// Process entry point: parses `std::env::args`, runs the command, and maps
/// the outcome to an exit code. Usage errors exit through the argument parser
/// with code `2`.
pub fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("skill-curator: error: {err}");
            err.exit_code()
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn command_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_global_flags_after_the_subcommand() {
        let cli = Cli::try_parse_from([
            "skill-curator",
            "install",
            "--collection",
            "/tmp/collection",
            "--machine-config",
            "/tmp/machine.toml",
        ])
        .unwrap();
        assert_eq!(cli.command, Command::Install(InstallArgs::default()));
        assert_eq!(cli.collection, Some(PathBuf::from("/tmp/collection")));
        assert_eq!(cli.machine_config, Some(PathBuf::from("/tmp/machine.toml")));
    }

    #[test]
    fn subcommand_names_match_the_parser() {
        let parsed = Cli::command()
            .get_subcommands()
            .map(|sub| sub.get_name().to_owned())
            .collect::<Vec<_>>();
        let named = [
            Command::Status,
            Command::Check(SelectArgs::default()),
            Command::Update(UpdateArgs::default()),
            Command::Materialize(MaterializeArgs::default()),
            Command::Install(InstallArgs::default()),
        ]
        .map(|command| command.name().to_owned());
        assert_eq!(parsed, named);
    }

    #[test]
    fn status_takes_no_options_of_its_own() {
        let cli = Cli::try_parse_from(["skill-curator", "status"]).unwrap();
        assert_eq!(cli.command, Command::Status);
        assert!(Cli::try_parse_from(["skill-curator", "status", "--dry-run"]).is_err());
    }

    #[test]
    fn update_chooses_the_agent() {
        let choice = |args: &[&str]| {
            let cli = Cli::try_parse_from(args).unwrap();
            let Command::Update(update) = cli.command else {
                panic!("not update");
            };
            update.agent.choice()
        };
        assert_eq!(choice(&["skill-curator", "update"]), None);
        assert_eq!(
            choice(&["skill-curator", "update", "--agent", "claude"]),
            Some(Agent::Claude)
        );
        assert_eq!(
            choice(&["skill-curator", "update", "--agent", "pi"]),
            Some(Agent::Pi)
        );
        assert_eq!(
            choice(&["skill-curator", "update", "--manual"]),
            Some(Agent::Manual)
        );
        assert_eq!(
            choice(&["skill-curator", "update", "--agent", "manual"]),
            Some(Agent::Manual)
        );
        assert!(Cli::try_parse_from(["skill-curator", "update", "--agent", "codex"]).is_err());
        assert!(
            Cli::try_parse_from(["skill-curator", "update", "--manual", "--agent", "pi"]).is_err()
        );
    }

    #[test]
    fn install_takes_dry_run_and_force() {
        let cli =
            Cli::try_parse_from(["skill-curator", "install", "--dry-run", "--force"]).unwrap();
        assert_eq!(
            cli.command,
            Command::Install(InstallArgs {
                dry_run: true,
                force: true,
                switch_collection: false,
            })
        );
        let cli = Cli::try_parse_from(["skill-curator", "install", "--switch-collection"]).unwrap();
        assert_eq!(
            cli.command,
            Command::Install(InstallArgs {
                switch_collection: true,
                ..InstallArgs::default()
            })
        );
    }

    #[test]
    fn check_and_update_select_sources_and_skills() {
        let name = |raw| Name::new(raw).unwrap();
        let cli = Cli::try_parse_from([
            "skill-curator",
            "check",
            "--source",
            "upstream",
            "--skill",
            "grilling",
            "--source",
            "other",
        ])
        .unwrap();
        let Command::Check(select) = cli.command else {
            panic!("not check");
        };
        assert_eq!(
            select.selection(),
            Selection {
                sources: vec![name("upstream"), name("other")],
                skills: vec![name("grilling")],
            }
        );
        let cli = Cli::try_parse_from([
            "skill-curator",
            "update",
            "--dry-run",
            "--skill",
            "tdd",
            "--manual",
        ])
        .unwrap();
        let Command::Update(update) = cli.command else {
            panic!("not update");
        };
        assert!(update.dry_run);
        assert_eq!(update.agent.choice(), Some(Agent::Manual));
        assert_eq!(update.select.selection().skills, vec![name("tdd")]);
        assert!(Cli::try_parse_from(["skill-curator", "check", "--skill", "a/b"]).is_err());
    }

    #[test]
    fn materialize_takes_repeatable_skill_names() {
        let cli = Cli::try_parse_from([
            "skill-curator",
            "materialize",
            "--accept",
            "grilling",
            "--reset",
            "code-review",
            "--accept",
            "tdd",
        ])
        .unwrap();
        let name = |raw| Name::new(raw).unwrap();
        assert_eq!(
            cli.command,
            Command::Materialize(MaterializeArgs {
                accept: vec![name("grilling"), name("tdd")],
                reset: vec![name("code-review")],
            })
        );
        assert!(Cli::try_parse_from(["skill-curator", "materialize", "--reset", "../x"]).is_err());
    }
}
