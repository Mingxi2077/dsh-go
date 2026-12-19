use crate::{ChannelError, Reply, bad, err, s, uid};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, hash_map::Entry},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};
pub(crate) fn save(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_added_extension(uid());
    let mut opts = fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        fs::remove_file(tmp)?
    }
    result
}
struct Upload {
    name: String,
    path: PathBuf,
    file: fs::File,
}
#[derive(Clone, Default)]
pub(crate) struct PendingDeletes(std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>);
impl PendingDeletes {
    fn remove(path: &Path) -> bool {
        let result = path.canonicalize().and_then(|target| {
            if target != path {
                return Ok(());
            }
            fs::remove_file(path)
        });
        match result {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => true,
            Err(e)
                if e.kind() == io::ErrorKind::PermissionDenied
                    || matches!(e.raw_os_error(), Some(32 | 33)) =>
            {
                false
            }
            Err(e) => {
                eprintln!("remove upload: {e}");
                true
            }
        }
    }
    fn schedule(&self, path: PathBuf) {
        if !Self::remove(&path) {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).push(path);
        }
    }
    pub fn retry(&self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|path| !Self::remove(path));
    }
}
#[derive(Default)]
pub(crate) struct Files {
    pub pending: PendingDeletes,
    parts: HashMap<String, Upload>,
    paths: Vec<PathBuf>,
    pub images: HashMap<String, (String, Vec<u8>)>,
}
fn file_name(name: &str) -> Result<&str, ChannelError> {
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || device
        || name.chars().any(|ch| {
            ch.is_control() || matches!(ch, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
        })
    {
        return Err(bad("not a file name"));
    }
    Ok(name)
}
fn checked_child(parent: &Path, name: &str) -> Result<PathBuf, ChannelError> {
    let path = parent.join(name);
    match fs::create_dir(&path) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    let target = path.canonicalize()?;
    if target.parent() != Some(parent) || !target.is_dir() {
        return Err(bad("upload directory outside workspace"));
    }
    Ok(target)
}
impl Drop for Files {
    fn drop(&mut self) {
        for (_, Upload { path, file, .. }) in self.parts.drain() {
            drop(file);
            self.pending.schedule(path);
        }
    }
}
impl Files {
    pub fn put(&mut self, cwd: &Path, m: &Value) -> Reply {
        let bytes = STANDARD.decode(s(m, "data")).map_err(bad)?;
        let name = if m["upload"].is_string() {
            None
        } else {
            Some(file_name(s(m, "name"))?)
        };
        let root = cwd.canonicalize()?;
        let config = checked_child(&root, ".dsh-go")?;
        let dir = checked_child(&config, "uploads")?;
        let id = if let Some(name) = name {
            match fs::File::create_new(config.join(".gitignore")) {
                Ok(mut file) => file.write_all(b"*\n")?,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
            let id = uid();
            let part = dir.join(format!(".{id}.part"));
            let file = fs::File::create_new(&part)?;
            self.parts.insert(
                id.clone(),
                Upload {
                    name: name.into(),
                    path: part,
                    file,
                },
            );
            id
        } else {
            s(m, "upload").to_owned()
        };
        let Entry::Occupied(mut entry) = self.parts.entry(id.clone()) else {
            return Err(err("not-found", "this upload is not in progress"));
        };
        let part = entry.get_mut();
        if part.path.parent() != Some(dir.as_path()) || part.path.canonicalize()? != part.path {
            return Err(bad("upload path changed"));
        }
        part.file.write_all(&bytes)?;
        if m["more"] == true {
            return Ok(json!({"upload":id}));
        }
        part.file.sync_all()?;
        let Upload { path, file, name } = entry.remove();
        drop(file);
        let p = Path::new(&name);
        let stem = p
            .file_stem()
            .ok_or_else(|| bad("not a file name"))?
            .to_string_lossy();
        let mut dest = dir.join(p);
        let mut n = 1;
        let result = loop {
            match fs::hard_link(&path, &dest) {
                Ok(()) => break Ok(json!({"path":dest})),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    n += 1;
                    dest = dir.join(format!("{stem}-{n}"));
                    if let Some(ext) = p.extension() {
                        dest = dest.with_added_extension(ext)
                    }
                }
                Err(e) => break Err(e.into()),
            }
        };
        self.pending.schedule(path);
        result
    }
    pub fn inventory(&mut self, cwd: &Path) -> Value {
        self.paths = ["AGENTS.md", "CLAUDE.md", "GEMINI.md", ".claude/CLAUDE.md"]
            .map(|n| cwd.join(n))
            .into_iter()
            .filter(|p| p.is_file())
            .collect();
        json!({"instructions":self.paths.iter().map(|p|json!({"path":p})).collect::<Vec<_>>(),"skills":[],"mcp":[]})
    }
    pub fn instruction(&self, cwd: &Path, path: &str, text: Option<&str>) -> Reply {
        let p = PathBuf::from(path);
        if !self.paths.contains(&p) {
            return Err(bad("path is not listed by this session inventory"));
        }
        let target = p.canonicalize()?;
        if !target.starts_with(cwd.canonicalize()?) {
            return Err(bad("outside workspace"));
        }
        if let Some(text) = text {
            save(&target, text.as_bytes())?;
            Ok(json!({"path":path}))
        } else {
            Ok(json!({"path":path,"text":fs::read_to_string(target)?}))
        }
    }
    pub fn stage(&mut self, images: &Value) -> Result<Vec<Value>, ChannelError> {
        let images = images
            .as_array()
            .ok_or_else(|| err("bad-image", "input.images must be an array"))?;
        if images.len() > 8 {
            return Err(err("image-limit", "too many images for one input"));
        }
        let mut total = 0;
        let mut refs = vec![];
        let mut staged = vec![];
        for image in images {
            let data = STANDARD
                .decode(s(image, "base64"))
                .map_err(|e| err("bad-image", e))?;
            total += data.len();
            if total > 2 << 20 {
                return Err(err(
                    "image-too-large",
                    "image bytes exceed the advertised limit",
                ));
            }
            let size = imagesize::blob_size(&data).map_err(|e| err("bad-image", e))?;
            let mime = match imagesize::image_type(&data) {
                Ok(imagesize::ImageType::Png) => "image/png",
                Ok(imagesize::ImageType::Gif) => "image/gif",
                Ok(imagesize::ImageType::Jpeg) => "image/jpeg",
                Ok(imagesize::ImageType::Webp) => "image/webp",
                _ => return Err(err("bad-image", "unknown image type")),
            };
            if image["mediaType"] != mime || size.width == 0 || size.height == 0 {
                return Err(err("bad-image", "invalid image metadata"));
            }
            let id = uid();
            let mut descriptor =
                json!({"id":id,"mediaType":mime,"width":size.width,"height":size.height});
            if let Some(name) = image.get("name") {
                descriptor["name"] = name.clone()
            }
            refs.push(descriptor);
            staged.push((id, (mime.to_owned(), data)))
        }
        self.images.extend(staged);
        Ok(refs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn instruction_save_follows_symlink() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("AGENTS.md");
        let alias = dir.path().join("CLAUDE.md");
        fs::write(&target, b"before")?;
        symlink(&target, &alias)?;
        let mut files = Files::default();
        files.inventory(dir.path());
        files.instruction(dir.path(), alias.to_str().ok_or("alias")?, Some("after"))?;
        assert!(fs::symlink_metadata(&alias)?.file_type().is_symlink());
        assert_eq!(fs::read_to_string(target)?, "after");
        Ok(())
    }
    #[cfg(windows)]
    #[test]
    fn locked_part_retried_after_session_drop() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::windows::fs::OpenOptionsExt;
        let cwd = tempfile::tempdir()?;
        let mut files = Files::default();
        let pending = files.pending.clone();
        let id = files.put(
            cwd.path(),
            &json!({"name":"test","data":"YQ==","more":true}),
        )?;
        let path = files.parts[s(&id, "upload")].path.clone();
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&path)?;
        drop(files);
        pending.retry();
        assert!(path.exists());
        drop(lock);
        pending.retry();
        assert!(!path.exists());
        Ok(())
    }
    #[test]
    fn windows_special_paths_are_rejected() {
        let cwd = tempfile::tempdir().unwrap();
        let mut files = Files::default();
        for name in [
            "CON",
            "PRN",
            "AUX",
            "nul.txt",
            "CoM1.log",
            "LPT9",
            "COM²",
            "NUL .txt",
            "x.",
            "x ",
            "C:x",
            r"\\server\share\x",
            "x\n.txt",
            "../x",
            r"dir\x",
        ] {
            assert_eq!(
                files
                    .put(cwd.path(), &json!({"name":name,"data":"YQ=="}))
                    .unwrap_err()
                    .code,
                "bad-request",
                "{name:?}"
            );
        }
        assert!(!cwd.path().join(".dsh-go").exists());
    }

    #[cfg(windows)]
    #[test]
    fn upload_junction_cannot_escape() {
        use std::{os::windows::process::CommandExt, process::Command};
        let cwd = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let config = cwd.path().join(".dsh-go");
        fs::create_dir(&config).unwrap();
        for junction in [config.join("uploads"), config.clone()] {
            if junction == config {
                fs::remove_dir(&config).unwrap();
            }
            let output = Command::new("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(&junction)
                .arg(outside.path())
                .creation_flags(0x08000000)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let reply = Files::default().put(cwd.path(), &json!({"name":"test.txt","data":"YQ=="}));
            fs::remove_dir(&junction).unwrap();
            let error = reply.unwrap_err();
            assert_eq!(error.code, "bad-request");
            assert_eq!(error.message, "upload directory outside workspace");
            assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
        }
    }
}
