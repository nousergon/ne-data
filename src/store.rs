//! Where the files are: a folder or an S3 bucket. A file is replaced whole or not at all, and only
//! by a run that has read what it replaces. So two runs at once can't erase each other's work.

use std::{collections::BTreeMap, fs::File, path::PathBuf, sync::Mutex};

use bytes::Bytes;
use object_store::{Error, ObjectStore, ObjectStoreExt, PutMode, UpdateVersion, path::Path};
use serde::de::DeserializeOwned;
use tokio::runtime::{Builder, Runtime};
use url::Url;

pub struct Store {
    /// Only if it is a folder on this machine.
    folder: Option<PathBuf>,
    files: Box<dyn ObjectStore>,
    root: Path,
    runtime: Runtime,
    /// What each file was when we read it.
    versions: Mutex<BTreeMap<String, UpdateVersion>>,
}

impl Store {
    /// S3 finds its credentials and region in the environment or in the machine's role.
    pub fn open(address: &str) -> Result<Self, String> {
        let url = Url::parse(address).map_err(|e| format!("the store's address is wrong: {e}"))?;
        let settings = std::env::vars().filter(|(name, _)| name.starts_with("AWS_"));
        let settings = settings.map(|(name, value)| (name.to_ascii_lowercase(), value));
        let (files, root) =
            object_store::parse_url_opts(&url, settings).map_err(|e| format!("can't open the store: {e}"))?;
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            folder: url.to_file_path().ok(),
            files,
            root,
            runtime,
            versions: Mutex::default(),
        })
    }

    fn path(&self, name: &str) -> Path {
        name.split('/').fold(self.root.clone(), |path, part| path.join(part))
    }

    /// `None` when there is no such file.
    pub fn read(&self, name: &str) -> Result<Option<Bytes>, String> {
        let read = async {
            let found = self.files.get(&self.path(name)).await?;
            let version = UpdateVersion {
                e_tag: found.meta.e_tag.clone(),
                version: found.meta.version.clone(),
            };
            Ok((found.bytes().await?, version))
        };
        match self.runtime.block_on(read) {
            Ok((file, version)) => {
                self.remember(name, version);
                Ok(Some(file))
            }
            Err(Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(format!("can't read {name}: {e}")),
        }
    }

    /// `None` when there is no such file.
    pub fn read_json<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>, String> {
        self.read(name)?
            .map(|file| serde_json::from_slice(&file).map_err(|e| format!("can't read {name}: {e}")))
            .transpose()
    }

    fn remember(&self, name: &str, version: UpdateVersion) {
        if let Ok(mut versions) = self.versions.lock() {
            versions.insert(name.to_owned(), version);
        }
    }

    /// The names of the files in a folder, in order.
    pub fn list(&self, folder: &str) -> Result<Vec<String>, String> {
        let found = self
            .runtime
            .block_on(self.files.list_with_delimiter(Some(&self.path(folder))));
        let found = found.map_err(|e| format!("can't list {folder}: {e}"))?;
        let mut names: Vec<_> = found
            .objects
            .iter()
            .filter_map(|file| file.location.filename())
            .map(str::to_owned)
            .collect();
        names.sort();
        Ok(names)
    }

    /// Fails if the file is there and we haven't read it, or if it changed since we did.
    pub fn write(&self, name: &str, file: Bytes) -> Result<(), String> {
        let read = self
            .versions
            .lock()
            .ok()
            .and_then(|versions| versions.get(name).cloned());
        let path = self.path(name);
        // A folder can't compare and write in one step, so runs on this machine take turns.
        let folder = self.folder.as_ref().filter(|folder| folder.exists());
        let turn = folder.map(|folder| File::open(folder).and_then(|folder| folder.lock().map(|()| folder)));
        let _turn = turn.transpose().map_err(|e| format!("can't lock the store: {e}"))?;
        let write = async {
            let Some(read) = read else {
                return self.files.put_opts(&path, file.into(), PutMode::Create.into()).await;
            };
            match self
                .files
                .put_opts(&path, file.clone().into(), PutMode::Update(read.clone()).into())
                .await
            {
                Err(Error::NotImplemented { .. }) if self.files.head(&path).await?.e_tag == read.e_tag => {
                    self.files.put(&path, file.into()).await
                }
                Err(Error::NotImplemented { .. }) => Err(Error::Precondition {
                    path: name.into(),
                    source: "changed".into(),
                }),
                other => other,
            }
        };
        match self.runtime.block_on(write) {
            Ok(written) => {
                self.remember(name, written.into());
                Ok(())
            }
            Err(Error::AlreadyExists { .. } | Error::Precondition { .. }) => {
                Err(format!("another run changed {name}, so ours isn't saved: run it again"))
            }
            Err(e) => Err(format!("can't write {name}: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_runs_at_once_erase_each_others_work() {
        let folder = tempfile::tempdir().unwrap();
        let open = || Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let (first, second) = (open(), open());
        first.write("day", "one".into()).unwrap();
        second.write("day", "two".into()).unwrap_err();
        second.read("day").unwrap();
        first.write("day", "one, longer".into()).unwrap();
        second.write("day", "two".into()).unwrap_err();
        assert_eq!(first.read("day").unwrap().unwrap(), "one, longer");
    }

    #[test]
    fn a_broken_file_is_not_taken_for_a_missing_one() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        store.write("broken.json", "not json".into()).unwrap();
        let error = store.read_json::<serde_json::Value>("broken.json").unwrap_err();
        assert!(error.starts_with("can't read broken.json: "), "{error}");
        assert_eq!(store.read_json::<serde_json::Value>("absent.json").unwrap(), None);
    }
}
