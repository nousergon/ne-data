use std::{error::Error, io, path::PathBuf, process::ExitCode};

use clap::{Parser, Subcommand};
use jiff::{Timestamp, civil::Date};
use tracing::{Subscriber, error, info, info_span};
use tracing_subscriber::fmt::MakeWriter;
use uuid::Uuid;

mod bar;
mod checks;
mod compare;
mod compare_levels;
mod compare_members;
mod config;
mod contributions;
mod delisted;
mod dividends;
mod events;
mod facts;
#[cfg(test)]
mod fake;
mod filings;
mod history;
mod holdings;
mod http;
mod levels;
mod members;
mod members_on;
mod merge;
mod news;
mod panel;
mod past;
mod portfolio;
mod prices;
mod published;
mod quotes;
mod raw;
mod raw_show;
mod securities;
mod sources;
mod splits;
mod store;
#[cfg(test)]
mod whole_day;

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
    /// Print who was in each index on a past day, one JSON line per member. It only reads.
    MembersOn {
        /// The day in New York, such as `2026-03-06`.
        day: Date,
    },
    /// Complete the last days of prices, one file a day. Safe to run at any time.
    Prices {
        #[arg(long, default_value_t = 5)]
        days: usize,
    },
    /// Compute the long series of index levels and rates.
    Levels,
    /// Compute what readers use from all daily prices, after completing the histories.
    Panel {
        /// How far back it goes, in calendar days.
        #[arg(long, default_value_t = 600)]
        days: i64,
    },
    /// Write the whole past of everything that somebody holds or watches, one file each. It needs the daily prices.
    Portfolio,
    /// Read the newest price of the same symbols, or of others for a reader on this machine.
    Quotes {
        /// A JSON list of symbols on this machine, instead of the portfolio's. Their quotes go to `out` and not to the store.
        #[arg(long, requires = "out")]
        names: Option<PathBuf>,
        /// The file for them. It is replaced whole.
        #[arg(long, requires = "names")]
        out: Option<PathBuf>,
    },
    /// Read the news of the last 24 hours, about the same symbols and by topic.
    News,
    /// Collect the numbers in the companies' filings, for those that filed something new.
    Filings,
    /// Collect what big holders reported to have at the end of a quarter, one file for each day of filings.
    Holdings {
        /// How far back it looks for days that we lack, in calendar days.
        #[arg(long, default_value_t = 30)]
        days: u16,
    },
    /// Print the table record that was in use at a moment, or the newest. It only reads.
    Published {
        /// The moment, such as `2026-03-06T21:00:00Z`. Without it, the newest record.
        #[arg(long)]
        at: Option<Timestamp>,
    },
    /// Say what differs between the newest table and another one with the same columns. It only reads.
    Compare {
        /// A Parquet file on this machine.
        table: PathBuf,
    },
    /// Compare index levels and rates with another collector's figures. It only reads.
    CompareLevels {
        /// A JSON file on this machine.
        file: PathBuf,
    },
    /// Compare index members, sectors and industries on the day in another collector's JSON file. It only reads.
    CompareMembers {
        /// A local JSON file with the date, both ticker lists and both classification maps.
        file: PathBuf,
    },
    /// Look for what no single run can see, such as a job that stopped. It only reads.
    Check,
    /// Show what a vendor sent on a day, or list each matching answer. It only reads.
    Raw {
        /// The day, such as `2026-03-06`.
        day: Date,
        /// Part of the address to match.
        #[arg(long)]
        url: String,
        /// List each match instead of printing the newest answer.
        #[arg(long)]
        list: bool,
    },
}

