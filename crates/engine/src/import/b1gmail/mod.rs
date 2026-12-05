/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod blob;
mod db;
mod flags;
mod run;
mod sieve;
mod vcard;

use std::path::PathBuf;

use regex::Regex;
use zeroize::Zeroizing;

use crate::archive::sources::SourceChange;

pub use db::{Directory, account_folders, directory};

#[derive(Clone)]
pub struct MysqlConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Zeroizing<String>,
    pub database: String,
    pub prefix: String,
    pub tls: bool,
}

pub struct B1gMailImport {
    pub mysql: MysqlConfig,
    pub data: PathBuf,
    pub account: String,
    pub include: Vec<Regex>,
    pub exclude: Vec<Regex>,
    pub source_change: SourceChange,
}

pub(crate) fn check_prefix(prefix: &str) -> Result<(), crate::error::Error> {
    if !prefix.is_empty()
        && prefix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Ok(());
    }
    Err(crate::error::Error::Usage(
        "table prefix must be letters, digits and underscores".to_owned(),
    ))
}
