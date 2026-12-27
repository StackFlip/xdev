//! Local extraction for encrypted, SQLite-based iOS backups. Synthetic fixtures only.
use super::{
    Store, existing,
    keys::{Bag, Key, bad, data},
    manifest::{self, Cipher},
    metadata, storage_error,
};
use crate::{
    error::{DeviceError, Result},
    management::wire::parse,
};
use aes::cipher::{BlockDecryptMut, KeyIvInit};
use plist::{Dictionary, Value};
use std::{
    fs::File,
    io::{Read, Write},
    path::Path,
};

fn reference<'a>(objects: &'a [Value], dict: &Dictionary, name: &str) -> Result<&'a Dictionary> {
    let uid = dict.get(name).and_then(Value::as_uid).ok_or_else(bad)?;
    objects
        .get(usize::try_from(uid.get()).map_err(|_| bad())?)
        .and_then(Value::as_dictionary)
        .ok_or_else(bad)
}
fn file_info(bytes: &[u8], bag: &Bag<'_>) -> Result<(u64, Key)> {
    let archive = parse(bytes)?.into_dictionary().ok_or_else(bad)?;
    let objects = archive
        .get("$objects")
        .and_then(Value::as_array)
        .ok_or_else(bad)?;
    let top = archive
        .get("$top")
        .and_then(Value::as_dictionary)
        .ok_or_else(bad)?;
    let root = reference(objects, top, "root")?;
    let size = root
        .get("Size")
        .and_then(Value::as_unsigned_integer)
        .filter(|n| *n <= 1 << 40)
        .ok_or_else(bad)?;
    let key = reference(objects, root, "EncryptionKey")?;
    Ok((size, bag.key(data(key, "NS.data")?)?))
}
fn decrypt(mut input: File, output: &mut File, size: u64, key: &Key) -> Result<()> {
    let len = input.metadata().map_err(|e| storage_error(&e))?.len();
    if !len.is_multiple_of(16) || len < size || len.saturating_sub(size) > 16 {
        return Err(bad());
    }
    let mut cipher = Cipher::new_from_slices(key.as_slice(), &[0; 16]).map_err(|_| bad())?;
    let mut remaining = size;
    let mut buffer = zeroize::Zeroizing::new(vec![0; 65_536]);
    let mut encrypted = len;
    while encrypted > 0 {
        let count = usize::try_from(encrypted.min(65_536)).map_err(|_| bad())?;
        let block = buffer.get_mut(..count).ok_or_else(bad)?;
        input.read_exact(block).map_err(|e| storage_error(&e))?;
        for chunk in block.as_chunks_mut::<16>().0 {
            cipher.decrypt_block_mut(aes::Block::from_mut_slice(chunk));
        }
        let n = usize::try_from(remaining.min(count as u64)).map_err(|_| bad())?;
        let (clear, padding) = block.split_at_checked(n).ok_or_else(bad)?;
        if !padding
            .iter()
            .all(|byte| usize::from(*byte) == padding.len())
        {
            return Err(bad());
        }
        output.write_all(clear).map_err(|e| storage_error(&e))?;
        remaining = remaining.saturating_sub(n as u64);
        encrypted = encrypted.saturating_sub(count as u64);
    }
    Ok(())
}
/// Extract one encrypted backup file to a fresh `unpacked/file` under the backup root.
///
/// # Errors
/// Rejects malformed or incomplete backups, missing files, wrong passwords and existing output.
pub fn extract_offline(
    folder: &Path,
    id: &str,
    domain: &str,
    path: &str,
    password: &str,
) -> Result<()> {
    let source = Store::open(folder, id, false).map_err(|e| storage_error(&e))?;
    existing(&source, id)?;
    let info = metadata(&source, id, "Manifest")?;
    if info.get("IsEncrypted").and_then(Value::as_boolean) != Some(true) {
        return Err(DeviceError::invalid(
            "Offline extraction requires an encrypted backup.",
        ));
    }
    let bag = Bag::open(data(&info, "BackupKeyBag")?, password.as_bytes())?;
    let key = bag.key(data(&info, "ManifestKey")?)?;
    let db = source
        .read(&format!("{id}/Manifest.db"))
        .map_err(|e| storage_error(&e))?;
    let (hash, record) = manifest::lookup(db, key, domain, path)?;
    let (size, key) = file_info(&record, &bag)?;
    let bucket = hash.get(..2).ok_or_else(bad)?;
    let file = source
        .read(&format!("{id}/{bucket}/{hash}"))
        .map_err(|e| storage_error(&e))?;
    let destination = source.unpacked().map_err(|e| storage_error(&e))?;
    let mut out = destination.pending("file").map_err(|e| storage_error(&e))?;
    decrypt(file, &mut out.file, size, &key)?;
    out.commit().map_err(|e| storage_error(&e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management::wire::{dict, encode};
    use aes::cipher::{BlockEncryptMut, block_padding::NoPadding};
    // Independent synthetic fixture from SQLite, 512-byte pages with an interior
    // node and overflow rows. OpenSSL wrapped the keys and encrypted "sample".
    const BAG: &[u8] = &[
        68, 80, 73, 67, 0, 0, 0, 4, 0, 0, 0, 2, 68, 80, 83, 76, 0, 0, 0, 5, 101, 120, 116, 114, 97,
        73, 84, 69, 82, 0, 0, 0, 4, 0, 0, 0, 3, 83, 65, 76, 84, 0, 0, 0, 4, 115, 97, 108, 116, 85,
        85, 73, 68, 0, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 67, 76, 65, 83, 0,
        0, 0, 4, 0, 0, 0, 4, 87, 82, 65, 80, 0, 0, 0, 4, 0, 0, 0, 2, 87, 80, 75, 89, 0, 0, 0, 40,
        27, 159, 17, 208, 247, 44, 185, 30, 55, 103, 243, 0, 237, 110, 224, 237, 107, 92, 28, 15,
        211, 109, 19, 48, 213, 226, 115, 209, 89, 173, 60, 226, 125, 147, 186, 27, 130, 156, 30,
        182,
    ];
    const MANIFEST: &[u8] = &[
        4, 0, 0, 0, 116, 26, 132, 29, 246, 0, 123, 228, 15, 121, 175, 123, 112, 16, 89, 218, 83,
        53, 15, 221, 243, 110, 95, 51, 211, 73, 59, 1, 66, 198, 209, 125, 13, 146, 120, 61, 123,
        35, 70, 7,
    ];
    const CONTENT: &[u8] = &[
        178, 188, 205, 50, 234, 200, 165, 193, 151, 5, 45, 4, 159, 180, 36, 49,
    ];
    #[test]
    fn password_unlocks_only_the_selected_file() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("backup");
        let store = Store::open(&folder, "id", true).unwrap();
        let info = dict([
            ("BackupKeyBag", Value::Data(BAG.to_vec())),
            ("ManifestKey", Value::Data(MANIFEST.to_vec())),
            ("IsEncrypted", true.into()),
        ]);
        store
            .put("id/Manifest.plist", &encode(&info.into()).unwrap())
            .unwrap();
        store
            .put(
                "id/Status.plist",
                &encode(&dict([("SnapshotState", "finished".into())]).into()).unwrap(),
            )
            .unwrap();
        let mut db = Vec::new();
        flate2::read::ZlibDecoder::new(include_bytes!("synthetic.db.zlib").as_slice())
            .read_to_end(&mut db)
            .unwrap();
        let cipher = cbc::Encryptor::<aes::Aes256>::new_from_slices(&[2; 32], &[0; 16]).unwrap();
        let len = db.len();
        cipher
            .encrypt_padded_mut::<NoPadding>(&mut db, len)
            .unwrap();
        store.put("id/Manifest.db", &db).unwrap();
        store
            .put(&format!("id/aa/{}", "a".repeat(40)), CONTENT)
            .unwrap();
        drop(store);
        let extract = |path, password| extract_offline(&folder, "id", "HomeDomain", path, password);
        assert!(extract("doc", "wrong").is_err());
        assert!(extract("absent", "test").is_err());
        assert!(!folder.join("unpacked").exists());
        extract("doc", "test").unwrap();
        assert_eq!(
            std::fs::read(folder.join("unpacked/file")).unwrap(),
            b"sample"
        );
        assert!(extract("doc", "test").is_err());
    }
}
