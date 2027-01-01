//! One whole day on an empty store, through every job and the checks that follow.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use arrow::{
        array::AsArray,
        datatypes::{Date32Type, Float64Type},
    };
    use jiff::{Timestamp, civil::Date};
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    use serde_json::{Value, json};

    use crate::{
        bar::numbered_day,
        checks::{self, Stored},
        config::{Config, Level},
        fake::{Answers, FRIDAY, Fake, MONDAY, THURSDAY, WEDNESDAY, opening, polygon_answer, yahoo_answer},
        http::{Ask, Fault},
        levels::Levels,
        members::Symbols,
        panel::{self, Panel},
        past::Pasts,
        portfolio::{self, Portfolio},
        prices::Prices,
        quotes,
        store::Store,
    };

    const STOCKS: [&str; 3] = ["AAA", "BBB", "CCC"];
    const SPLIT: &str = "AAA";
    const RATE: &str = "RATE";
    const DAYS: [Date; 4] = [WEDNESDAY, THURSDAY, FRIDAY, MONDAY];
    const CLOSES: [[f64; 3]; 4] = [
        [100.0, 20.0, 30.0],
        [104.0, 21.0, 31.0],
        [50.0, 22.0, 32.0],
        [52.0, 23.0, 33.0],
    ];

    fn closes(day: Date) -> Vec<(&'static str, f64)> {
        let Some(at) = DAYS.iter().position(|one| *one == day) else {
            return Vec::new();
        };
        STOCKS.iter().copied().zip(CLOSES[at]).collect()
    }

    fn stock(url: &str) -> Option<(&'static str, usize)> {
        STOCKS
            .iter()
            .enumerate()
            .find(|(_, symbol)| url.contains(&format!("/{symbol}?")))
            .map(|(at, symbol)| (*symbol, at))
    }

    fn evening() -> jiff::ZonedDateTime {
        MONDAY.at(19, 0, 0, 0).in_tz("America/New_York").unwrap()
    }

    fn pasts<'a>(
        ask: &'a dyn Ask,
        store: &'a Store,
        symbols: &'a Symbols,
        config: &'a Config,
        now: Timestamp,
        today: Date,
        run: &'a str,
    ) -> Pasts<'a> {
        Pasts {
            ask,
            store,
            symbols,
            levels: config.levels.keys().collect(),
            history_start: config.history_start,
            now,
            today,
            run,
        }
    }

    fn run_jobs(
        store: &Store,
        config: &Config,
        symbols: &Symbols,
        portfolio: &Portfolio,
        answers: &Answers,
        run: &str,
    ) -> [Result<(), String>; 5] {
        let ask = Fake(answers);
        let now = evening();
        let (at, today) = (now.timestamp(), now.date());
        let prices = Prices {
            ask: &ask,
            store,
            symbols,
            levels: &config.levels,
            polygon_key: Some(String::new()),
            fred_key: Some(String::new()),
            start: config.history_start,
            now,
            run,
        }
        .collect(5);
        let levels = Levels {
            ask: &ask,
            store,
            levels: &config.levels,
            fred_key: Some(String::new()),
            start: config.history_start,
            now: at,
            today,
            run,
        }
        .build();
        let panel = Panel {
            past: pasts(&ask, store, symbols, config, at, today, run),
            days: 600,
        }
        .build();
        let held = portfolio::Job {
            past: pasts(&ask, store, symbols, config, at, today, run),
            portfolio,
        }
        .collect();
        let quotes = quotes::collect(&ask, store, portfolio, at, today, run);
        [prices, levels, panel, held, quotes]
    }

    fn table_prices(store: &Store) -> Vec<(Date, String, [f64; 4])> {
        let (_, record) = panel::newest(store).unwrap().unwrap();
        let file = store.read(&record.prices).unwrap().unwrap();
        let reader = ParquetRecordBatchReaderBuilder::try_new(file).unwrap();
        let mut rows = Vec::new();
        for batch in reader.build().unwrap() {
            let batch = batch.unwrap();
            let days = batch
                .column_by_name("trading_day")
                .unwrap()
                .as_primitive::<Date32Type>();
            let tickers = batch.column_by_name("ticker").unwrap().as_string::<i32>();
            let prices: Vec<_> = ["open_raw", "high_raw", "low_raw", "close_raw"]
                .into_iter()
                .map(|name| batch.column_by_name(name).unwrap().as_primitive::<Float64Type>())
                .collect();
            for at in 0..batch.num_rows() {
                let values = [
                    prices[0].value(at),
                    prices[1].value(at),
                    prices[2].value(at),
                    prices[3].value(at),
                ];
                rows.push((
                    numbered_day(days.value(at)).unwrap(),
                    tickers.value(at).to_owned(),
                    values,
                ));
            }
        }
        rows.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        rows
    }

    #[test]
    fn a_whole_day_on_an_empty_store_fails_or_changes_its_prices_on_the_second_run() {
        let folder = tempfile::tempdir().unwrap();
        let address = format!("file://{}", folder.path().display());
        let store = Store::open(&address).unwrap();
        let config = Config {
            store: address,
            symbols: "symbols.txt".into(),
            portfolio: Some("portfolio.txt".into()),
            indexes: BTreeMap::new(),
            same: BTreeMap::new(),
            levels: BTreeMap::from([(
                RATE.to_owned(),
                Level {
                    old: None,
                    yahoo: None,
                    fred: Some(RATE.to_owned()),
                },
            )]),
            news: BTreeMap::new(),
            history_start: WEDNESDAY,
            polygon_key_env: None,
            fred_key_env: None,
            sec_contact_env: None,
        };
        let names = format!("{}\n{}\n{}\n", STOCKS[0], STOCKS[1], STOCKS[2]);
        store.write(&config.symbols, names.clone().into()).unwrap();
        store.write(config.portfolio.as_ref().unwrap(), names.into()).unwrap();
        let portfolio = Portfolio::read(&store, config.portfolio.as_ref()).unwrap();
        let mut others = portfolio::symbols(&store, &config.symbols).unwrap();
        others.extend(portfolio.home.iter().cloned());
        let symbols = Symbols::read(&store, others, MONDAY).unwrap();

        let answers = |url: &str| -> Result<Value, Fault> {
            if url.contains("series_id=") {
                let observations: Vec<_> = DAYS
                    .iter()
                    .enumerate()
                    .map(|(at, day)| json!({"date": day, "value": (10 + at).to_string()}))
                    .collect();
                return Ok(json!({"observations": observations}));
            }
            if url.contains("/v8/finance/chart/") {
                let Some((_, at)) = stock(url) else {
                    return Err(Fault::Failed(
                        "yahoo",
                        "asked about a symbol the test doesn't know".into(),
                    ));
                };
                let bars: Vec<(Date, f64)> = DAYS
                    .iter()
                    .enumerate()
                    .map(|(day, date)| (*date, CLOSES[day][at]))
                    .collect();
                let mut answer = yahoo_answer(&bars, json!({}));
                let meta = &mut answer["chart"]["result"][0]["meta"];
                meta["regularMarketPrice"] = json!(CLOSES[DAYS.len() - 1][at]);
                meta["regularMarketTime"] = json!(opening(MONDAY));
                meta["currency"] = json!("USD");
                return Ok(answer);
            }
            if url.contains("/v1/finance/search") {
                let quotes: Vec<_> = STOCKS
                    .into_iter()
                    .map(|symbol| {
                        json!({
                            "symbol": symbol,
                            "longname": format!("{symbol} Holdings"),
                            "quoteType": "EQUITY",
                            "sector": "Industrials",
                            "industry": "Machinery",
                        })
                    })
                    .collect();
                return Ok(json!({"quotes": quotes}));
            }
            if url.contains("v2/aggs/grouped/locale/us/market/stocks/") {
                let day = DAYS.into_iter().find(|day| url.contains(&format!("/{day}?")));
                let bars = day.map(closes).unwrap_or_default();
                return Ok(polygon_answer(&bars));
            }
            if url.contains("reference/splits") {
                return Ok(json!({"results": [{
                    "ticker": SPLIT,
                    "execution_date": FRIDAY,
                    "split_from": 1.0,
                    "split_to": 2.0,
                }]}));
            }
            if url.contains("v1/dividends") {
                return Ok(json!({"results": [{
                    "ticker": "ELSE",
                    "ex_dividend_date": FRIDAY,
                    "cash_amount": 0.1,
                    "currency": "USD",
                }]}));
            }
            if url.contains("reference/tickers") {
                return Ok(json!({"results": [{
                    "ticker": "GONE",
                    "delisted_utc": format!("{THURSDAY}T20:00:00Z"),
                    "name": "Gone Holdings",
                    "composite_figi": "FIGIGONE",
                }]}));
            }
            Err(Fault::Unknown("test"))
        };

        let first = run_jobs(&store, &config, &symbols, &portfolio, &answers, "first");
        assert_eq!(first, [Ok(()), Ok(()), Ok(()), Ok(()), Ok(())]);

        let stored = Stored {
            files: Default::default(),
            store: &store,
            config: &config,
            listed: &symbols.listed,
            today: MONDAY,
        };
        let checks = [
            ("freshness", checks::freshness::check(&stored)),
            ("levels", checks::levels::check(&stored)),
            ("missed_day", checks::missed_day::check(&stored)),
            ("missing", checks::missing::check(&stored)),
            ("portfolio", checks::portfolio::check(&stored)),
            ("register", checks::register::check(&stored)),
            ("splits", checks::splits::check(&stored)),
            ("strangers", checks::strangers::check(&stored)),
        ];
        for (name, problems) in checks {
            assert_eq!(problems, Ok(Vec::new()), "{name}");
        }

        let first_table = table_prices(&store);
        let split: Vec<_> = first_table
            .iter()
            .filter(|(_, ticker, _)| ticker == SPLIT)
            .map(|(day, _, prices)| (*day, prices[3]))
            .collect();
        assert_eq!(
            split,
            [(WEDNESDAY, 50.0), (THURSDAY, 52.0), (FRIDAY, 50.0), (MONDAY, 52.0),]
        );

        let second = run_jobs(&store, &config, &symbols, &portfolio, &answers, "second");
        assert_eq!(second, [Ok(()), Ok(()), Ok(()), Ok(()), Ok(())]);
        assert_eq!(table_prices(&store), first_table);
    }
}
