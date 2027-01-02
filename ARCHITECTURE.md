# Architecture

One row per module. A new module adds its row.

| Module | The one thing it owns |
| --- | --- |
| `src/main.rs` | The commands, one JSON log line per key step with the run id, and exit 1 on failure |
| `src/config.rs` | The settings file, and finding a key without storing it |
| `src/members.rs` | Who is on our list, who joined or left, and when a list is broken |
| `src/members_on.rs` | Choosing the last list by the UTC time in its filename and the end of the requested day in New York |
| `src/securities.rs` | Our own id for each security, and the tickers, identifiers and companies it had, with dates |
| `src/prices.rs` | The job that completes the last days of prices, and when a day is good enough |
| `src/merge.rs` | Which of two prices for the same symbol and day we keep |
| `src/history.rs` | A symbol's past from before we collected it: when to fetch it, and how to correct it with the splits known now |
| `src/splits.rs` | The list of splits, and whether one really happened |
| `src/dividends.rs` | Every dividend on the market, when it is owed and paid, and for which days we have them all |
| `src/delisted.rs` | Which stocks left the exchange and when, and for which days we have them all |
| `src/events.rs` | The dividends and splits that Polygon lacks, in Yahoo's words, and which of them count |
| `src/levels.rs` | The long series of index levels and rates |
| `src/panel.rs` | The table that readers use: dividends taken out, what looks wrong in it, and whether it is good enough to publish |
| `src/past.rs` | Every symbol's whole past, in the shares of its last day |
| `src/contributions.rs` | How much each member moved its index |
| `src/portfolio.rs` | The job and the files for those who hold a security: its past as it was traded, and exchange rates |
| `src/quotes.rs` | The newest price of the same securities for the store, or printed for a list of names |
| `src/news.rs` | The job for the news: which stories are the same, and which ones to take |
| `src/filings.rs` | The job that keeps companies' filings complete: who filed something new, and what the SEC's collection lacks |
| `src/facts.rs` | The file with every number that a company filed, and when it was known |
| `src/holdings.rs` | The job and the files with the reports of big holders |
| `src/compare.rs` | What differs between the newest table and another one |
| `src/compare_levels.rs` | What differs between our levels and another collector's weekly figures |
| `src/compare_members.rs` | Matching symbols per index against the list chosen by `members_on` and reporting membership, sector and industry differences |
| `src/report.rs` | The morning's record for a console and the findings to follow up: the checks, the comparison and the day's runs from the journal |
| `src/published.rs` | Which table readers had at a past moment |
| `src/checks/` | What no single run can see, such as a job that stopped. One file per check. Evidence for a finding comes from the store |
| `src/bar.rs` | One symbol's day, and the file that holds many of them |
| `src/sources/` | One file per vendor: its address, and its answer as what we keep. `sec.rs` asks, and `xbrl.rs` and `thirteen_f.rs` read its two kinds of files |
| `src/raw.rs` | Keeping every vendor's answer as it came, unless the vendor itself keeps it for ever |
| `src/raw_show.rs` | Showing what a vendor sent on a day: the newest matching answer, or each match |
| `src/http.rs` | Asking, trying again, and errors that can't hold a key |
| `src/fake.rs` | The internet, for tests |
| `src/store.rs` | Reading and replacing files in a folder or in S3, and refusing to overwrite another run's work |

Prices are stored as traded, splits are a list of their own, and the table for readers is computed from both. The usual alternative, storing prices already adjusted, means rewriting every old file at each split, and that is where wrong prices come from.
