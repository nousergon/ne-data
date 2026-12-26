//! The news of the last day: about the stocks that somebody holds or watches, and by topic. It is chosen by fixed
//! rules, and no model reads it here.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, VecDeque},
};

use jiff::{Timestamp, ToSpan, civil::Date, tz::TimeZone};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use url::Url;

use crate::{
    http::{Ask, at_once},
    portfolio::{self, Portfolio},
    sources::{feed, polygon},
    store::Store,
};

const FILE: &str = "news.json";
/// Changes whenever a field does.
const VERSION: u32 = 1;
const PORTFOLIO: &str = "portfolio";
const HOURS: i64 = 24;
/// So many stories about the portfolio, and so many for each topic.
const STORIES: usize = 30;
const TOPIC: usize = 15;
/// A story about more stocks than this is a list, and only fills up.
const FEW: usize = 3;
/// An excerpt has at most so many letters.
const EXCERPT: usize = 600;
/// A source whose newest story is older than so many days has stopped, also if it still answers.
const SILENT: i64 = 7;
/// The run fails if a larger share of the symbols has no feed.
const TOLERATED: f64 = 0.05;

/// The addresses of the feeds, by topic and by the name of the source.
pub type Topics = BTreeMap<String, BTreeMap<String, Vec<Url>>>;

pub struct Article {
    pub title: String,
    pub source: String,
    pub published: Timestamp,
    pub excerpt: String,
    pub url: String,
    /// The stocks that it is about, as far as the source says.
    pub tickers: BTreeSet<String>,
}

#[derive(Serialize, Deserialize)]
struct Story {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    ticker: Option<String>,
    title: String,
    source: String,
    published: Timestamp,
    excerpt: String,
    url: String,
}

#[derive(Serialize, Deserialize)]
pub struct News {
    schema_version: u32,
    run: String,
    /// The day in UTC.
    pub date: Date,
    generated_at: Timestamp,
    /// The sources that didn't answer, since when.
    #[serde(default)]
    pub failing: BTreeMap<String, Date>,
    sections: BTreeMap<String, Vec<Story>>,
}

pub fn newest(store: &Store) -> Result<Option<News>, String> {
    let Some(file) = store.read(FILE)? else { return Ok(None) };
    let news = serde_json::from_slice(&file).map_err(|e| format!("can't read {FILE}: {e}"))?;
    Ok(Some(news))
}

