mod api;
mod auth;
mod callback;
mod history;
mod output;

use anyhow::{Result, ensure};
use chrono::{Days, NaiveDate, Utc};
use clap::{Args, Parser, Subcommand};
use reqwest::{blocking::Client, redirect::Policy};
use std::time::Duration;

#[derive(Parser)]
#[command(
    version,
    about = "Read-only Saxo OpenAPI client for macOS (default LIVE)"
)]
struct Cli {
    /// Use the SIM account and its separate Keychain entry
    #[arg(long, global = true, conflicts_with = "live")]
    demo: bool,
    /// Explicitly select LIVE (default)
    #[arg(long, global = true, conflicts_with = "demo")]
    live: bool,
    /// Print JSON for queries and status
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

impl Cli {
    fn environment(&self) -> Result<Env> {
        // Clap checks conflicts per command, before propagating global flags.
        ensure!(!(self.demo && self.live), "Choose either --demo or --live");
        Ok(if self.demo { Env::Sim } else { Env::Live })
    }
}

#[derive(Subcommand)]
enum Command {
    /// Sign in via the browser. App credentials are prompted locally
    Login(auth::Login),
    /// Show local session and expiry without making an API request
    Status,
    /// Remove this environment's app credentials and tokens from Keychain
    Logout,
    /// Combined balances and individual open positions
    Portfolio,
    /// List trading accounts
    Accounts,
    /// Consolidated client balances
    Balances,
    /// Individual open positions
    Positions,
    /// All open orders including related orders
    Orders,
    /// Historical transactions (default last 30 UTC dates)
    Transactions(Period),
    /// Historical performance summary (default last 30 UTC dates)
    Performance(Period),
    /// Compare time-weighted portfolio and benchmark returns (default year to date)
    #[command(visible_alias = "benchmark")]
    History(history::History),
}

#[derive(Args)]
struct Period {
    /// First date (YYYY-MM-DD)
    #[arg(long)]
    from: Option<NaiveDate>,
    /// Last date (YYYY-MM-DD, default today UTC)
    #[arg(long)]
    to: Option<NaiveDate>,
}

impl Period {
    fn dates(&self) -> Result<(NaiveDate, NaiveDate)> {
        let to = self.to.unwrap_or_else(|| Utc::now().date_naive());
        let from = self.from.unwrap_or(
            to.checked_sub_days(Days::new(29))
                .ok_or_else(|| anyhow::anyhow!("Invalid end date"))?,
        );
        ensure!(from <= to, "--from must be on or before --to");
        Ok((from, to))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Env {
    Sim,
    Live,
}

impl Env {
    fn name(self) -> &'static str {
        match self {
            Self::Sim => "SIM",
            Self::Live => "LIVE",
        }
    }
    fn login(self) -> &'static str {
        match self {
            Self::Sim => "saxo --demo login",
            Self::Live => "saxo login",
        }
    }
    fn auth_url(self) -> &'static str {
        match self {
            Self::Sim => "https://sim.logonvalidation.net",
            Self::Live => "https://live.logonvalidation.net",
        }
    }
    fn api_url(self) -> &'static str {
        match self {
            Self::Sim => "https://gateway.saxobank.com/sim/openapi",
            Self::Live => "https://gateway.saxobank.com/openapi",
        }
    }
}

fn http() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("saxo-cli/", env!("CARGO_PKG_VERSION")))
        .redirect(Policy::none())
        .https_only(true)
        .timeout(Duration::from_secs(30))
        .build()?)
}

fn main() -> Result<()> {
    let args = Cli::parse();
    let env = args.environment()?;
    match args.command {
        Command::Login(options) => auth::login(env, options),
        Command::Logout => auth::logout(env),
        Command::Status => output::print(&Command::Status, env, &auth::status(env)?, args.json),
        command => {
            if let Command::Transactions(period) | Command::Performance(period) = &command {
                period.dates()?;
            }
            if let Command::History(options) = &command {
                options.dates()?;
            }
            let mut api = api::Api::new(env)?;
            let data = api.query(&command)?;
            output::print(&command, env, &data, args.json)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected(args: &[&str]) -> Result<Env> {
        Cli::try_parse_from(std::iter::once("saxo").chain(args.iter().copied()))?.environment()
    }

    #[test]
    fn live_by_default_and_demo_in_either_position() {
        for cmd in [
            "login",
            "logout",
            "status",
            "portfolio",
            "transactions",
            "history",
        ] {
            assert!(selected(&[cmd]).unwrap() == Env::Live);
            assert!(selected(&["--live", cmd]).unwrap() == Env::Live);
            assert!(selected(&[cmd, "--live"]).unwrap() == Env::Live);
            assert!(selected(&["--demo", cmd]).unwrap() == Env::Sim);
            assert!(selected(&[cmd, "--demo"]).unwrap() == Env::Sim);
        }
        assert_eq!(Env::Live.login(), "saxo login");
        assert_eq!(Env::Sim.login(), "saxo --demo login");
    }

    #[test]
    fn rejects_conflicting_flags_even_across_subcommands() {
        for args in [
            ["--demo", "--live", "status"],
            ["status", "--demo", "--live"],
            ["--live", "status", "--demo"],
            ["--demo", "logout", "--live"],
        ] {
            assert!(selected(&args).is_err());
        }
    }
}
