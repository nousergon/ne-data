# ne-data

Collects daily market data into plain [Parquet](https://parquet.apache.org) files, in a folder or an S3 bucket. Any tool can read them.

**Status: being built.** It collects index members, daily prices, company filings, the reports of big holders and news, and computes one table from the prices.

## How it works

- **Who is in an index**: `members/2026-03-06T221500Z.json`, read anew every day, with sector, industry and weight. Prices follow it: a new member has its whole past the same day, and one that left keeps its files. No list is ever written over.
- **Who was in an index on a past day**: `members-on 2026-03-06` reads only the last list written by the end of that day in New York and prints one JSON line per member.
- **A stock is more than its ticker.** Tickers change, and are used again by other companies. `securities.json` gives each stock an id of our own, with the dates of its tickers and of its outside identifiers. If two ids turn out to be the same security, put `"NEW" = "OLD"` under `[same]` in the settings. Before reading the lists, `members` gives `OLD` the tickers, identifiers and companies of `NEW` and retires `NEW` for good. Whoever reads `events.json` gives what `NEW` has there to `OLD`, whose own entry wins on days both have one, and the next table asks again for the longer past. Both price histories are read in place. The right id must exist, no id can be on both sides, and different tickers starting on the same day stop the join.
- **One file per day**: `prices/2026-03-06.parquet`, one row per symbol. It holds the prices as they were traded that day. A later split changes nothing in it.
- **Each file says what is wrong with it.** The metadata entry `collector` names the symbols that are missing and those on which two sources disagree. Nothing is ever filled in with another day's number.
- **A new symbol gets its past once**: `history/{id}/{day}.parquet`, from Yahoo. A day that we had is never lost to a newer answer. When a symbol leaves your list, all its files stay.
- **One list of splits**: `splits.json`, by Polygon, also those of the next two weeks. `by_symbol` has each split under its symbol and the first day after it: a price from before that day times `from` ÷ `to` is one of that day. Polygon also writes a spin-off this way, such as 1000 to 1226, and then nobody's number of shares changes. `through` is the day of the last answer that we took. A failed one, or one that suddenly lacks many, leaves it where it was. A split that the prices don't show is named and not applied.
- **Dividends** are Polygon's: `dividends.parquet`, every one on the market since we began, with the days on which it is owed and paid. The daily files don't repeat them, so one that comes late changes nothing but the table.
- **Which stocks left the exchange**: `delisted.json`, by Polygon. For each symbol it lists every day on which it left, with its name and FIGI; a ticker can come back and leave again. `through` is the day of the last whole answer: from the first day we asked up to it, a symbol that isn't there didn't leave. A failed answer changes nothing and leaves `through` where it was.
- **What Polygon lacks comes from Yahoo**: `events.json`. Polygon has no dividends of share classes such as `BF-B` and of mutual funds, and it misses some spin-offs. A split that only Yahoo names counts if the prices of both prove it.
- **An old price can be another company's.** If nobody had a ticker for five trading days in a row, Polygon's prices from before that aren't used, because another company had it then.
- **Readers get a computed table**: every symbol over the last 600 days, with splits and dividends taken out. It is made anew each time, so there is nothing to repair. A second file lists each adjustment.
- **Only good tables are published.** A finished table gets the next numbered record in `panel/published/`. The record with the highest number names the files to read. If too much is missing there is no new record, and readers keep the last good table. Tables and records are never changed, so you can always see what was in use at some moment. `published --at 2026-03-06T21:00:00Z` prints that record; without `--at` it prints the newest.
- **Every answer is kept**: `raw/{day}/{run}.parquet` has what each vendor sent, untouched, and when. `raw 2026-03-06 --url ABC` prints the newest matching answer, and `--list` lists each match.
- **Two runs at once are safe.** A file is saved only if nobody changed it since it was read.
- **Index levels and rates**, such as the VIX: `levels.parquet`, each as one long series.
- **For those who hold a stock**: name a list of symbols as `portfolio`, and each gets a file with its whole past as it was traded, with splits and dividends beside it. Exchange rates are kept the same way. Symbols from other countries are welcome here, such as `NESN.SW`. `quotes` reads the newest price of each. `quotes --names LIST` prints them for a JSON file with a list of other symbols, in the layout of `quotes.json`.
- **News** of the last 24 hours: `news.json`. Up to 30 stories about the stocks of the portfolio, taking turns so that one stock can't crowd out the others, and up to 15 for each topic whose feeds you name. It names the sources that are down. No model chooses.
- **Company filings**: `filings/{company}.parquet` has every number that a company filed with the SEC. Each has the time at which the SEC took it in, and the time at which we first saw it. A correction is a new row, so you can always ask what was known at some moment. If the SEC's own collection lacks a report, its numbers come from the report itself.
- **Big holders** (form 13F): `holdings/{day}.parquet` has all reports of a day, with all holders and all papers. `holdings.json` has each day for which the SEC has a list, and `failed` if we couldn't load it yet. A weekday between `since` and the newest day that isn't there is one on which the SEC was closed.
- **One command, at any time.** `prices` completes the last five weekdays, and for 30 days every day that still lacks something. In the evening it adds today from Yahoo. The next morning it replaces that with the settled prices from Polygon and FRED, which always win. If a settled price is corrected later, the newest one counts, and `check` names one that moved by more than 5%. If neither has a price, there is no row, and the file names the symbol. A run that failed is repaired by the next one.
- **One symbol can't stop the others.** A stock can join or leave the list at any time. What was collected stays.

## Use

This is new, and its first store isn't in use yet. Until version 1 a layout can still change, and then you collect into an empty store.

Needs [rustup](https://rustup.rs) and `make`.

1. Copy `collector.example.toml` to `collector.toml`, and set the folder.
2. Put symbols that are in no index in `symbols.txt` in that folder.
3. `cargo run --release -- members`, then `cargo run --release -- prices`, then `cargo run --release -- panel` and `cargo run --release -- levels`
4. For a portfolio: name the list in the settings, then `cargo run --release -- portfolio` after `prices`, and `cargo run --release -- quotes` as often as you like.
5. For the news: name some public feeds in the settings, then `cargo run --release -- news`.
6. For the SEC: `cargo run --release -- filings` and `cargo run --release -- holdings`. The first run of each takes some minutes. The SEC wants your name and address with each request, so set `sec_contact_env`.

They log one JSON line per step, and exit with 1 if a source is down or more than 5% of the symbols have no price or no history. If the list of an index can't be had, its last one stays in use.

One folder is for one exchange calendar: a day without any price counts as a holiday for all symbols.

`cargo run --release -- check` looks for what no single run can see, and exits with 1 if it finds something. It only reads:

- `filings`: the SEC's lists don't come any more, the numbers of a report or a whole company are late, a symbol is of no company or fund that the SEC knows, or a company on your list hasn't reported for 130 days (400 if it reports from abroad).
- `holdings`: the reports of big holders don't come any more, or some of a day are missing.
- `freshness`: the newest table is older than the last weekday, or its last day is older than the last two.
- `splits`: the list of splits is older than five days, or a split that the prices don't show is named after five days, and forgotten after sixty.
- `delisted`: the list of delisted stocks is older than five days.
- `corrected`: in the last five days a settled price was replaced by one more than 5% away.
- `levels`: a configured index level or rate has no rows in `levels.parquet`, or its newest day is more than five weekdays old.
- `members`: the list of an index is empty, more than five weekdays old, or its weights don't add up.
- `portfolio`: something on your list has had no price for seven days, the newest quotes stopped before 16:00 in New York on the last weekday, or the job stopped.
- `news`: there is none from today or yesterday.
- `missing`: a symbol on your list has had no price for three days.
- `missed_day`: a weekday between the first and last price files has no price file, but more than half the configured levels have a value for it.
- `register`: two securities have the same newest ticker since the same day, or share an identifier.
- `strangers`: Polygon's prices of a stock are another company's than Yahoo's.

For a console, `ne-data report --to DEST --journal FILE [--old TABLE]` runs the checks, and the comparison below when it has another collector's table, and writes the morning's record to `DEST` (a folder or `s3://bucket/folder`): `latest.json`, a copy at `days/<day>/<HHMMSS>.json` in New York time, and `findings.json` with each finding's check, stock and day for whoever follows them up. `FILE` is `journalctl --output=json --output-fields=MESSAGE,UNIT,INVOCATION_ID,_SYSTEMD_INVOCATION_ID,JOB_TYPE,JOB_RESULT` of the `ne-data@` units since the morning before. Runs that ended between 08:00 yesterday and 08:00 today in New York add up in the record's `day` row, so a second report on a day counts the same runs. A figure that no run said is `null`. The record asks for attention when a check found something, when nothing was compared, or when the findings couldn't be written, and then the command fails after writing it.

Run `ne-data compare-members FILE` to compare another collector's JSON file with the list that `members-on` reads for its `date` (YYYY-MM-DD). Supply `sp500_tickers` and `sp400_tickers` as arrays of symbols, and `sector_map` and `sub_industry_map` as maps from symbol to text. The command only reads and asks no vendor.

It treats dots and hyphens alike in symbols. For each index it logs `member differs` for each membership, sector or industry difference. Both maps are required. A missing or blank classification for a shared member counts as a difference and appears as `unknown`. The `members compared` line counts fully matching memberships in `same` and difference lines in `differs`.

If you have such a table from elsewhere, `cargo run --release -- compare FILE` names each symbol whose prices or volumes differ. If closing prices stay within half a cent on every shared day, it reports `rounding`. Otherwise, when the newest prices agree and our applied adjustments explain every step in the price ratio, it names the dividends or splits `they lack` or have at an `other size`. It reports `other size` only when the adjustment falls on the later of the two shared days and our table has no price between them. `other size` is only a hint, not proof, so a symbol with it still counts in `unexplained`; only `rounding` and `they lack` without any `other size` take a symbol out. The `unexplained` count on the `compared` line includes symbols with unexplained closing prices and symbols found in only one table. An extra day alone does not count.

To compare index levels and rates, give `cargo run --release -- compare-levels FILE` a JSON object such as `{"fetched_at":"2028-03-04T12:00:00Z","zqvol":15.70}`. For each entry in `[levels]` with an `old` name, such as `ZQVOL = { yahoo = "^ZQVOL", old = "zqvol" }`, it takes that level's last close in `levels.parquet` on or before the New York date of the RFC 3339 timestamp. It prints a `level differs` JSON line for each gap over 0.005 or missing value (`null`), then a `levels compared` line counting `same`, `differs` and `not_compared` (entries without `old`). If no level has an `old` name, the command reports the counts and exits with an error.

Daily files, histories and levels:

| Column | |
| --- | --- |
| `day`, `symbol` | |
| `open`, `high`, `low`, `close`, `vwap` | As traded, in the currency of the exchange. A money market fund has only a `close` |
| `volume` | Shares |
| `dividend` | Only in histories. For each share. Who buys on this day or later doesn't get it |
| `source` | `yahoo` is an evening price, `polygon` and `fred` are settled |

A history holds what Yahoo said. The table corrects it with the splits that are known by then.

Dividends, one row for each:

| Column | |
| --- | --- |
| `day` | Who buys on this day or later doesn't get it |
| `symbol`, `amount` | For each share |
| `currency`, `kind` | Such as `USD`, and `recurring` or `special` |
| `declared` | |
| `record` | Who holds the stock at the end of this day gets it |
| `paid` | The money comes on this day. Now and then that is before `day` |
| `id` | Polygon's |

The metadata entry `collector` says for which values of `day` the list is whole: from `since` to `through`. Outside of them a missing row means nothing. If Polygon doesn't answer, or its list suddenly lacks many, `through` stays where it was, and nothing is taken back. What is older than fifty days is never taken back, only corrected. An empty field is one that Polygon left empty. It lacks the dividends of share classes such as `BF-B` and of mutual funds. For those `events.json` has the amount, but not the day of payment.

The table:

| Column | |
| --- | --- |
| `trading_day`, `id` | |
| `ticker` | Its newest one, on all days |
| `open_raw`, `high_raw`, `low_raw`, `close_raw` | In the shares of the last day, as if each dividend had been invested in the same stock |
| `volume_raw` | In the shares of the last day |
| `dividends` | Divide a price by it to put the dividends back |
| `source` | `yahoo` is an evening price or from the past, `polygon` is settled |
| `listed` | Whether the symbol is on your list today |

A new dividend may be missing after `dividends_through` in the metadata entry `collector`. If the last prices are from more than four days after it, no table is made.

The adjustments, `{run}-adjustments.parquet`:

| Column | |
| --- | --- |
| `ticker` | |
| `day` | |
| `kind` | `split` or `dividend` |
| `price` | Multiply all earlier prices by it |
| `volume` | Multiply all earlier volumes by it |
| `state` | `applied` is in the table, `unseen` is a split that the prices don't show, and `withdrawn` is one that a vendor took back |

Only an `applied` row is used: multiply all prices earlier than `day` by `price`, and all volumes earlier than `day` by `volume`.

`{run}-contributions.parquet` beside it says how much each member moved its index on the last day: `weight` at the close before, `return` without dividends, and `contribution`, all as fractions.

Portfolio, one file for each symbol in `portfolio/` and for each currency in `rates/`:

| Column | |
| --- | --- |
| `day` | The exchange's own day |
| `close` | As it was traded, in the currency that the file names in its metadata. Pence are pounds here. A rate is in dollars |
| `high`, `low` | As they were traded, in the same currency. Empty where a source has none |
| `volume` | Shares traded. Empty where a source has none |
| `dividend` | For each share, no longer paid to those who buy from this day on |
| `split` | So many shares one became that day |
| `spin_off` | A part of the company went its own way that day, and the price fell by so many times. The number of shares stayed |
| `source` | `polygon` is settled |

What one day brought, with dividends, is `(close + dividend) × split × spin_off ÷ the close before − 1`, where an empty field counts as nothing or as 1. A dividend is for each share of its own day, so after a split on that day. An invented example: a stock closes at 100. The next day one share becomes two, each pays 0.50, and it closes at 51. That is `(51 + 0.50) × 2 ÷ 100 − 1`, or 3%.

If a symbol got nothing new, its `problem` in `portfolio.json` says why, and `failing` since when. A day without a price has no row, and one that comes late is added to its own day. `portfolio.json` has the name, kind, sector, currency and last day of each symbol. In `quotes.json`, `previous` is the close of `previous_day` in the shares of today, and `at` is the time of the price: compare it with your clock, because an exchange can be closed.

We keep the quote in `quotes.json` and mark it with `"suspect": true` if either check finds a large move.

- `last` is more than 40% away from `previous`.
- `previous` is less than half or more than twice the close for `previous_day` in the symbol's file in `portfolio/`. The file has the price as it was traded, so we adjust it for splits Yahoo reports after `previous_day` through the day of the quote.

Only the first check applies if the file or the day's row is missing, the file can't be read, or the currencies aren't both known and the same. An unreadable file gets one warning naming the symbol. Unmarked quotes omit the field. The `quotes` log line counts marked quotes under `suspect`.

Company filings, one row for each number in each filing:

| Column | |
| --- | --- |
| `concept`, `unit` | Such as `us-gaap:Assets` and `USD` |
| `start`, `end` | What the number is about. A balance has no `start` |
| `value` | |
| `accession`, `form` | The filing |
| `year`, `period` | What the filing is about. The number can be of an earlier year |
| `filed` | The SEC's date. After half past five in the evening it is the next day |
| `accepted` | The minute in which the SEC took it in |
| `seen` | When we first had it |

`securities.json` says which company a stock belongs to. Two share classes have the same one.

Big holders, one row for each paper in each report:

| Column | |
| --- | --- |
| `holders` | The SEC's number of the holder, or of several who report together |
| `accession`, `form` | The report |
| `amendment` | `RESTATEMENT` replaces the holder's report for the quarter, `NEW HOLDINGS` adds to it |
| `period` | The last day of the quarter |
| `filed`, `accepted` | As above. It can be 45 days after the quarter or later |
| `cusip`, `kind` | The paper, and whether `amount` counts shares (`SH`) or a bond's dollars (`PRN`) |
| `option` | `Put` or `Call`. Then nobody holds the shares |
| `amount`, `value` | `value` is in dollars |

Yahoo offers no official service, and an index's list belongs to its owner. Check each vendor's terms before you use or publish its data.

`make check` runs what CI runs. [ARCHITECTURE.md](ARCHITECTURE.md) says what each module owns.
