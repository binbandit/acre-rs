//! The command-line surface: clap definitions, the per-invocation context, and dispatch to handlers.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::commands;
use crate::error::{AcreError, Result, exit};
use crate::shell::SupportedShell;
use crate::state::paths::validate_state_id;
use crate::ui::errors::render_failure;
use crate::util::canonical_or_absolute;
use crate::workspace::resolve::{Lineage, NewBranchOptions};

#[derive(Debug, Clone)]
pub struct GlobalOptions {
    pub json: bool,
    pub no_color: bool,
    pub plain: bool,
    pub verbose: bool,
}

#[derive(Debug, Clone)]
pub struct ShellBridge {
    pub active: bool,
    pub directive_file: Option<PathBuf>,
    pub session_id: Option<String>,
    pub pid: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct CommandContext {
    pub cwd: PathBuf,
    pub interactive: bool,
    pub global: GlobalOptions,
    pub shell: ShellBridge,
}

const AFTER_HELP: &str = "\
Daily use:
  acre                  choose existing work
  acre <target>         open an existing worktree, branch, remote branch, or PR
  acre new <branch>     create a branch in a warm workspace
  acre -                return to the previous exact location
  acre done             finish with the current workspace
  acre clean            preview cleanup of merged work
  acre land [part]      merge a finished part into its feature
  acre <target> -- CMD  run a command in an existing target

Acre never runs repository setup scripts automatically and never recycles dirty or unverified work.";

#[derive(Debug, Parser)]
#[command(
    name = "acre",
    version = crate::VERSION,
    about = "Warm, reusable Git workspaces. Every branch, already ready.",
    after_help = AFTER_HELP,
)]
struct Cli {
    // Like git -C: run as if started from PATH, for tools that can't cd.
    #[arg(short = 'C', long, global = true, value_name = "PATH")]
    directory: Option<PathBuf>,

    #[arg(long, global = true)]
    json: bool,

    #[arg(long, global = true)]
    no_color: bool,

    #[arg(long, global = true)]
    plain: bool,

    #[arg(long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Option<Command>,

    // clap already reads a lone `-` as a value, so `acre -` needs no hyphen allowance, and a
    // mistyped flag like `--jsn` stays a usage error instead of becoming a target lookup.
    #[arg(value_name = "TARGET")]
    target: Option<String>,

    // Everything after `--` belongs to the user's command, flags included.
    #[arg(last = true, value_name = "COMMAND")]
    program: Vec<OsString>,
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(about = "Create a branch and open it in a warm workspace")]
    New(NewArgs),

    #[command(about = "Finish with a workspace and return Acre-owned infrastructure to the warm pool")]
    Done(DoneArgs),

    #[command(about = "Preview cleanup of merged workspaces and local branches")]
    Clean(CleanArgs),

    #[command(about = "Merge a finished part into its feature and return the part's workspace")]
    Land(LandArgs),

    #[command(about = "Install shell integration and create the user configuration")]
    Setup(SetupArgs),

    #[command(hide = true)]
    Acquire(AcquireArgs),

    #[command(hide = true)]
    Release(ReleaseArgs),

    #[command(about = "Inspect and maintain Acre's local workspace runtime")]
    System(SystemArgs),

    #[command(about = "View and edit Acre configuration")]
    Config(ConfigArgs),

    #[command(hide = true)]
    Shell(ShellArgs),

    #[command(hide = true)]
    Completion(CompletionArgs),

    // Double underscore: called by the generated shell functions, never typed by a person.
    #[command(name = "__session-id", hide = true)]
    SessionId,

    #[command(name = "__resume", hide = true)]
    Resume { token: String },

    #[command(name = "__replenish", hide = true)]
    Replenish { common_dir: PathBuf },

    #[command(name = "__purge", hide = true)]
    Purge { common_dir: PathBuf },

    #[command(name = "__complete", hide = true)]
    Complete { token: Option<String> },
}

#[derive(Debug, Args)]
struct NewArgs {
    branch: String,
    #[command(flatten)]
    base: NewBranchArgs,
    #[arg(long)]
    stay: bool,
}

// Shared by `new` and `acquire --new`.
#[derive(Debug, Args)]
struct NewBranchArgs {
    #[arg(long, value_name = "REF")]
    from: Option<String>,
    #[arg(long)]
    fresh: bool,
    /// Make this a feature: a long-lived branch that parts start from and land back into.
    #[arg(long, conflicts_with = "part_of")]
    feature: bool,
    /// Start a part of FEATURE from its tip; `acre land` merges it back.
    #[arg(long, value_name = "FEATURE", conflicts_with_all = ["from", "fresh"])]
    part_of: Option<String>,
}

