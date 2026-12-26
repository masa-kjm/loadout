use std::ffi::OsString;

use clap::{
    Args, ColorChoice, Parser, Subcommand,
    error::{Error, ErrorKind},
};

#[derive(Debug, PartialEq)]
pub(super) enum Command {
    Init {
        dry_run: bool,
    },
    Validate {
        config: Option<OsString>,
        root: Option<String>,
    },
    Plan {
        config: Option<OsString>,
        root: Option<String>,
        allow_observe: bool,
        verbose: bool,
        format: OutputFormat,
    },
    Apply {
        config: Option<OsString>,
        root: Option<String>,
        yes: bool,
        dry_run: bool,
        allow_observe: bool,
        show_task_output: bool,
        verbose: bool,
    },
    Adopt(AdoptCommand),
    Update(UpdateArgs),
    Config(ConfigCommand),
    Migrate(MigrationCommand),
    Diff {
        allow_observe: bool,
        output: InspectionOutput,
    },
    Status {
        config: Option<OsString>,
        root: Option<String>,
        allow_observe: bool,
        output: InspectionOutput,
    },
    Resolve(ResolveCommand),
    Profile(ProfileCommand),
    Resource(ResourceCommand),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, clap::ValueEnum)]
pub(super) enum OutputFormat {
    #[default]
    Text,
    Json,
}

#[derive(Args)]
struct FormatArgs {
    #[arg(
        long,
        value_enum,
        default_value_t,
        help = "Select the report output format."
    )]
    format: OutputFormat,
}

#[derive(Parser)]
#[command(
    name = "loadout",
    version,
    about = "Converge local environments from explicit desired state.",
    color = ColorChoice::Never
)]
struct Cli {
    #[command(subcommand)]
    command: ParsedCommand,
}

#[derive(Subcommand)]
enum ParsedCommand {
    #[command(about = "Create an initial portable environment bundle in the current directory.")]
    Init(InitArgs),
    #[command(about = "Validate declarations without inspecting managed targets.")]
    Validate(ValidateArgs),
    #[command(about = "Show the actions needed to converge a profile.")]
    Plan(FormattedPlanArgs),
    #[command(about = "Converge a profile after safety checks and confirmation.")]
    Apply(ApplyArgs),
    #[command(about = "Register existing effects that exactly match the default profile.")]
    Adopt(AdoptArgs),
    #[command(about = "Run declared updates on eligible managed tasks in the default profile.")]
    Update(UpdateArgs),
    #[command(about = "Inspect the selected Loadout configuration without writing it.")]
    Config {
        #[command(subcommand)]
        command: ParsedConfigCommand,
    },
    #[command(about = "Explicitly migrate supported profile and state schemas.")]
    Migrate(MigrationArgs),
    #[command(about = "Report drift between recorded state and managed targets.")]
    Diff(ObserveArgs),
    #[command(about = "Report Desired, Known, and observed target facts without planning.")]
    Status(StatusArgs),
    #[command(about = "Preview or manually resolve one uncertain task action.")]
    Resolve(ResolveArgs),
    #[command(about = "Inspect discovered portable profile declarations.")]
    Profile {
        #[command(subcommand)]
        command: ParsedProfileCommand,
    },
    #[command(about = "Inspect resolved Desired resources or validated Known records.")]
    Resource {
        #[command(subcommand)]
        command: ParsedResourceCommand,
    },
}

#[derive(Args)]
struct InitArgs {
    #[arg(
        long,
        help = "Show the files that init would create without writing them."
    )]
    dry_run: bool,
}

#[derive(Args)]
struct ProfileArgs {
    #[arg(
        long,
        value_name = "PATH",
        help = "Select the portable environment configuration file."
    )]
    config: Option<OsString>,
    #[arg(value_name = "PROFILE-ID", help = "Select the root profile by its ID.")]
    root: Option<String>,
    #[arg(long, help = "Allow task observations for this invocation only.")]
    allow_observe: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct InspectionOutput {
    pub(super) format: OutputFormat,
    pub(super) verbose: bool,
}

#[derive(Args)]
struct InspectionArgs {
    #[command(flatten)]
    output: FormatArgs,
    #[arg(long, help = "Show all resource observations.")]
    verbose: bool,
}

