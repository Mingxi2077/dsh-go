use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use zeroize::{Zeroize, Zeroizing};

pub struct CredentialVault {
    root: PathBuf,
}
impl CredentialVault {
    pub fn new(root: &Path) -> Self {
        Self { root: root.into() }
    }
    fn path(&self, target: &str) -> PathBuf {
        self.root
            .join(format!("{:x}.bin", Sha256::digest(target.as_bytes())))
    }
    pub fn store(&self, target: &str, value: &[u8]) -> io::Result<()> {
        fs::create_dir_all(&self.root)?;
        let data = self.transform(target, value, true)?;
        let mut tmp = NamedTempFile::new_in(&self.root)?;
        tmp.write_all(&data)?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.path(target))?;
        Ok(())
    }
    pub fn load(&self, target: &str) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        match fs::read(self.path(target)) {
            Ok(data) => self.transform(target, &data, false).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    pub fn remove(&self, target: &str) -> io::Result<()> {
        fs::remove_file(self.path(target))
    }
    #[cfg(windows)]
    fn transform(
        &self,
        target: &str,
        data: &[u8],
        encrypt: bool,
    ) -> io::Result<Zeroizing<Vec<u8>>> {
        use windows::Win32::{
            Foundation::{HLOCAL, LocalFree},
            Security::Cryptography::*,
        };
        fn blob(v: &[u8]) -> io::Result<CRYPT_INTEGER_BLOB> {
            Ok(CRYPT_INTEGER_BLOB {
                cbData: v.len().try_into().map_err(io::Error::other)?,
                pbData: v.as_ptr().cast_mut(),
            })
        }
        let input = blob(data)?;
        let entropy = blob(target.as_bytes())?;
        let mut out = CRYPT_INTEGER_BLOB::default();
        unsafe {
            if encrypt {
                CryptProtectData(
                    &input,
                    None,
                    Some(&entropy),
                    None,
                    None,
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )?;
            } else {
                CryptUnprotectData(
                    &input,
                    None,
                    Some(&entropy),
                    None,
                    None,
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )?;
            }
            let mut result = Zeroizing::new(Vec::new());
            if out.cbData != 0 {
                let bytes = std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize);
                result.extend_from_slice(bytes);
                bytes.zeroize();
            }
            LocalFree(Some(HLOCAL(out.pbData.cast())));
            Ok(result)
        }
    }
    #[cfg(unix)]
    fn transform(
        &self,
        target: &str,
        data: &[u8],
        encrypt: bool,
    ) -> io::Result<Zeroizing<Vec<u8>>> {
        use chacha20poly1305::{
            KeyInit, XChaCha20Poly1305,
            aead::{Aead, Payload},
        };
        let p = self.root.join(".key");
        if encrypt && !p.try_exists()? {
            let mut tmp = NamedTempFile::new_in(&self.root)?;
            let mut key = Zeroizing::new([0u8; 32]);
            getrandom::fill(&mut *key).map_err(io::Error::other)?;
            tmp.write_all(&*key)?;
            tmp.as_file().sync_all()?;
            if let Err(e) = tmp.persist_noclobber(&p)
                && e.error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e.error);
            }
        }
        let key = Zeroizing::new(fs::read(p)?);
        let cipher =
            XChaCha20Poly1305::new_from_slice(&key).map_err(|_| io::ErrorKind::InvalidData)?;
        let aad = target.as_bytes();
        if encrypt {
            let mut nonce = [0; 24];
            getrandom::fill(&mut nonce).map_err(io::Error::other)?;
            let mut output = nonce.to_vec();
            output.extend(
                cipher
                    .encrypt((&nonce).into(), Payload { msg: data, aad })
                    .map_err(|_| io::ErrorKind::InvalidData)?,
            );
            nonce.zeroize();
            Ok(Zeroizing::new(output))
        } else {
            let (nonce, msg) = data
                .split_at_checked(24)
                .ok_or(io::ErrorKind::InvalidData)?;
            cipher
                .decrypt(nonce.into(), Payload { msg, aad })
                .map(Zeroizing::new)
                .map_err(|_| io::ErrorKind::InvalidData.into())
        }
    }
}
