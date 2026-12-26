//! News feeds in RSS or Atom.

use std::io::Cursor;

use bytes::Bytes;
use url::Url;

use crate::{
    http::{Ask, Fault, Key},
    news::Article,
};

const NAME: &str = "a news feed";

/// What a feed has, without what it doesn't date.
pub fn articles(ask: &dyn Ask, source: &str, address: &Url) -> Result<Vec<Article>, Fault> {
    read(ask.get(NAME, address.as_str(), Key::InAddress)?, source)
}

fn read(file: Bytes, source: &str) -> Result<Vec<Article>, Fault> {
    let feed = feed_rs::parser::parse(Cursor::new(file))
        .map_err(|_| Fault::Failed(NAME, format!("({source}) sent something we can't read")))?;
    let article = |entry: feed_rs::model::Entry| {
        let published = entry.published.or(entry.updated)?;
        let summary = entry.summary.map(|text| text.content);
        let summary = summary.or(entry.content.and_then(|content| content.body));
        Some(Article {
            title: plain(&entry.title?.content),
            source: source.to_owned(),
            published: published.timestamp(),
            excerpt: summary.map(|text| plain(&text)).unwrap_or_default(),
            url: entry.links.into_iter().next()?.href,
            tickers: Default::default(),
        })
    };
    Ok(feed.entries.into_iter().filter_map(article).collect())
}

/// What Yahoo has about one symbol.
pub fn yahoo(ask: &dyn Ask, symbol: &str) -> Result<Vec<Article>, Fault> {
    let address = Url::parse_with_params(
        "https://feeds.finance.yahoo.com/rss/2.0/headline",
        [("s", symbol), ("region", "US"), ("lang", "en-US")],
    );
    let address = address.map_err(|_| Fault::Failed(NAME, "has no address".into()))?;
    let mut articles = read(ask.get(NAME, address.as_str(), Key::None)?, "Yahoo Finance")?;
    for article in &mut articles {
        article.tickers.insert(symbol.to_owned());
    }
    Ok(articles)
}

/// The text of a piece of HTML.
fn plain(html: &str) -> String {
    let mut text = String::new();
    let mut parts = html.split('<');
    text.push_str(parts.next().unwrap_or_default());
    for part in parts {
        text.push(' ');
        // A `<` that no `>` follows is one that was meant.
        text.push_str(part.split_once('>').map_or(part, |(_, after)| after));
    }
    let text = quick_xml::escape::unescape(&text).map_or(text.clone(), Into::into);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