impl InspectionArgs {
    fn parse(self) -> Result<InspectionOutput, Error> {
        check_output_options(self.output.format, self.verbose)?;
        Ok(InspectionOutput {
            format: self.output.format,
            verbose: self.verbose,
        })
    }
}

#[derive(Args)]
struct ObserveArgs {
    #[arg(long, help = "Allow task observations for this invocation only.")]
    allow_observe: bool,
    #[command(flatten)]
    inspection: InspectionArgs,
}

#[derive(Args)]
struct StatusArgs {
    #[command(flatten)]
    profile: ProfileArgs,
    #[command(flatten)]
    inspection: InspectionArgs,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
pub(super) enum ResolutionChoice {
    Applied,
    Removed,
    ForgetKnown,
    KeepKnown,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct ResolveCommand {
    pub(super) operation_id: String,
    pub(super) action_id: String,
    pub(super) choice: Option<ResolutionChoice>,
    pub(super) allow_observe: bool,
    pub(super) yes: bool,
}

#[derive(Args)]
struct ResolveArgs {
    #[arg(value_name = "OPERATION-ID")]
    operation_id: String,
    #[arg(value_name = "ACTION-ID")]
    action_id: String,
    #[arg(long = "as", value_enum, value_name = "CHOICE")]
    choice: Option<ResolutionChoice>,
    #[arg(long, help = "Allow task observation for this invocation only.")]
    allow_observe: bool,
    #[arg(
        long,
        requires = "choice",
        help = "Proceed without an interactive confirmation prompt."
    )]
    yes: bool,
}

#[derive(Args)]
struct ConfigSelectionArgs {
    #[arg(
        long,
        value_name = "PATH",
        help = "Select the portable environment configuration file."
    )]
    config: Option<OsString>,
}

#[derive(Args)]
struct ConfigListArgs {
    #[command(flatten)]
    selection: ConfigSelectionArgs,
    #[command(flatten)]
    output: FormatArgs,
}

#[derive(Args)]
struct ConfigPathArgs {
    #[command(flatten)]
    selection: ConfigSelectionArgs,
    #[arg(
        long,
        conflicts_with = "config",
        help = "Print the machine-local runtime configuration path."
    )]
    system: bool,
}

#[derive(Args)]
struct ValidateArgs {
    #[arg(long, value_name = "PATH")]
    config: Option<OsString>,
    #[arg(value_name = "PROFILE-ID")]
    root: Option<String>,
}

#[derive(Args)]
struct PlanArgs {
    #[command(flatten)]
    profile: ProfileArgs,
    #[arg(long, help = "Show unchanged resources and full plan details.")]
    verbose: bool,
}

#[derive(Args)]
struct FormattedPlanArgs {
    #[command(flatten)]
    plan: PlanArgs,
    #[command(flatten)]
    output: FormatArgs,
}

#[derive(Args)]
struct ApplyArgs {
    #[command(flatten)]
    plan: PlanArgs,
    #[arg(long, help = "Proceed without an interactive confirmation prompt.")]
    yes: bool,
    #[arg(
        long,
        help = "Run the apply lifecycle without changing persistent state."
    )]
    dry_run: bool,
    #[arg(
        long,
        help = "Display bounded task process output; secrets are not filtered."
    )]
    show_task_output: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct AdoptCommand {
    pub(super) config: Option<OsString>,
    pub(super) allow_observe: bool,
    pub(super) resource_ids: Vec<String>,
}

#[derive(Args, Debug, Eq, PartialEq)]
pub(super) struct UpdateArgs {
    #[arg(long, value_name = "PATH")]
    pub(super) config: Option<OsString>,
    #[arg(long, help = "Allow task observations for this invocation only.")]
    pub(super) allow_observe: bool,
    #[arg(
        long,
        help = "Preview planned updates without running them or writing state."
    )]
    pub(super) dry_run: bool,
    #[arg(long, help = "Confirm update execution without prompting.")]
    pub(super) yes: bool,
}

#[derive(Args)]
struct AdoptArgs {
    #[arg(long, value_name = "PATH")]
    config: Option<OsString>,
    #[arg(long, help = "Allow task observations for this invocation only.")]
    allow_observe: bool,
    #[arg(required = true, value_name = "RESOURCE-ID")]
    resource_ids: Vec<String>,
}

