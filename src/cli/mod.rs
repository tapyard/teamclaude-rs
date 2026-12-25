//! The command line (`src/index.js`).
//!
//! A command is `async fn(&Args) -> Result<i32>` with the exit code. Where the sample calls `process.exit(n)` deep
//! inside, return `Err(Error::exit(n))` after printing.

mod account_ops;
mod accounts;
mod callback;
mod env_run;
mod help;
mod helpers;
mod login;
mod server_command;
mod settings;
mod status;
mod surface;
mod switch;

use std::rc::Rc;

use crate::cli_client::{NotifyFn, client_command};
use crate::console_error;
use crate::error::Result;

/// The arguments after the program's name, the command first.
pub struct Args(Vec<String>);

impl Args {
    pub fn new(args: impl IntoIterator<Item = String>) -> Self {
        Self(args.into_iter().collect())
    }

    /// `args[0]`.
    pub fn command(&self) -> Option<&str> {
        self.0.first().map(String::as_str)
    }

    /// `args.slice(1)`.
    pub fn rest(&self) -> &[String] {
        self.0.get(1..).unwrap_or(&[])
    }

    /// `args.includes(flag)`.
    pub fn has(&self, flag: &str) -> bool {
        self.0.iter().any(|a| a == flag)
    }

    /// The argument after `flag`, `None` when there is none or it is empty.
    pub fn value_of(&self, flag: &str) -> Option<&str> {
        let at = self.0.iter().position(|a| a == flag)?;
        self.0.get(at + 1).map(String::as_str).filter(|v| !v.is_empty())
    }
}

/// Run a command and return the exit code of the process.
pub async fn main(args: Args) -> i32 {
    // Looked up while the file is still in its place: an update can replace it under a program that runs for weeks.
    crate::updater::program_path();
    match dispatch(&args).await {
        Ok(code) => code,
        Err(err) => err.exit_code.unwrap_or_else(|| {
            // What Node does with a rejection nobody handled.
            console_error!("{}", err.stack());
            1
        }),
    }
}

async fn dispatch(args: &Args) -> Result<i32> {
    match args.command() {
        Some("server") | None => server_command::server_command(args).await,
        Some("version" | "--version" | "-V") => {
            crate::updater::version_command();
            Ok(0)
        }
        Some("help" | "--help" | "-h") => {
            help::show_help();
            Ok(0)
        }
        Some("alias") => crate::alias::alias_command(args),
        Some("service") => crate::service::service_command(args).await,
        Some("deploy") => Ok(crate::deploy::cli::deploy_command(args.rest()).await),
        Some("update") => crate::updater::update_command().await,
        Some("run") => env_run::run_command(args).await,
        Some("env") => env_run::env_command(args).await,
        Some("import") => login::import_command(args).await,
        Some("login") => login::login_command(args).await,
        Some("status") => status::status_command(args).await,
        Some("attach") => status::attach_command(args).await,
        Some("local") => status::local_command(args).await,
        Some("accounts") => accounts::accounts_command(args).await,
        Some("api") => accounts::api_command(args).await,
        Some("client") => {
            let notify: NotifyFn = Rc::new(|config, options| {
                Box::pin(async move { helpers::notify_running_server(&config, options).await })
            });
            client_command(args.rest(), &notify).await.map(|()| 0)
        }
        Some("switch") => switch::switch_command(args).await,
        Some("statusline") => surface::statusline_command(args).await,
        Some("stop-hook") => surface::stop_hook_command(args).await,
        Some("remove") => account_ops::remove_command(args).await,
        Some("priority") => account_ops::priority_command(args).await,
        Some("rename") => account_ops::rename_command(args).await,
        Some("disable") => account_ops::set_disabled_command(args, true).await,
        Some("enable") => account_ops::set_disabled_command(args, false).await,
        Some("cordon") => account_ops::set_cordoned_command(args, true).await,
        Some("uncordon") => account_ops::set_cordoned_command(args, false).await,
        Some("ends") => account_ops::ends_command(args).await,
        Some("release") => account_ops::release_command(args).await,
        Some("route" | "routes") => account_ops::route_command(args).await,
        Some("routing") => account_ops::routing_command(args).await,
        Some("probe") => settings::probe_command(args).await,
        Some("warmup") => settings::warmup_command(args).await,
        Some("threshold") => settings::threshold_command(args).await,
        Some("distribute") => settings::distribute_command(args).await,
        Some("expiry") => settings::expiry_command(args).await,
        Some("callback") => callback::callback_command(args).await,
        // A bare flag is a flag of `server`.
        Some(flag) if flag.starts_with('-') => server_command::server_command(args).await,
        Some(unknown) => {
            console_error!("Unknown command: {unknown}\n");
            help::show_help();
            Ok(1)
        }
    }
}
