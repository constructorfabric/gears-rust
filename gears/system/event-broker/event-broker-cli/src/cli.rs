//! The command-line tree and the dispatch of a parsed command.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use uuid::Uuid;

use crate::commands::auth::AuthCommand;
use crate::commands::context::ContextCommand;
use crate::commands::topic::TopicCommand;
use crate::commands::type_::TypeCommand;
use crate::consume::ConsumeArgs;
use crate::context::{ContextResolver, Environment, Flags};
use crate::exit::CliError;
use crate::output::OutputFormat;
use crate::produce::ProduceScope;
use crate::transport::{CallLog, RawBrokerUrl};

/// eventctl: command-line client for the Event Broker.
#[derive(Debug, Parser)]
// `bin_name` keeps usage text the same on every platform: without it, clap
// takes argv[0] and prints `eventctl.exe` on Windows.
#[command(name = "eventctl", bin_name = "eventctl", version)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,
    #[command(subcommand)]
    pub command: Command,
}

/// Flags every command takes.
#[derive(Debug, Args)]
pub struct GlobalArgs {
    /// Broker base URL; else `EVENTCTL_BROKER`, else the context's `broker`.
    #[arg(long, global = true, value_name = "URL")]
    pub broker: Option<RawBrokerUrl>,
    /// Types registry base URL; else `EVENTCTL_REGISTRY`, else the context's
    /// `registry`. Only a `--source registry|both` read needs it.
    #[arg(long, global = true, value_name = "URL")]
    pub registry: Option<RawBrokerUrl>,
    /// Config file; else `EVENTCTL_CONFIG`, else `eventctl/config.yaml` in the
    /// user's config dir.
    #[arg(long, global = true, value_name = "FILE")]
    pub config: Option<PathBuf>,
    /// Context to use; else `EVENTCTL_CONTEXT`, else the file's
    /// `current-context`.
    #[arg(long, global = true, value_name = "NAME")]
    pub context: Option<String>,
    /// Output format; default `table` on a terminal, `json` otherwise.
    #[arg(short = 'o', long = "output", global = true, value_enum)]
    pub output: Option<OutputFormat>,
    /// Write one stderr line per call the CLI itself issues, with its method,
    /// the broker's host and port, the outcome and the elapsed time; never
    /// the wire log.
    #[arg(long, global = true)]
    pub debug: bool,
}

/// The nouns.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Topics the broker serves to the caller.
    Topic {
        #[command(subcommand)]
        verb: TopicVerb,
    },
    /// The event types the broker serves to the caller.
    Type {
        #[command(subcommand)]
        verb: TypeVerb,
    },
    /// The config file's contexts and the one in use.
    Context {
        #[command(subcommand)]
        verb: ContextVerb,
    },
    /// The principal the run acts as, and its token.
    Auth {
        #[command(subcommand)]
        verb: AuthVerb,
    },
    /// One event built from the body the caller gives.
    Produce {
        #[command(flatten)]
        args: ProduceArgs,
    },
    /// The events one ephemeral group reads.
    Consume {
        #[command(flatten)]
        args: ConsumeArgs,
    },
}

/// The `auth` verbs.
#[derive(Debug, Subcommand)]
pub enum AuthVerb {
    /// The principal the token and the context name.
    Whoami,
    /// The access token the CLI sends.
    Token,
}

/// The `topic` verbs.
#[derive(Debug, Subcommand)]
pub enum TopicVerb {
    /// List every topic.
    #[command(visible_alias = "ls")]
    List,
    /// One topic and the event types declared on it.
    Describe {
        /// The topic's GTS id.
        #[arg(value_name = "TOPIC-ID")]
        id: String,
    },
}

/// The `type` verbs.
#[derive(Debug, Subcommand)]
pub enum TypeVerb {
    /// List every event type.
    #[command(visible_alias = "ls")]
    List {
        /// Only the types of this topic.
        #[arg(long, value_name = "TOPIC-ID")]
        topic: Option<String>,
        /// Where the types are read from; default `broker`.
        #[arg(long, value_name = "SOURCE")]
        source: Option<TypeListSource>,
    },
    /// One event type, with its payload schema.
    Describe {
        /// The type's GTS id.
        #[arg(value_name = "TYPE-ID")]
        id: String,
        /// Where the type is read from; default `broker`.
        #[arg(long, value_name = "SOURCE")]
        source: Option<TypeDescribeSource>,
    },
    /// One event body, or stdin lines, checked against their type's payload
    /// schema. Nothing is published.
    Validate {
        #[command(flatten)]
        args: ValidateArgs,
    },
}

/// The flags of one `type validate` run.
#[derive(Debug, Args)]
pub struct ValidateArgs {
    /// The event body to check: inline JSON, or `@FILE` for a file that
    /// holds one JSON document. Without it, the bodies come from stdin, one
    /// per line.
    #[arg(long, value_name = "JSON|@FILE")]
    pub data: Option<String>,
}

/// Where `type list` reads the types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TypeListSource {
    /// The event types the broker serves to the caller.
    Broker,
    /// The schemas registered in the types registry.
    Registry,
    /// The registry's schemas, each marked with the broker's view.
    Both,
}

