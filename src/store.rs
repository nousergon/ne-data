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
        let settings = std::env::vars().filter(|(name, _)| name.starts_with("AWS_"));
        Self::open_with(
            address,
            settings.map(|(name, value)| (name.to_ascii_lowercase(), value)),
        )
    }

    fn open_with(address: &str, settings: impl IntoIterator<Item = (String, String)>) -> Result<Self, String> {
        let url = Url::parse(address).map_err(|e| format!("the store's address is wrong: {e}"))?;
        let (files, root) =
            object_store::parse_url_opts(&url, settings).map_err(|e| format!("can't open the store: {e}"))?;
        // Its own thread notices when S3 closes a connection while a job is busy elsewhere. Without one, the next
        // request goes out on a dead connection.
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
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

    async fn get(&self, path: &Path) -> Result<(Bytes, UpdateVersion), Error> {
        let found = self.files.get(path).await?;
        let version = UpdateVersion {
            e_tag: found.meta.e_tag.clone(),
            version: found.meta.version.clone(),
        };
        Ok((found.bytes().await?, version))
    }

    /// Only over the version that we `read`, or where nothing is.
    async fn put(&self, path: &Path, file: &Bytes, read: Option<&UpdateVersion>) -> Result<UpdateVersion, Error> {
        let mode = read.map_or(PutMode::Create, |read| PutMode::Update(read.clone()));
        let written = match (self.files.put_opts(path, file.clone().into(), mode.into()).await, read) {
            // A folder can't compare by itself.
            (Err(Error::NotImplemented { .. }), Some(read)) => match self.files.head(path).await {
                Ok(there) if there.e_tag == read.e_tag => self.files.put(path, file.clone().into()).await?,
                Ok(_) | Err(Error::NotFound { .. }) => {
                    return Err(Error::Precondition {
                        path: path.to_string(),
                        source: "changed".into(),
                    });
                }
                Err(e) => return Err(e),
            },
            (other, _) => other?,
        };
        Ok(written.into())
    }

    /// `None` when there is no such file.
    pub fn read(&self, name: &str) -> Result<Option<Bytes>, String> {
        match self.runtime.block_on(self.get(&self.path(name))) {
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
            let mut written = self.put(&path, &file, read.as_ref()).await;
            if let Err(Error::Generic { .. }) = &written {
                tracing::warn!(name, "nobody knows whether the store has the file, so it goes again");
                written = self.put(&path, &file, read.as_ref()).await;
            }
            // What is in the way may be our own file, from a try whose answer got lost.
            if let Err(Error::AlreadyExists { .. } | Error::Precondition { .. }) = &written {
                match self.get(&path).await {
                    Ok((there, version)) if there == file => return Ok(version),
                    Ok(_) | Err(Error::NotFound { .. }) => {}
                    Err(e) => return Err(e),
                }
            }
            written
        };
        match self.runtime.block_on(write) {
            Ok(written) => {
                self.remember(name, written);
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
    use std::{
        io::{Read as _, Write as _},
        net::TcpListener,
        slice, thread,
    };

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
        std::fs::remove_file(folder.path().join("day")).unwrap();
        let error = first.write("day", "one, again".into()).unwrap_err();
        assert!(error.starts_with("another run changed day"), "{error}");
    }

    /// An S3 that keeps the file of the first request, or `other` in its place, and then hangs up without an answer.
    /// If it is `rude`, it does so before it has read everything, and the writer's connection is reset.
    fn forgetful(other: Option<&'static str>, rude: bool) -> Store {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", server.local_addr().unwrap());
        thread::spawn(move || {
            let mut kept: Option<Vec<u8>> = None;
            for connection in server.incoming() {
                let mut connection = connection.unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    connection.read_exact(&mut byte).unwrap();
                    head.extend(byte);
                }
                let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
                let length = head.split_once("content-length: ").map_or("0", |(_, rest)| rest);
                let length: usize = length.lines().next().unwrap().parse().unwrap();
                let mut body = vec![0; length];
                if let (None, Some((last, body))) = (&kept, body.split_last_mut())
                    && rude
                {
                    connection.read_exact(body).unwrap();
                    connection.peek(slice::from_mut(last)).unwrap();
                } else {
                    connection.read_exact(&mut body).unwrap();
                }
                let (status, answer) = match &kept {
                    None => {
                        kept = Some(other.map_or(body, |other| other.into()));
                        continue;
                    }
                    Some(kept) if head.starts_with("get") => ("200 OK", kept.as_slice()),
                    Some(_) => ("412 Precondition Failed", b"".as_slice()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nETag: \"1\"\r\nLast-Modified: Fri, 06 Mar 2026 12:00:00 GMT\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    answer.len()
                );
                connection.write_all(&[head.as_bytes(), answer].concat()).unwrap();
            }
        });
        let settings = [
            ("aws_endpoint", endpoint.as_str()),
            ("aws_allow_http", "true"),
            ("aws_region", "us-east-1"),
            ("aws_access_key_id", "invented"),
            ("aws_secret_access_key", "invented"),
        ];
        Store::open_with("s3://bucket", settings.map(|(name, value)| (name.into(), value.into()))).unwrap()
    }

    #[test]
    fn a_connection_that_breaks_loses_a_write_or_hides_another_runs() {
        for rude in [false, true] {
            forgetful(None, rude).write("day", "ours".into()).unwrap();
            let theirs = forgetful(Some("theirs"), rude);
            let error = theirs.write("day", "ours".into()).unwrap_err();
            assert!(error.starts_with("another run changed day"), "{error}");
        }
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
