use std::{collections::BTreeSet, error::Error, io, path::PathBuf, process::ExitCode};

use clap::{Parser, Subcommand};
use jiff::Timestamp;
use tracing::{Subscriber, error, info, info_span};
use tracing_subscriber::fmt::MakeWriter;
use uuid::Uuid;

mod bar;
mod config;
mod http;
mod merge;
mod prices;
mod sources;
mod store;

/// Collect daily market data into plain files.
#[derive(Parser)]
#[command(version)]
struct Command {
    #[arg(long, default_value = "collector.toml")]
    config: PathBuf,
    #[command(subcommand)]
    job: Job,
}

#[derive(Subcommand)]
enum Job {
    /// Complete the last days of prices, one file a day. Safe to run at any time.
    Prices {
        #[arg(long, default_value_t = 5)]
        days: usize,
    },
}

fn run(command: &Command, id: &str) -> Result<(), Box<dyn Error>> {
    let config = config::Config::read(&command.config)?;
    let store = store::Store::open(&config.store)?;
    match command.job {
        Job::Prices { days } => {
            let list = store.read(&config.symbols)?.ok_or("the list of symbols isn't there")?;
            let symbols: BTreeSet<String> = std::str::from_utf8(&list)?
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            info!(days, symbols = symbols.len(), "prices");
            let prices = prices::Prices {
                ask: &http::Http::new(),
                store: &store,
                symbols,
                levels: &config.levels,
                polygon_key: config::key(config.polygon_key_env.as_ref())?,
                fred_key: config::key(config.fred_key_env.as_ref())?,
                now: Timestamp::now().in_tz("America/New_York")?,
                run: id.to_owned(),
            };
            Ok(prices.collect(days)?)
        }
    }
}

/// One JSON line per event, each with the run it belongs to.
fn json_log(writer: impl for<'a> MakeWriter<'a> + Send + Sync + 'static) -> impl Subscriber + Send + Sync {
    tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_current_span(false)
        .with_writer(writer)
        .finish()
}

fn start(command: &Command) -> ExitCode {
    let id = Uuid::new_v4().to_string();
    let _run = info_span!("run", id).entered();
    match run(command, &id) {
        Ok(()) => {
            info!("done");
            ExitCode::SUCCESS
        }
        Err(error) => {
            error!(%error, "failed");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let command = Command::parse();
    tracing::subscriber::with_default(json_log(io::stdout), || start(&command))
}