pub fn collect(
    ask: &dyn Ask,
    store: &Store,
    portfolio: &Portfolio,
    topics: &Topics,
    polygon_key: Option<&str>,
    now: Timestamp,
    run: &str,
) -> Result<(), String> {
    let last = newest(store)?;
    let failing = last.as_ref().map(|news| news.failing.clone()).unwrap_or_default();
    let date = TimeZone::UTC.to_datetime(now).date();
    let first = |source: String| (source.clone(), failing.get(&source).copied().unwrap_or(date));
    let mut failing = BTreeMap::new();
    let since = now - HOURS.hours();
    let silent = now - (SILENT * 24).hours();
    let speaks = |found: &[Article]| found.iter().any(|article| article.published >= silent);
    let is_new = |article: &Article| (since..=now).contains(&article.published) && !article.title.is_empty();
    let mut problems = Vec::new();
    let mut sections = BTreeMap::new();

    let stocks = stocks(store, portfolio)?;
    let mut articles = Vec::new();
    if let Some(key) = polygon_key {
        match polygon::news(ask, key, since) {
            Ok(found) => {
                if !speaks(&found) {
                    failing.extend([first("Polygon".into())]);
                }
                articles.extend(found);
            }
            Err(fault) => {
                failing.extend([first("Polygon".into())]);
                problems.push(fault.to_string());
            }
        }
    }
    let mut failed = 0;
    let mut heard = Vec::new();
    for (symbol, answer) in at_once(&stocks, |symbol| (symbol.clone(), feed::yahoo(ask, symbol))) {
        match answer {
            Ok(found) => heard.extend(found),
            Err(fault) => {
                warn!(symbol, %fault, "no news");
                failed += 1;
            }
        }
    }
    let much = failed as f64 > stocks.len() as f64 * TOLERATED;
    if much || !stocks.is_empty() && !speaks(&heard) {
        failing.extend([first("Yahoo".into())]);
    }
    articles.extend(heard);
    if much {
        problems.push(format!("{failed} of {} symbols have no feed", stocks.len()));
    }
    articles.retain(is_new);
    let wanted: BTreeSet<&String> = stocks.iter().collect();
    sections.insert(PORTFOLIO.to_owned(), about(merged(articles), &wanted));

    for (topic, sources) in topics {
        let feeds: Vec<_> = sources
            .iter()
            .flat_map(|(source, addresses)| addresses.iter().map(move |address| (source, address)))
            .collect();
        let mut articles = Vec::new();
        let mut failed = 0;
        for ((source, _), answer) in at_once(&feeds, |one| (*one, feed::articles(ask, one.0, one.1))) {
            match answer {
                Ok(found) => {
                    if !speaks(&found) {
                        warn!(topic, source, "nothing new for days");
                        failing.extend([first(format!("{source} about {topic}"))]);
                    }
                    articles.extend(found);
                }
                Err(fault) => {
                    warn!(topic, source, %fault, "no news");
                    failing.extend([first(format!("{source} about {topic}"))]);
                    failed += 1;
                }
            }
        }
        if failed == feeds.len() {
            problems.push(format!("no feed about {topic} answered"));
        }
        articles.retain(is_new);
        let mut articles = merged(articles);
        articles.sort_by_key(|article| Reverse(article.published));
        let stories = articles.into_iter().take(TOPIC).map(|article| (None, article));
        sections.insert(topic.clone(), stories.map(story(topic)).collect());
    }

    let counts: BTreeMap<&String, usize> = sections.iter().map(|(name, stories)| (name, stories.len())).collect();
    info!(?counts, "news");
    let news = if sections.values().all(Vec::is_empty) {
        problems.push("there is no news at all, so the last stories stay".into());
        last.map(|last| News { failing, ..last })
    } else {
        Some(News {
            schema_version: VERSION,
            run: run.into(),
            date,
            generated_at: now,
            failing,
            sections,
        })
    };
    if let Some(news) = news {
        let file = serde_json::to_vec(&news).map_err(|e| e.to_string())?;
        store.write(FILE, file.into())?;
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

/// The symbols that can have news of their own. A fund's feed is about the market.
fn stocks(store: &Store, portfolio: &Portfolio) -> Result<Vec<String>, String> {
    let overview = portfolio::overview(store)?.unwrap_or_default();
    let kind = |symbol: &String| overview.symbols.get(symbol)?.details.kind.clone();
    let symbols = portfolio.home.iter().chain(&portfolio.abroad);
    let stocks = symbols.filter(|symbol| kind(symbol).is_none_or(|kind| kind == "EQUITY"));
    Ok(stocks.cloned().collect())
}

/// The same story from two sources, or about two stocks, is one: it has the same title or the same address.
fn merged(articles: Vec<Article>) -> Vec<Article> {
    let mut stories: Vec<Article> = Vec::new();
    let mut places: BTreeMap<String, usize> = BTreeMap::new();
    for article in articles {
        let title: String = article
            .title
            .to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect();
        let address = article.url.split(['?', '#']).next().unwrap_or_default().to_owned();
        let place = places.get(&title).or(places.get(&address)).copied();
        let place = match place {
            Some(place) => {
                let story = &mut stories[place];
                story.tickers.extend(article.tickers);
                story.published = story.published.min(article.published);
                if article.excerpt.len() > story.excerpt.len() {
                    story.excerpt = article.excerpt;
                }
                place
            }
            None => {
                stories.push(article);
                stories.len() - 1
            }
        };
        places.insert(title, place);
        places.insert(address, place);
    }
    stories
}

/// Takes turns among the stocks, so that one with much news doesn't crowd out the others. The stock with the most
/// news begins. Of each stock the newest story comes first, and lists of many stocks come last.
fn about(stories: Vec<Article>, wanted: &BTreeSet<&String>) -> Vec<Story> {
    let mut stories: Vec<Option<Article>> = stories.into_iter().map(Some).collect();
    let mut queues: BTreeMap<String, Vec<(bool, Reverse<Timestamp>, usize)>> = BTreeMap::new();
    for (at, story) in stories.iter().enumerate() {
        let Some(story) = story else { continue };
        for ticker in story.tickers.iter().filter(|ticker| wanted.contains(ticker)) {
            let rank = (story.tickers.len() > FEW, Reverse(story.published), at);
            queues.entry(ticker.clone()).or_default().push(rank);
        }
    }
    let mut turns: Vec<_> = queues.into_iter().collect();
    turns.sort_by_key(|(_, queue)| Reverse(queue.len()));
    let sorted = |(ticker, mut queue): (String, Vec<_>)| {
        queue.sort();
        (ticker, VecDeque::from(queue))
    };
    let mut turns: VecDeque<_> = turns.into_iter().map(sorted).collect();
    let mut chosen = Vec::new();
    while chosen.len() < STORIES {
        let Some((ticker, mut queue)) = turns.pop_front() else {
            break;
        };
        // Another stock may have had it already.
        let next = std::iter::from_fn(|| queue.pop_front()).find_map(|(_, _, at)| stories[at].take());
        if let Some(story) = next {
            chosen.push((Some(ticker.clone()), story));
            turns.push_back((ticker, queue));
        }
    }
    chosen.into_iter().map(story(PORTFOLIO)).collect()
}

fn story(section: &str) -> impl FnMut((Option<String>, Article)) -> Story {
    let mut number = 0;
    move |(ticker, article)| {
        number += 1;
        Story {
            id: format!("{section}-{number}"),
            ticker,
            title: article.title,
            source: article.source,
            published: article.published,
            excerpt: article.excerpt.chars().take(EXCERPT).collect(),
            url: article.url,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{fake::*, http::Fault};

    const NOW: &str = "2026-03-06T12:00:00Z";

    fn article(title: &str, hour: i8, tickers: &[&str]) -> Article {
        Article {
            title: title.into(),
            source: String::new(),
            published: FRIDAY.at(hour, 0, 0, 0).in_tz("UTC").unwrap().timestamp(),
            excerpt: String::new(),
            url: format!("https://example.com/{title}?from=feed"),
            tickers: tickers.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn a_stock_with_much_news_crowds_out_the_others() {
        let mut articles: Vec<_> = (0..20).map(|n| article(&format!("loud {n}"), 9, &["LOUD"])).collect();
        articles.extend((0..20).map(|n| article(&format!("Loud, {n}!"), 9, &["ALSO"])));
        articles.push(article("a list", 11, &["A", "B", "C", "CALM"]));
        articles.push(article("calm", 1, &["CALM"]));
        articles.push(article("nobody's", 1, &["OTHER"]));
        let wanted = ["ALSO", "CALM", "LOUD"].map(str::to_owned);
        let chosen = about(merged(articles), &wanted.iter().collect());
        let chosen: Vec<_> = chosen.iter().map(|story| story.title.as_str()).collect();
        assert_eq!(chosen.len(), 22);
        assert_eq!(chosen[2], "calm");
    }

    #[test]
    fn one_feed_that_is_down_stops_the_news() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let portfolio = Portfolio {
            home: ["AAA".to_owned()].into(),
            ..Portfolio::default()
        };
        let feed = |title: &str, day: &str| {
            json!(format!(
                "<rss version=\"2.0\"><channel><title>x</title><item><title>{title} &amp;amp; more</title>\
                 <link>https://example.com/a</link><description>&lt;p&gt;One &lt;b&gt;word&lt;/b&gt;&lt;/p&gt;</description>\
                 <pubDate>{day}</pubDate></item></channel></rss>"
            ))
        };
        let answers = |url: &str| -> Result<Value, Fault> {
            match url {
                _ if url.contains("yahoo") => Ok(feed("new", "Fri, 06 Mar 2026 11:00:00 GMT")),
                _ if url.contains("dead") => Ok(feed("dead", "Mon, 02 Feb 2026 11:00:00 GMT")),
                _ if url.contains("old") => Ok(feed("old", "Mon, 02 Mar 2026 11:00:00 GMT")),
                _ => Err(Fault::Failed("test", "is down".into())),
            }
        };
        let topics = json!({"tech": {"Dead": ["https://dead.example"], "One": ["https://old.example"], "Two": ["https://down.example"]}});
        let topics: Topics = serde_json::from_value(topics).unwrap();
        let now = NOW.parse().unwrap();
        collect(&Fake(&answers), &store, &portfolio, &topics, None, now, "test").unwrap();
        let news = newest(&store).unwrap().unwrap();
        assert_eq!((news.date, news.sections["tech"].len()), (FRIDAY, 0));
        assert_eq!(
            news.failing,
            ["Dead about tech", "Two about tech"]
                .map(|source| (source.to_owned(), FRIDAY))
                .into()
        );
        let story = &news.sections[PORTFOLIO][0];
        assert_eq!(
            (story.title.as_str(), story.excerpt.as_str()),
            ("new & more", "One word")
        );
        assert_eq!(story.ticker.as_deref(), Some("AAA"));

        // Everything is down: the stories stay, and so does the day since when.
        let down = |_: &str| Err(Fault::Failed("test", "is down".into()));
        let later = now + 24.hours();
        assert!(collect(&Fake(&down), &store, &portfolio, &topics, None, later, "test").is_err());
        let news = newest(&store).unwrap().unwrap();
        assert_eq!((news.date, news.sections[PORTFOLIO].len()), (FRIDAY, 1));
        assert_eq!((news.failing["Two about tech"], news.failing.len()), (FRIDAY, 4));
    }
}
