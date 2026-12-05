/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use flate2::read::{GzDecoder, ZlibDecoder};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::error::Error;

const MAIL: i64 = 0;
const COMPRESSED: i64 = 1;

pub(super) fn structured_path(root: &Path, id: i64, ext: &str) -> PathBuf {
    let digits = id.unsigned_abs().to_string();
    let bytes = digits.as_bytes();
    let mut path = root.to_path_buf();
    let mut index = 0;
    while index + 2 < bytes.len() {
        let part = std::str::from_utf8(&bytes[index..index + 2]).unwrap_or("00");
        path.push(part);
        index += 2;
    }
    let rest = std::str::from_utf8(&bytes[index..]).unwrap_or("0");
    path.push(format!("{rest}.{ext}"));
    path
}

pub(super) fn locate(root: &Path, id: i64, ext: &str, structured: bool) -> PathBuf {
    let flat = root.join(format!("{id}.{ext}"));
    if flat.is_file() {
        return flat;
    }
    let nested = structured_path(root, id, ext);
    if structured || nested.is_file() {
        return nested;
    }
    flat
}

pub(super) fn inflate(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut zlib = Vec::new();
    if ZlibDecoder::new(data).read_to_end(&mut zlib).is_ok() {
        return Ok(zlib);
    }
    let mut gzip = Vec::new();
    GzDecoder::new(data).read_to_end(&mut gzip)?;
    Ok(gzip)
}

fn expect_len(id: i64, bytes: &[u8], size: i64) -> Result<(), Error> {
    if size > 0 && bytes.len() != usize::try_from(size).unwrap_or(usize::MAX) {
        return Err(Error::Partial(format!(
            "mail {id} is {} bytes after decoding, the row says {size}",
            bytes.len()
        )));
    }
    Ok(())
}

pub(super) struct UserBlobs {
    conn: Connection,
}

impl UserBlobs {
    pub(super) fn open(path: &Path) -> Result<UserBlobs, Error> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags).map_err(|error| {
            Error::Partial(format!(
                "cannot open blob database {}: {error}",
                path.display()
            ))
        })?;
        Ok(UserBlobs { conn })
    }

    pub(super) fn mail(&self, id: i64, size: i64) -> Result<Option<Vec<u8>>, Error> {
        let row = self
            .conn
            .query_row(
                "SELECT data, flags, size FROM blobs WHERE type = ?1 AND id = ?2",
                params![MAIL, id],
                |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| {
                Error::Partial(format!("blob database read for mail {id}: {error}"))
            })?;
        let Some((data, flags, stored)) = row else {
            return Ok(None);
        };
        let expected = if stored > 0 { stored } else { size };
        let bytes = if flags & COMPRESSED != 0 {
            inflate(&data).map_err(|error| Error::Partial(format!("mail {id} inflate: {error}")))?
        } else {
            data
        };
        expect_len(id, &bytes, expected)?;
        Ok(Some(bytes))
    }
}

pub(super) fn read_msg(path: &Path, id: i64, size: i64) -> Result<Vec<u8>, Error> {
    let bytes = fs::read(path)
        .map_err(|error| Error::Partial(format!("mail {id} file {}: {error}", path.display())))?;
    expect_len(id, &bytes, size)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use rusqlite::Connection;
    use tempfile::TempDir;

    use super::{inflate, locate, structured_path};

    #[test]
    fn structured_layout_groups_digits_by_two() {
        let root = std::path::Path::new("/data");
        assert_eq!(
            structured_path(root, 12345, "msg"),
            root.join("12/34/5.msg")
        );
        assert_eq!(
            structured_path(root, 987654, "blobdb"),
            root.join("98/76/54.blobdb")
        );
    }

    #[test]
    fn flat_file_wins_over_structured_path() {
        let dir = TempDir::new().unwrap();
        let flat = dir.path().join("12345.msg");
        std::fs::write(&flat, b"flat").unwrap();
        assert_eq!(locate(dir.path(), 12345, "msg", true), flat);
    }

    #[test]
    fn zlib_round_trip_matches_gzcompress() {
        let raw = b"From: a@example.test\r\nSubject: hi\r\n\r\nbody\r\n";
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(8));
        encoder.write_all(raw).unwrap();
        let compressed = encoder.finish().unwrap();
        assert_eq!(inflate(&compressed).unwrap(), raw);
    }

    #[test]
    fn compressed_blobdb_row_returns_the_message() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("7.blobdb");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE blobs (type INTEGER, id INTEGER, flags INTEGER, size INTEGER, data BLOB, PRIMARY KEY(type, id))",
        )
        .unwrap();
        let raw = b"Subject: stored\r\n\r\ntext\r\n";
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(8));
        encoder.write_all(raw).unwrap();
        let compressed = encoder.finish().unwrap();
        conn.execute(
            "INSERT INTO blobs (type, id, flags, size, data) VALUES (0, 4, 1, ?1, ?2)",
            rusqlite::params![raw.len() as i64, compressed],
        )
        .unwrap();
        drop(conn);
        let blobs = super::UserBlobs::open(&path).unwrap();
        assert_eq!(blobs.mail(4, raw.len() as i64).unwrap().unwrap(), raw);
        assert!(blobs.mail(9, 0).unwrap().is_none());
    }
}
