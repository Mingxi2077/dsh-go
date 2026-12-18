//! DSD1 = magic | old SHA256 | new SHA256 | zstd(bsdiff) | Ed25519 signature.
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};
use std::{
    fs,
    future::Future,
    io::{self, Write},
    path::Path,
    time::Duration,
};

pub fn create_delta_patch(old: &[u8], new: &[u8], key: &SigningKey) -> io::Result<Vec<u8>> {
    let mut out = b"DSD1".to_vec();
    out.extend(Sha256::digest(old));
    out.extend(Sha256::digest(new));
    let mut encoder = zstd::Encoder::new(&mut out, 9)?;
    bsdiff::diff(old, new, &mut encoder)?;
    encoder.finish()?;
    out.extend(key.sign(&out).to_bytes());
    Ok(out)
}
pub fn verify_and_apply_delta(
    current: &[u8],
    bundle: &[u8],
    key: &VerifyingKey,
) -> io::Result<Vec<u8>> {
    if bundle.len() < 132 || &bundle[..4] != b"DSD1" {
        return Err(io::Error::other("invalid delta header"));
    }
    let (body, signature) = bundle.split_at(bundle.len() - 64);
    key.verify_strict(
        body,
        &Signature::from_slice(signature).map_err(io::Error::other)?,
    )
    .map_err(io::Error::other)?;
    if Sha256::digest(current)[..] != body[4..36] {
        return Err(io::Error::other("old SHA256 mismatch"));
    }
    let mut new = vec![];
    bsdiff::patch(current, &mut zstd::Decoder::new(&body[68..])?, &mut new)?;
    if Sha256::digest(&new)[..] != body[36..68] {
        return Err(io::Error::other("new SHA256 mismatch"));
    }
    Ok(new)
}
struct Replacement<'a> {
    installed: &'a Path,
    backup: std::path::PathBuf,
    confirmed: bool,
}
impl Drop for Replacement<'_> {
    fn drop(&mut self) {
        if !self.confirmed
            && let Err(e) = fs::rename(&self.backup, self.installed)
        {
            eprintln!("rollback failed: {e}")
        }
    }
}
/// Called by the update helper after the installed process has exited.
pub async fn apply_update<F: Future<Output = bool>>(
    installed: &Path,
    delta: &[u8],
    key: &VerifyingKey,
    probe: impl FnOnce() -> F,
) -> io::Result<()> {
    let new = verify_and_apply_delta(&fs::read(installed)?, delta, key)?;
    let backup = installed.with_added_extension("old");
    let staged = installed.with_added_extension("staged");
    let mut file = fs::File::create_new(&staged)?;
    let stage = || -> io::Result<()> {
        file.write_all(&new)?;
        file.set_permissions(fs::metadata(installed)?.permissions())?;
        file.sync_all()?;
        drop(file);
        // Keep the destination continuously present, including at the replacement boundary.
        fs::hard_link(installed, &backup)?;
        if let Err(e) = fs::rename(&staged, installed) {
            fs::remove_file(&backup)?;
            return Err(e);
        }
        Ok(())
    };
    if let Err(e) = stage() {
        fs::remove_file(staged)?;
        return Err(e);
    }
    let mut replace = Replacement {
        installed,
        backup,
        confirmed: false,
    };
    let healthy = tokio::time::timeout(Duration::from_secs(10), probe()).await == Ok(true);
    if !healthy {
        fs::rename(&replace.backup, installed)?;
        replace.confirmed = true;
        return Err(io::Error::other("health probe failed; rolled back"));
    }
    replace.confirmed = true;
    fs::remove_file(&replace.backup)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn stalled_probe_rolls_back_after_ten_seconds() {
        let key = SigningKey::from_bytes(&[10; 32]);
        let delta = create_delta_patch(b"previous", b"replacement", &key).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("app.exe");
        fs::write(&installed, b"previous").unwrap();
        let start = tokio::time::Instant::now();
        assert!(
            apply_update(
                &installed,
                &delta,
                &key.verifying_key(),
                std::future::pending
            )
            .await
            .is_err()
        );
        assert!(start.elapsed() >= Duration::from_secs(10));
        assert_eq!(fs::read(installed).unwrap(), b"previous");
    }
    #[tokio::test]
    async fn signed_update() {
        let key = SigningKey::from_bytes(&[42; 32]);
        let verify = key.verifying_key();
        let old: Vec<u8> = (0..65536u32)
            .flat_map(|n| Sha256::digest(n.to_le_bytes()))
            .collect();
        let mut new = old.clone();
        new[218..4300].fill(3);
        new.extend(b"upgrade");
        let mut delta = create_delta_patch(&old, &new, &key).unwrap();
        println!("{} -> {} delta bytes", new.len(), delta.len());
        assert!(delta.len() < new.len() / 20);
        assert_eq!(verify_and_apply_delta(&old, &delta, &verify).unwrap(), new);
        assert!(verify_and_apply_delta(&new, &delta, &verify).is_err());
        *delta.last_mut().unwrap() ^= 1;
        assert!(verify_and_apply_delta(&old, &delta, &verify).is_err());
        *delta.last_mut().unwrap() ^= 1;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.exe");
        fs::write(&path, &old).unwrap();
        assert!(
            apply_update(&path, &delta, &verify, || async {
                assert_eq!(fs::read(&path).unwrap(), new);
                false
            })
            .await
            .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), old);
        apply_update(&path, &delta, &verify, || async { true })
            .await
            .unwrap();
        assert_eq!(fs::read(path).unwrap(), new);
    }
}