impl NewBranchArgs {
    fn options(self) -> NewBranchOptions {
        let lineage = match self.part_of {
            Some(feature) => Some(Lineage::PartOf(feature)),
            None => self.feature.then_some(Lineage::Feature),
        };
        NewBranchOptions {
            from: self.from,
            fresh: self.fresh,
            lineage,
        }
    }
}

#[derive(Debug, Args)]
struct LandArgs {
    /// The part to land; defaults to the current workspace's branch.
    part: Option<String>,
}

#[derive(Debug, Args)]
struct DoneArgs {
    target: Option<String>,
}

#[derive(Debug, Args)]
struct CleanArgs {
    /// Branch to check for merged commits (defaults to the remote default branch, then local).
    #[arg(long, value_name = "BRANCH")]
    base: Option<String>,
    /// Apply cleanup. Without this flag, only show a preview.
    #[arg(short = 'y', long, conflicts_with = "dry_run")]
    yes: bool,
    /// Preview cleanup without changing workspaces or refs (the default).
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct SetupArgs {
    #[arg(long, value_enum)]
    shell: Option<SupportedShell>,
    #[arg(short = 'y', long)]
    yes: bool,
}

#[derive(Debug, Args)]
struct AcquireArgs {
    target: String,
    #[arg(long)]
    holder: String,
    #[arg(long)]
    pid: Option<u32>,
    #[arg(long)]
    new: bool,
    #[command(flatten)]
    base: NewBranchArgs,
}

#[derive(Debug, Args)]
struct ReleaseArgs {
    #[arg(long = "lease-id")]
    lease_id: String,
    #[arg(long)]
    keep_active: bool,
}

#[derive(Debug, Args)]
struct SystemArgs {
    #[command(subcommand)]
    command: SystemCommand,
}

#[derive(Debug, Subcommand)]
enum SystemCommand {
    Warm {
        #[arg(long)]
        slots: Option<usize>,
    },
    Inspect,
    Doctor,
    Repair,
    Gc,
}

#[derive(Debug, Args)]
struct ConfigArgs {
    #[command(subcommand)]
    command: Option<ConfigCommand>,
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    Show,
    Path,
    Init {
        #[arg(long)]
        force: bool,
    },
    Set {
        key: String,
        value: String,
    },
    Edit,
    RepoInit {
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Args)]
struct ShellArgs {
    #[command(subcommand)]
    command: ShellCommand,
}

#[derive(Debug, Subcommand)]
enum ShellCommand {
    Init { shell: SupportedShell },
}

#[derive(Debug, Args)]
struct CompletionArgs {
    #[arg(value_enum)]
    shell: SupportedShell,
}

pub fn run() -> i32 {
    let arguments: Vec<_> = std::env::args_os().collect();
    let json = arguments
        .iter()
        .take_while(|value| value.as_os_str() != "--")
        .any(|value| value == "--json");
    let cli = match Cli::try_parse_from(&arguments) {
        Ok(cli) => cli,
        Err(error) => {
            let code = error.exit_code();
            if json {
                let value = if code == 0 {
                    serde_json::json!({"ok": true, "output": error.to_string()})
                } else {
                    serde_json::json!({"ok": false, "error": {"code": "ACRE_INVALID_ARGUMENT", "message": error.to_string(), "details": {}}})
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value).expect("JSON error response")
                );
            } else {
                let _ = error.print();
            }
            return code;
        }
    };
    // clap can't express "positional or subcommand, not both" without breaking `--json new`, so check here.
    if cli.target.is_some() && cli.command.is_some() {
        let context = create_context(
            &cli,
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        );
        return render_failure(
            &context,
            &AcreError::new(
                "ACRE_INVALID_ARGUMENT",
                "a target cannot be combined with a subcommand",
                exit::USAGE,
            ),
        );
    }
    let cwd = match &cli.directory {
        Some(directory) => canonical_or_absolute(directory),
        None => match std::env::current_dir() {
            Ok(cwd) => cwd,
            Err(error) => {
                // A context is still needed to render the error in the user's chosen format.
                let context = create_context(&cli, PathBuf::from("."));
                let error = AcreError::io("could not read current directory", error);
                return render_failure(&context, &error);
            }
        },
    };
    let context = create_context(&cli, cwd);
    match dispatch(&context, cli) {
        Ok(code) => code,
        Err(error) => render_failure(&context, &error),
    }
}

