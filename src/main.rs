use std::{collections::BTreeSet, error::Error, io, path::PathBuf, process::ExitCode};

use clap::{Parser, Subcommand};
use jiff::Timestamp;
use tracing::{Subscriber, error, info, info_span};
use tracing_subscriber::fmt::MakeWriter;
use uuid::Uuid;

mod bar;
mod checks;
mod config;
#[cfg(test)]
mod fake;
mod history;
mod http;
mod levels;
mod members;
mod merge;
mod panel;
mod prices;
mod raw;
mod securities;
mod sources;
mod splits;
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
    /// Read who is in each index today.
    Members,
    /// Complete the last days of prices, one file a day. Safe to run at any time.
    Prices {
        #[arg(long, default_value_t = 5)]
        days: usize,
    },
    /// Compute the long series of index levels and rates.
    Levels,
    /// Compute what readers use from all daily prices, after completing the histories and the splits.
    Panel {
        /// How far back it goes, in calendar days.
        #[arg(long, default_value_t = 600)]
        days: i64,
    },
    /// Look for what no single run can see, such as a job that stopped. It only reads.
    Check,
}

fn run(command: &Command, id: &str) -> Result<(), Box<dyn Error>> {
    let config = config::Config::read(&command.config)?;
    let store = store::Store::open(&config.store)?;
    let list = store.read(&config.symbols)?.ok_or("the list of symbols isn't there")?;
    let list = std::str::from_utf8(&list)?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let others: BTreeSet<String> = list.map(str::to_owned).collect();
    let now = Timestamp::now().in_tz("America/New_York")?;
    let symbols = members::Symbols::read(&store, others, now.date())?;
    info!(symbols = symbols.listed.len(), "start");
    let ask = raw::Recorder::new(http::Http::new())?;
    let done = match command.job {
        Job::Members => members::collect(&ask, &store, &config.indexes, now.timestamp(), now.date(), id),
        Job::Prices { days } => {
            let prices = prices::Prices {
                ask: &ask,
                store: &store,
                symbols: &symbols,
                levels: &config.levels,
                polygon_key: config::key(config.polygon_key_env.as_ref())?,
                fred_key: config::key(config.fred_key_env.as_ref())?,
                now: now.clone(),
                run: id,
            };
            prices.collect(days)
        }
        Job::Levels => {
            let levels = levels::Levels {
                ask: &ask,
                store: &store,
                levels: &config.levels,
                fred_key: config::key(config.fred_key_env.as_ref())?,
                start: config.history_start,
                now: now.timestamp(),
                today: now.date(),
                run: id,
            };
            levels.build()
        }
        Job::Panel { days } => {
            let key = config::key(config.polygon_key_env.as_ref())?;
            let panel = panel::Panel {
                ask: &ask,
                store: &store,
                symbols: &symbols,
                levels: config.levels.keys().collect(),
                polygon_key: key.ok_or("the table needs Polygon's list of splits, so set polygon_key_env")?,
                history_start: config.history_start,
                days,
                now: now.timestamp(),
                today: now.date(),
                run: id,
            };
            panel.build()
        }
        Job::Check => checks::run(&checks::Stored {
            store: &store,
            config: &config,
            symbols: &symbols,
            today: now.date(),
        }),
    };
    let kept = ask.save(&store, now.date(), id);
    done?;
    Ok(kept?)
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
