use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_PAD_INDIFFERENT},
};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use uuid::Uuid;
const MIB: usize = 1024 * 1024;
pub const WS_LIMIT: usize = 4 * MIB;
pub const MAX_FILES: usize = 6;
pub const MAX_FILE_BYTES: usize = 2 * MIB;
pub const MAX_MESSAGE_BYTES: usize = 5 * MIB / 2;
pub const MAX_IMAGE_BYTES: usize = 25 * MIB;
fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}
pub fn decode_attachments(data: &[&str]) -> io::Result<Vec<Vec<u8>>> {
    if data.len() > MAX_FILES {
        return Err(bad("too many attachments"));
    }
    let mut total = 0;
    data.iter()
        .map(|s| {
            if s.is_empty() || s.len() > MAX_FILE_BYTES.div_ceil(3) * 4 {
                return Err(bad("attachment size"));
            }
            let bytes = STANDARD.decode(s).map_err(|_| bad("invalid base64"))?;
            total += bytes.len();
            if bytes.len() > MAX_FILE_BYTES || total > MAX_MESSAGE_BYTES {
                return Err(bad("attachment quota exceeded"));
            }
            Ok(bytes)
        })
        .collect()
}
#[derive(Default)]
pub struct RegisteredImages(HashMap<String, PathBuf>);
impl RegisteredImages {
    pub fn register(&mut self, id: String, path: PathBuf) {
        self.0.insert(id, path);
    }
    pub fn read(&self, id: &str) -> io::Result<Vec<u8>> {
        let p = self.0.get(id).ok_or(io::ErrorKind::NotFound)?;
        let mut data = Vec::new();
        File::open(p)?
            .take(MAX_IMAGE_BYTES as u64 + 1)
            .read_to_end(&mut data)?;
        if data.len() > MAX_IMAGE_BYTES {
            return Err(bad("image too large"));
        }
        Ok(data)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadState {
    Receiving,
    Sealed,
    Published,
    Aborted,
}
struct Part {
    path: PathBuf,
    name: String,
    state: UploadState,
    touched: Instant,
    file: Option<File>,
}
#[derive(serde::Serialize, Debug)]
pub struct PutReply {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}
pub struct FileUploads {
    dir: PathBuf,
    parts: HashMap<String, Part>,
}
fn create(p: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(p)
}
fn publish(dir: &Path, part: &Part) -> io::Result<PathBuf> {
    let leaf = Path::new(&part.name);
    let stem = leaf
        .file_stem()
        .expect("validated filename")
        .to_string_lossy();
    let ext = &part.name[stem.len()..];
    let mut source = File::open(&part.path)?;
    for n in 1u64.. {
        let path = if n == 1 {
            dir.join(&part.name)
        } else {
            dir.join(format!("{stem}-{n}{ext}"))
        };
        let mut out = match create(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        if let Err(e) = io::copy(&mut source, &mut out).and_then(|_| out.sync_all()) {
            drop(out);
            fs::remove_file(path)?;
            return Err(e);
        }
        return Ok(path);
    }
    unreachable!()
}
impl FileUploads {
    pub fn new(cwd: &Path) -> Self {
        Self {
            dir: cwd.join(".dsh-go/uploads"),
            parts: HashMap::new(),
        }
    }
    pub fn state(&self, id: &str) -> Option<UploadState> {
        self.parts.get(id).map(|p| p.state)
    }
    pub fn put_frame(&mut self, frame: &[u8]) -> io::Result<PutReply> {
        if frame.len() > WS_LIMIT {
            return Err(bad("frame too large"));
        }
        #[derive(serde::Deserialize)]
        struct Chunk {
            name: String,
            data: String,
            upload: Option<String>,
            #[serde(default)]
            more: bool,
        }
        let c: Chunk = serde_json::from_slice(frame)?;
        self.put(&c.name, &c.data, c.upload.as_deref(), c.more)
    }
    pub fn put(
        &mut self,
        name: &str,
        data: &str,
        upload: Option<&str>,
        more: bool,
    ) -> io::Result<PutReply> {
        if data.len() > WS_LIMIT || name.encode_utf16().count() > 1024 {
            return Err(bad("frame too large"));
        }
        let bytes = STANDARD_PAD_INDIFFERENT
            .decode(data)
            .map_err(|_| bad("invalid base64"))?;
        let id = if let Some(id) = upload {
            id.to_owned()
        } else {
            let name = name
                .rsplit(['/', '\\'])
                .next()
                .expect("split always yields a segment")
                .replace(['\x00', '\x7f'], "");
            let name: String = name.chars().filter(|&c| c >= ' ').collect();
            let name = name.trim();
            if matches!(name, "" | "." | "..")
                || name.contains(':')
                || name.encode_utf16().count() > 200
            {
                return Err(bad("invalid file name"));
            }
            fs::create_dir_all(&self.dir)?;
            let ignore = self
                .dir
                .parent()
                .expect("uploads directory under data root")
                .join(".gitignore");
            match create(&ignore) {
                Ok(mut f) => f.write_all(b"*\n")?,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e),
            }
            let id = Uuid::new_v4().to_string();
            let path = self.dir.join(format!(".{id}.part"));
            let file = create(&path)?;
            self.parts.insert(
                id.clone(),
                Part {
                    path,
                    name: name.into(),
                    state: UploadState::Receiving,
                    touched: Instant::now(),
                    file: Some(file),
                },
            );
            id
        };
        let p = self
            .parts
            .get_mut(&id)
            .filter(|p| p.state == UploadState::Receiving)
            .ok_or(io::ErrorKind::NotFound)?;
        p.touched = Instant::now();
        let file = p.file.as_mut().expect("receiving upload");
        if let Err(e) = file
            .write_all(&bytes)
            .and_then(|_| if more { Ok(()) } else { file.sync_all() })
        {
            p.state = UploadState::Aborted;
            return Err(e);
        }
        if more {
            return Ok(PutReply {
                upload: Some(id),
                path: None,
            });
        }
        p.file.take();
        p.state = UploadState::Sealed;
        let path = publish(&self.dir, p)?;
        p.state = UploadState::Published;
        // A published file must not be re-sent just because the temporary file is locked.
        if fs::remove_file(&p.path).is_ok() {
            self.parts.remove(&id);
        }
        Ok(PutReply {
            upload: None,
            path: Some(path),
        })
    }
    pub fn cleanup(&mut self, age: Duration) -> Vec<(String, io::Error)> {
        let mut failures = Vec::new();
        self.parts.retain(|id, p| {
            if p.touched.elapsed() < age {
                return true;
            }
            p.file.take();
            if p.state != UploadState::Published {
                p.state = UploadState::Aborted;
            }
            match fs::remove_file(&p.path) {
                Ok(()) => false,
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => {
                    failures.push((id.clone(), e));
                    true
                }
            }
        });
        failures
    }
}