fn run(command: &Command, id: &str) -> Result<(), Box<dyn Error>> {
    let setup_error = |error: String| {
        if matches!(command.job, Job::CompareLevels { .. }) {
            "can't load comparison settings or open the store".to_owned()
        } else {
            error
        }
    };
    let config = config::Config::read(&command.config).map_err(setup_error)?;
    let store = store::Store::open(&config.store).map_err(setup_error)?;
    if let Job::Published { at } = &command.job {
        return published::run(&store, *at).map_err(Into::into);
    }
    if let Job::MembersOn { day } = &command.job {
        return members_on::run(&store, *day).map_err(Into::into);
    }
    if let Job::CompareLevels { file } = &command.job {
        return compare_levels::run(&store, &config.levels, file, id, io::stdout().lock()).map_err(Into::into);
    }
    if let Job::CompareMembers { file } = &command.job {
        return compare_members::run(&store, file).map_err(Into::into);
    }
    if let Job::Raw { day, url, list } = &command.job {
        return raw_show::run(&store, *day, url, *list).map_err(Into::into);
    }
    let now = Timestamp::now().in_tz("America/New_York")?;
    if let Job::Quotes {
        names: Some(names),
        out: Some(out),
    } = &command.job
    {
        let ask = http::Http::new();
        return quotes::now(&ask, &store, (names, out), now.timestamp(), now.date(), id).map_err(Into::into);
    }
    let portfolio = portfolio::Portfolio::read(&store, config.portfolio.as_ref())?;
    let mut others = portfolio::symbols(&store, &config.symbols)?;
    others.extend(portfolio.home.iter().cloned());
    let symbols = if matches!(command.job, Job::Members) {
        // Members joins the register and events before reading even the previous list.
        info!("start");
        members::Symbols::default()
    } else {
        let symbols = if matches!(command.job, Job::Check) {
            members::Symbols::lists(&store, others, now.date())?
        } else {
            members::Symbols::read(&store, others, now.date())?
        };
        info!(symbols = symbols.listed.len(), "start");
        symbols
    };
    let ask = raw::Recorder::new(http::Http::new())?;
    let contact = || -> Result<String, String> {
        config::key(config.sec_contact_env.as_ref())?.ok_or("the settings name no contact for the SEC".into())
    };
    let pasts = || past::Pasts {
        ask: &ask,
        store: &store,
        symbols: &symbols,
        levels: config.levels.keys().collect(),
        history_start: config.history_start,
        now: now.timestamp(),
        today: now.date(),
        run: id,
    };
    let done = match &command.job {
        Job::Members => members::collect(&ask, &store, &config.indexes, &config.same, now.timestamp(), id),
        Job::MembersOn { day } => members_on::run(&store, *day),
        Job::Prices { days } => {
            let prices = prices::Prices {
                ask: &ask,
                store: &store,
                symbols: &symbols,
                levels: &config.levels,
                polygon_key: config::key(config.polygon_key_env.as_ref())?,
                fred_key: config::key(config.fred_key_env.as_ref())?,
                start: config.history_start,
                now: now.clone(),
                run: id,
            };
            prices.collect(*days)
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
            let panel = panel::Panel {
                past: pasts(),
                days: *days,
            };
            panel.build()
        }
        Job::Portfolio => {
            let job = portfolio::Job {
                past: pasts(),
                portfolio: &portfolio,
            };
            job.collect()
        }
        Job::Quotes { .. } => quotes::collect(&ask, &store, &portfolio, now.timestamp(), now.date(), id),
        Job::News => {
            let key = config::key(config.polygon_key_env.as_ref())?;
            news::collect(
                &ask,
                &store,
                &portfolio,
                &config.news,
                key.as_deref(),
                now.timestamp(),
                id,
            )
        }
        Job::Filings => {
            let filings = filings::Filings {
                ask: &ask,
                store: &store,
                symbols: &symbols.listed,
                contact: contact()?,
                clock: &Timestamp::now,
                today: now.date(),
                run: id,
            };
            filings.collect()
        }
        Job::Holdings { days } => {
            let holdings = holdings::Holdings {
                ask: &ask,
                store: &store,
                contact: contact()?,
                now: now.timestamp(),
                today: now.date(),
                run: id,
            };
            holdings.collect(*days)
        }
        Job::Published { at } => published::run(&store, *at),
        Job::Raw { day, url, list } => raw_show::run(&store, *day, url, *list),
        Job::Compare { table } => compare::run(&store, table),
        Job::CompareLevels { file } => compare_levels::run(&store, &config.levels, file, id, io::stdout().lock()),
        Job::CompareMembers { file } => compare_members::run(&store, file),
        Job::Check => checks::run(&checks::Stored {
            files: Default::default(),
            store: &store,
            config: &config,
            listed: &symbols.listed,
            today: now.date(),
        }),
    };
    // A quote is replaced within minutes, and the evening has the day's prices.
    let kept = match command.job {
        Job::Quotes { .. } => Ok(()),
        _ => ask.save(&store, now.date(), id),
    };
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
    if matches!(
        &command.job,
        Job::Published { .. } | Job::MembersOn { .. } | Job::Raw { .. } | Job::CompareLevels { .. }
    ) {
        tracing::subscriber::with_default(json_log(io::stderr), || start(&command))
    } else {
        tracing::subscriber::with_default(json_log(io::stdout), || start(&command))
    }
}