#[derive(Args)]
struct MigrationArgs {
    #[arg(
        long,
        required = true,
        value_name = "PATH",
        help = "Select the portable environment configuration file to migrate."
    )]
    config: OsString,
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(4..=i64::from(crate::schema_generation::CURRENT_MANAGED_GENERATION)),
        help = "Select a managed-document schema generation from 4 through the current generation."
    )]
    to_schema: Option<u32>,
    #[arg(long, help = "Proceed without an interactive confirmation prompt.")]
    yes: bool,
}

#[derive(Subcommand)]
enum ParsedProfileCommand {
    List(ConfigListArgs),
    Show {
        #[command(flatten)]
        selection: ConfigSelectionArgs,
        #[arg(value_name = "PROFILE-ID")]
        profile_id: String,
    },
}

#[derive(Subcommand)]
enum ParsedResourceCommand {
    List(ResourceListArgs),
    Show(ResourceShowArgs),
}

#[derive(Args)]
struct ResourceListArgs {
    #[command(flatten)]
    profile: ProfileArgs,
    #[command(flatten)]
    output: FormatArgs,
    #[arg(
        long,
        conflicts_with = "config",
        help = "Inspect only persisted Known records."
    )]
    known: bool,
}

#[derive(Args)]
struct ResourceShowArgs {
    #[arg(long, value_name = "PATH", conflicts_with = "known")]
    config: Option<OsString>,
    #[arg(long, help = "Inspect only a persisted Known record.")]
    known: bool,
    #[arg(value_name = "ID", num_args = 1..=2)]
    ids: Vec<String>,
}

#[derive(Subcommand)]
enum ParsedConfigCommand {
    Path(ConfigPathArgs),
    List(ConfigListArgs),
    Get {
        #[command(flatten)]
        config: ConfigSelectionArgs,
        #[arg(value_name = "FIELD")]
        field: String,
    },
    Use {
        #[arg(value_name = "PATH")]
        path: OsString,
        #[arg(long, help = "Proceed without an interactive confirmation prompt.")]
        yes: bool,
    },
    Set {
        #[command(flatten)]
        config: ConfigSelectionArgs,
        #[arg(value_name = "FIELD")]
        field: String,
        #[arg(value_name = "VALUE")]
        value: String,
        #[arg(long, help = "Proceed without an interactive confirmation prompt.")]
        yes: bool,
    },
}

#[derive(Debug, PartialEq)]
pub(super) enum ConfigCommand {
    Path {
        config: Option<OsString>,
        system: bool,
    },
    List {
        config: Option<OsString>,
        format: OutputFormat,
    },
    Get {
        config: Option<OsString>,
        field: String,
    },
    Use {
        path: OsString,
        yes: bool,
    },
    Set {
        config: Option<OsString>,
        field: String,
        value: String,
        yes: bool,
    },
}

#[derive(Debug, PartialEq)]
pub(super) struct MigrationCommand {
    pub(super) config: OsString,
    pub(super) target_schema: u32,
    pub(super) yes: bool,
}

#[derive(Debug, PartialEq)]
pub(super) enum ProfileCommand {
    List {
        config: Option<OsString>,
        format: OutputFormat,
    },
    Show {
        config: Option<OsString>,
        profile_id: String,
    },
}

#[derive(Debug, PartialEq)]
pub(super) enum ResourceCommand {
    DesiredList {
        config: Option<OsString>,
        root: Option<String>,
        format: OutputFormat,
    },
    DesiredShow {
        config: Option<OsString>,
        root: Option<String>,
        resource_id: String,
    },
    KnownList {
        format: OutputFormat,
    },
    KnownShow {
        resource_id: String,
    },
}

fn check_output_options(format: OutputFormat, verbose: bool) -> Result<(), Error> {
    if format == OutputFormat::Json && verbose {
        return Err(Error::raw(
            ErrorKind::ArgumentConflict,
            "--format json cannot be combined with --verbose",
        ));
    }
    Ok(())
}

