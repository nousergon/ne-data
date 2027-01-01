//! The settings file. It names where a key is kept, never the key.

use std::{collections::BTreeMap, env, fs, path::Path};

use jiff::civil::Date;
use serde::Deserialize;
use url::Url;

use crate::news::Topics;

/// Each id to retire and the id that keeps its history.
pub type Same = BTreeMap<String, String>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// A folder as `file:///...`, or `s3://bucket/folder`.
    pub store: String,
    /// The file in the store with one symbol per line, for those that are in no index.
    pub symbols: String,
    /// The file in the store with one symbol per line, for those whose whole past a reader wants as it was traded.
    pub portfolio: Option<String>,
    #[serde(default)]
    pub indexes: BTreeMap<String, Index>,
    #[serde(default)]
    pub same: Same,
    #[serde(default)]
    pub levels: BTreeMap<String, Level>,
    #[serde(default)]
    pub news: Topics,
    /// How far back a new symbol's history goes.
    pub history_start: Date,
    pub polygon_key_env: Option<String>,
    pub fred_key_env: Option<String>,
    /// The variable with a name and an address, which the SEC wants from whoever asks.
    pub sec_contact_env: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Index {
    /// The daily holdings of a fund that follows it, as State Street publishes them.
    pub fund: Url,
    /// The source text of Wikipedia's list of its companies.
    pub sectors: Option<Url>,
}

/// The level of an index, or a rate, by what each source calls it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Level {
    pub old: Option<String>,
    pub yahoo: Option<String>,
    pub fred: Option<String>,
}

impl Config {
    pub fn read(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
        toml::from_str(&text).map_err(|e| format!("{}: {}", path.display(), e.message()))
    }
}

/// The key in the variable that the settings name. `None` when the settings name none, so the source isn't used.
pub fn key(variable: Option<&String>) -> Result<Option<String>, String> {
    let Some(name) = variable else { return Ok(None) };
    match env::var(name) {
        Ok(key) if !key.trim().is_empty() => Ok(Some(key.trim().to_owned())),
        _ => Err(format!("the variable {name} is empty")),
    }
}