/// Where `type describe` reads the type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TypeDescribeSource {
    /// The event type the broker serves to the caller.
    Broker,
    /// The schema registered in the types registry.
    Registry,
}

/// The `context` verbs.
#[derive(Debug, Subcommand)]
pub enum ContextVerb {
    /// Create or update one context.
    Set(SetArgs),
    /// Make one context the current one.
    Use {
        /// The context to select.
        name: String,
    },
    /// List every context in the config file.
    #[command(visible_alias = "ls")]
    List,
    /// Show the resolved settings and where each came from.
    Show {
        /// The context to show; else `--context`, else the file's
        /// `current-context`.
        #[arg(value_name = "NAME")]
        name: Option<String>,
    },
}

/// The settings one `context set` names.
#[derive(Debug, Args)]
pub struct SetArgs {
    /// The context to create or update.
    pub name: String,
    /// Broker base URL to store, as written.
    #[arg(long, value_name = "URL")]
    pub broker: Option<RawBrokerUrl>,
    /// The auth kind to store.
    #[arg(long, requires = "token_flags")]
    pub auth: Option<AuthKind>,
    #[command(flatten)]
    pub token_flags: TokenFlags,
    /// The subject the context's identity names.
    #[arg(long, requires = "identity_tenant", value_name = "UUID")]
    pub identity_subject: Option<Uuid>,
    /// The tenant the context's identity names.
    #[arg(long, requires = "identity_subject", value_name = "UUID")]
    pub identity_tenant: Option<Uuid>,
}

/// Exactly one token source, and only with `--auth`.
#[derive(Debug, Args)]
#[group(id = "token_flags", required = false, multiple = false)]
pub struct TokenFlags {
    /// Environment variable holding the token.
    #[arg(long, requires = "auth", value_name = "VAR")]
    pub token_env: Option<String>,
    /// File holding the token.
    #[arg(long, requires = "auth", value_name = "PATH")]
    pub token_file: Option<PathBuf>,
}

/// The flags of one `produce` run.
#[derive(Debug, Args)]
pub struct ProduceArgs {
    /// The event body to publish: inline JSON, or `@FILE` for a file that
    /// holds one JSON document.
    #[arg(long, value_name = "JSON|@FILE")]
    pub data: Option<String>,
    /// Whose event a body with no `subject_owner` is: `user` fills an absent
    /// one with the caller's subject, `tenant` refuses a present one;
    /// without the flag, the body as given.
    #[arg(long, value_enum)]
    pub scope: Option<ProduceScope>,
    /// The tenant an absent `subject_tenant` is filled with; else the
    /// identity's tenant.
    #[arg(long, value_name = "UUID")]
    pub tenant: Option<Uuid>,
}

/// The auth kinds a context can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum AuthKind {
    /// A bearer token from an environment variable or a file.
    StaticBearer,
}

impl Cli {
    /// Resolves the settings from the flags, `env` and the config file for
    /// the commands that need them, then runs the command, writing its
    /// result to stdout. The `context` verbs that only touch the config file
    /// never resolve; the `auth` verbs resolve without a broker, and `auth
    /// token` never resolves an identity.
    ///
    /// # Errors
    ///
    /// [`CliError`] when a setting is missing or invalid, or the command
    /// fails.
    pub async fn run(self, env: Environment) -> Result<(), CliError> {
        let flags = Flags {
            broker: self.global.broker,
            registry: self.global.registry,
            output: self.global.output,
            config: self.global.config,
            context: self.global.context,
        };
        let mut stdout = tokio::io::stdout();
        match self.command {
            Command::Topic {
                verb: TopicVerb::List,
            } => {
                let context = ContextResolver::new(env).resolve(&flags)?;
                let log = CallLog::new(self.global.debug, context.broker());
                TopicCommand::new(context, log).list(&mut stdout).await
            }
            Command::Topic {
                verb: TopicVerb::Describe { id },
            } => {
                let context = ContextResolver::new(env).resolve(&flags)?;
                let log = CallLog::new(self.global.debug, context.broker());
                TopicCommand::new(context, log)
                    .describe(&id, &mut stdout)
                    .await
            }
            Command::Type { verb } => {
                let context = ContextResolver::new(env).resolve(&flags)?;
                TypeCommand::new(context, self.global.debug)
                    .run(verb, &mut stdout)
                    .await
            }
            Command::Context { verb } => {
                ContextCommand::new(env)
                    .run(verb, &flags, &mut stdout)
                    .await
            }
            Command::Auth { verb } => AuthCommand::new(env).run(verb, &flags, &mut stdout).await,
            // The binary dispatches produce and consume before this run,
            // since their runs own the signal stream; a caller that gets here
            // routes them through their own `run` itself.
            Command::Produce { .. } => Err(CliError::Usage(
                "produce is dispatched by the binary, not this run".to_owned(),
            )),
            Command::Consume { .. } => Err(CliError::Usage(
                "consume is dispatched by the binary, not this run".to_owned(),
            )),
        }
    }
}