pub(super) fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Command, clap::Error> {
    let args = args.into_iter().collect::<Vec<_>>();
    if args.first().is_some_and(|value| value == "migrate")
        && args
            .get(1)
            .is_some_and(|value| value == "state" || value == "profiles")
    {
        return Err(Error::raw(
            ErrorKind::UnknownArgument,
            "migrate state and migrate profiles were removed; use loadout migrate --config <path> [--to-schema <N>] [--yes]",
        ));
    }
    let cli = Cli::try_parse_from(std::iter::once(OsString::from("loadout")).chain(args))?;
    let command = match cli.command {
        ParsedCommand::Init(args) => Command::Init {
            dry_run: args.dry_run,
        },
        ParsedCommand::Validate(args) => Command::Validate {
            config: args.config,
            root: args.root,
        },
        ParsedCommand::Plan(args) => {
            check_output_options(args.output.format, args.plan.verbose)?;
            Command::Plan {
                config: args.plan.profile.config,
                root: args.plan.profile.root,
                allow_observe: args.plan.profile.allow_observe,
                verbose: args.plan.verbose,
                format: args.output.format,
            }
        }
        ParsedCommand::Apply(args) => Command::Apply {
            config: args.plan.profile.config,
            root: args.plan.profile.root,
            yes: args.yes,
            dry_run: args.dry_run,
            allow_observe: args.plan.profile.allow_observe,
            show_task_output: args.show_task_output,
            verbose: args.plan.verbose,
        },
        ParsedCommand::Update(args) => Command::Update(args),
        ParsedCommand::Adopt(args) => Command::Adopt(AdoptCommand {
            config: args.config,
            allow_observe: args.allow_observe,
            resource_ids: args.resource_ids,
        }),
        ParsedCommand::Config { command } => Command::Config(match command {
            ParsedConfigCommand::Path(args) => ConfigCommand::Path {
                config: args.selection.config,
                system: args.system,
            },
            ParsedConfigCommand::List(args) => ConfigCommand::List {
                config: args.selection.config,
                format: args.output.format,
            },
            ParsedConfigCommand::Get { config, field } => ConfigCommand::Get {
                config: config.config,
                field,
            },
            ParsedConfigCommand::Use { path, yes } => ConfigCommand::Use { path, yes },
            ParsedConfigCommand::Set {
                config,
                field,
                value,
                yes,
            } => ConfigCommand::Set {
                config: config.config,
                field,
                value,
                yes,
            },
        }),
        ParsedCommand::Migrate(args) => Command::Migrate(MigrationCommand {
            config: args.config,
            target_schema: args
                .to_schema
                .unwrap_or(crate::schema_generation::CURRENT_MANAGED_GENERATION),
            yes: args.yes,
        }),
        ParsedCommand::Diff(args) => Command::Diff {
            allow_observe: args.allow_observe,
            output: args.inspection.parse()?,
        },
        ParsedCommand::Status(args) => Command::Status {
            config: args.profile.config,
            root: args.profile.root,
            allow_observe: args.profile.allow_observe,
            output: args.inspection.parse()?,
        },
        ParsedCommand::Resolve(args) => Command::Resolve(ResolveCommand {
            operation_id: args.operation_id,
            action_id: args.action_id,
            choice: args.choice,
            allow_observe: args.allow_observe,
            yes: args.yes,
        }),
        ParsedCommand::Profile { command } => Command::Profile(match command {
            ParsedProfileCommand::List(args) => ProfileCommand::List {
                config: args.selection.config,
                format: args.output.format,
            },
            ParsedProfileCommand::Show {
                selection,
                profile_id,
            } => ProfileCommand::Show {
                config: selection.config,
                profile_id,
            },
        }),
        ParsedCommand::Resource { command } => Command::Resource(match command {
            ParsedResourceCommand::List(args) if args.known && args.profile.root.is_none() => {
                ResourceCommand::KnownList {
                    format: args.output.format,
                }
            }
            ParsedResourceCommand::List(args) if args.known => {
                return Err(Error::raw(
                    ErrorKind::ArgumentConflict,
                    "resource list --known does not accept a profile ID",
                ));
            }
            ParsedResourceCommand::List(args) => ResourceCommand::DesiredList {
                config: args.profile.config,
                root: args.profile.root,
                format: args.output.format,
            },
            ParsedResourceCommand::Show(args) if args.known && args.ids.len() == 1 => {
                ResourceCommand::KnownShow {
                    resource_id: args.ids.into_iter().next().unwrap(),
                }
            }
            ParsedResourceCommand::Show(args) if !args.known && args.ids.len() == 1 => {
                ResourceCommand::DesiredShow {
                    config: args.config,
                    root: None,
                    resource_id: args.ids.into_iter().next().unwrap(),
                }
            }
            ParsedResourceCommand::Show(args) if !args.known && args.ids.len() == 2 => {
                let mut ids = args.ids.into_iter();
                ResourceCommand::DesiredShow {
                    config: args.config,
                    root: Some(ids.next().unwrap()),
                    resource_id: ids.next().unwrap(),
                }
            }
            ParsedResourceCommand::Show(_) => {
                return Err(Error::raw(
                    ErrorKind::ArgumentConflict,
                    "resource show --known requires exactly one resource ID",
                ));
            }
        }),
    };
    if command
        .config()
        .is_some_and(|config| config.as_os_str().is_empty())
    {
        return Err(Error::raw(
            ErrorKind::InvalidValue,
            "--config requires a path",
        ));
    }
    if matches!(&command, Command::Config(ConfigCommand::Use { path, .. }) if path.is_empty()) {
        return Err(Error::raw(
            ErrorKind::InvalidValue,
            "config use requires a path",
        ));
    }
    Ok(command)
}

