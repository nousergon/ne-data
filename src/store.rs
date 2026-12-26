//! Where the files are: a folder or an S3 bucket. A file is replaced whole or not at all.

use bytes::Bytes;
use object_store::{ObjectStore, ObjectStoreExt, path::Path};
use tokio::runtime::{Builder, Runtime};
use url::Url;

pub struct Store {
    files: Box<dyn ObjectStore>,
    root: Path,
    runtime: Runtime,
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
        Ok(Self { files, root, runtime })
    }

    fn path(&self, name: &str) -> Path {
        name.split('/').fold(self.root.clone(), |path, part| path.join(part))
    }

    /// `None` when there is no such file.
    pub fn read(&self, name: &str) -> Result<Option<Bytes>, String> {
        let read = async { self.files.get(&self.path(name)).await?.bytes().await };
        match self.runtime.block_on(read) {
            Ok(file) => Ok(Some(file)),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(format!("can't read {name}: {e}")),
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

    pub fn write(&self, name: &str, file: Bytes) -> Result<(), String> {
        let write = self.runtime.block_on(self.files.put(&self.path(name), file.into()));
        write.map(drop).map_err(|e| format!("can't write {name}: {e}"))
    }
}