fn dispatch(context: &CommandContext, cli: Cli) -> Result<i32> {
    if let Some(id) = &context.shell.session_id {
        validate_state_id(id)?;
    }
    match cli.command {
        None => commands::open::run(context, cli.target.as_deref(), &cli.program),
        Some(Command::New(args)) => {
            commands::new::run(context, &args.branch, &args.base.options(), args.stay)
        }
        Some(Command::Done(args)) => commands::done::run(context, args.target.as_deref()),
        Some(Command::Clean(args)) => commands::clean::run(context, args.base.as_deref(), args.yes),
        Some(Command::Land(args)) => commands::land::run(context, args.part.as_deref()),
        Some(Command::Setup(args)) => commands::setup::run(context, args.shell, args.yes),
        Some(Command::Acquire(args)) => {
            if !args.new && (args.base.feature || args.base.part_of.is_some()) {
                return Err(AcreError::new(
                    "ACRE_INVALID_ARGUMENT",
                    "--feature and --part-of create a branch, so they need --new.",
                    exit::USAGE,
                ));
            }
            let new = args.new.then(|| args.base.options());
            commands::machine::acquire(context, &args.target, &args.holder, args.pid, new.as_ref())
        }
        Some(Command::Release(args)) => commands::machine::release(context, &args.lease_id, args.keep_active),
        Some(Command::System(args)) => match args.command {
            SystemCommand::Warm { slots } => commands::system::warm(context, slots),
            SystemCommand::Inspect => commands::system::inspect(context),
            SystemCommand::Doctor => commands::system::doctor(context),
            SystemCommand::Repair => commands::system::repair(context),
            SystemCommand::Gc => commands::system::gc(context),
        },
        Some(Command::Config(args)) => match args.command.unwrap_or(ConfigCommand::Show) {
            ConfigCommand::Show => commands::config::show(context),
            ConfigCommand::Path => commands::config::path(context),
            ConfigCommand::Init { force } => commands::config::init(context, force),
            ConfigCommand::Set { key, value } => commands::config::set(context, &key, &value),
            ConfigCommand::Edit => commands::config::edit(context),
            ConfigCommand::RepoInit { force } => commands::config::repo_init(context, force),
        },
        Some(Command::Shell(args)) => match args.command {
            ShellCommand::Init { shell } => commands::shell::init(context, shell),
        },
        Some(Command::Completion(args)) => commands::shell::completion(context, args.shell),
        Some(Command::SessionId) => commands::internal::session_id(context),
        Some(Command::Resume { token }) => commands::done::resume(context, &token),
        Some(Command::Replenish { common_dir }) => commands::internal::replenish(context, &common_dir),
        Some(Command::Purge { common_dir }) => commands::internal::purge(context, &common_dir),
        Some(Command::Complete { token }) => {
            commands::internal::complete(context, token.as_deref().unwrap_or(""))
        }
    }
}

fn create_context(cli: &Cli, cwd: PathBuf) -> CommandContext {
    let session_id = std::env::var("ACRE_SHELL_SESSION_ID")
        .ok()
        // The wrapper exports an empty id when the session-id call failed; treat that as no session.
        .filter(|value| !value.is_empty());
    let directive_file = std::env::var_os("ACRE_DIRECTIVE_FILE").map(PathBuf::from);
    // The wrapper's own pid, so the shell standing in a workspace isn't counted as a foreign process.
    let pid = std::env::var("ACRE_SHELL_PID")
        .ok()
        .and_then(|value| value.parse().ok());
    CommandContext {
        cwd,
        // JSON callers are never prompted, even from a terminal.
        interactive: !cli.json
            && std::io::IsTerminal::is_terminal(&std::io::stdin())
            && std::io::IsTerminal::is_terminal(&std::io::stdout()),
        global: GlobalOptions {
            json: cli.json,
            no_color: cli.no_color,
            plain: cli.plain,
            verbose: cli.verbose,
        },
        shell: ShellBridge {
            // Both come from the wrapper function; either alone means we were called some other way.
            active: session_id.is_some() && directive_file.is_some(),
            directive_file,
            session_id,
            pid,
        },
    }
}