impl Command {
    fn config(&self) -> Option<&OsString> {
        match self {
            Self::Validate { config, .. }
            | Self::Plan { config, .. }
            | Self::Apply { config, .. }
            | Self::Status { config, .. } => config.as_ref(),
            Self::Update(command) => command.config.as_ref(),
            Self::Adopt(command) => command.config.as_ref(),
            Self::Config(command) => command.config(),
            Self::Migrate(command) => Some(&command.config),
            Self::Profile(ProfileCommand::List { config, .. })
            | Self::Profile(ProfileCommand::Show { config, .. }) => config.as_ref(),
            Self::Resource(ResourceCommand::DesiredList { config, .. })
            | Self::Resource(ResourceCommand::DesiredShow { config, .. }) => config.as_ref(),
            Self::Init { .. }
            | Self::Resolve(_)
            | Self::Diff { .. }
            | Self::Resource(ResourceCommand::KnownList { .. })
            | Self::Resource(ResourceCommand::KnownShow { .. }) => None,
        }
    }
}

impl ConfigCommand {
    fn config(&self) -> Option<&OsString> {
        match self {
            Self::Path { config, .. } | Self::List { config, .. } | Self::Get { config, .. } => {
                config.as_ref()
            }
            Self::Use { .. } => None,
            Self::Set { config, .. } => config.as_ref(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_strings(args: &[&str]) -> Result<Command, clap::Error> {
        parse(args.iter().map(OsString::from))
    }

    #[test]
    fn parses_each_supported_command() {
        assert_eq!(
            parse_strings(&["migrate", "--config", "config.yaml", "--yes"]).unwrap(),
            Command::Migrate(MigrationCommand {
                config: OsString::from("config.yaml"),
                target_schema: crate::schema_generation::CURRENT_MANAGED_GENERATION,
                yes: true,
            })
        );
        assert_eq!(
            parse_strings(&["migrate", "--config", "config.yaml", "--to-schema", "4"]).unwrap(),
            Command::Migrate(MigrationCommand {
                config: OsString::from("config.yaml"),
                target_schema: 4,
                yes: false,
            })
        );
        assert_eq!(
            parse_strings(&["validate", "--config", "config.yaml", "base"]).unwrap(),
            Command::Validate {
                config: Some(OsString::from("config.yaml")),
                root: Some("base".into()),
            }
        );
        assert_eq!(
            parse_strings(&["config", "use", "config.yaml", "--yes"]).unwrap(),
            Command::Config(ConfigCommand::Use {
                path: OsString::from("config.yaml"),
                yes: true,
            })
        );
        assert_eq!(
            parse_strings(&[
                "config",
                "set",
                "--config",
                "config.yaml",
                "default_profile",
                "work",
                "--yes",
            ])
            .unwrap(),
            Command::Config(ConfigCommand::Set {
                config: Some(OsString::from("config.yaml")),
                field: "default_profile".into(),
                value: "work".into(),
                yes: true,
            })
        );
        assert_eq!(
            parse_strings(&["plan", "base", "--config", "config.yaml"]).unwrap(),
            Command::Plan {
                config: Some(OsString::from("config.yaml")),
                root: Some("base".into()),
                allow_observe: false,
                verbose: false,
                format: OutputFormat::Text,
            }
        );
        assert_eq!(
            parse_strings(&["apply", "--yes", "--dry-run", "--verbose"]).unwrap(),
            Command::Apply {
                config: None,
                root: None,
                yes: true,
                dry_run: true,
                allow_observe: false,
                show_task_output: false,
                verbose: true,
            }
        );
        assert_eq!(
            parse_strings(&["diff"]).unwrap(),
            Command::Diff {
                output: InspectionOutput::default(),
                allow_observe: false
            }
        );
        assert_eq!(
            parse_strings(&["status", "--config", "config.yaml", "base"]).unwrap(),
            Command::Status {
                output: InspectionOutput::default(),
                config: Some(OsString::from("config.yaml")),
                root: Some("base".into()),
                allow_observe: false,
            }
        );
        assert_eq!(
            parse_strings(&["resolve", "op-1", "action-2"]).unwrap(),
            Command::Resolve(ResolveCommand {
                operation_id: "op-1".into(),
                action_id: "action-2".into(),
                choice: None,
                allow_observe: false,
                yes: false,
            })
        );
        assert_eq!(
            parse_strings(&[
                "resolve",
                "op-1",
                "action-2",
                "--as",
                "forget-known",
                "--allow-observe",
                "--yes",
            ])
            .unwrap(),
            Command::Resolve(ResolveCommand {
                operation_id: "op-1".into(),
                action_id: "action-2".into(),
                choice: Some(ResolutionChoice::ForgetKnown),
                allow_observe: true,
                yes: true,
            })
        );
        assert_eq!(
            parse_strings(&["profile", "show", "--config", "config.yaml", "base"]).unwrap(),
            Command::Profile(ProfileCommand::Show {
                config: Some(OsString::from("config.yaml")),
                profile_id: "base".into(),
            })
        );
        assert_eq!(
            parse_strings(&["resource", "show", "base", "base/item"]).unwrap(),
            Command::Resource(ResourceCommand::DesiredShow {
                config: None,
                root: Some("base".into()),
                resource_id: "base/item".into(),
            })
        );
        assert_eq!(
            parse_strings(&["resource", "show", "--known", "base/item"]).unwrap(),
            Command::Resource(ResourceCommand::KnownShow {
                resource_id: "base/item".into(),
            })
        );
        assert_eq!(
            parse_strings(&[
                "config",
                "get",
                "--config",
                "config.yaml",
                "default_profile"
            ])
            .unwrap(),
            Command::Config(ConfigCommand::Get {
                config: Some(OsString::from("config.yaml")),
                field: "default_profile".into(),
            })
        );
        assert_eq!(
            parse_strings(&["init", "--dry-run"]).unwrap(),
            Command::Init { dry_run: true }
        );
    }

    #[test]
    fn rejects_invalid_command_shapes() {
        let future_schema = (crate::schema_generation::CURRENT_MANAGED_GENERATION + 1).to_string();
        for args in [
            vec![],
            vec!["unknown"],
            vec!["diff", "--config", "config.yaml"],
            vec!["resource", "list", "--known", "base"],
            vec!["resource", "list", "--known", "--config", "config.yaml"],
            vec!["resource", "show", "--known", "base", "base/item"],
            vec!["config", "path", "unexpected"],
            vec!["config", "get"],
            vec!["config", "use", ""],
            vec!["validate", "--all", "base"],
            vec!["validate", "--all"],
            vec!["validate", "--config"],
            vec!["validate", "--config", ""],
            vec!["plan", "first", "second"],
            vec!["apply", "--yes", "--yes"],
            vec!["resolve", "op-1", "action-2", "--yes"],
            vec!["resolve", "op-1", "action-2", "--as", "invalid"],
            vec!["resolve", "op-1"],
            vec!["migrate", "state", "--config", "config.yaml"],
            vec!["migrate", "profiles", "--config", "config.yaml"],
            vec!["migrate", "--config", "config.yaml", "--to-schema", "3"],
            vec![
                "migrate",
                "--config",
                "config.yaml",
                "--to-schema",
                &future_schema,
            ],
        ] {
            assert!(parse_strings(&args).is_err(), "{args:?} must reject");
        }
    }
}
