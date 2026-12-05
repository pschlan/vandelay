/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fs;
use std::path::PathBuf;

use clap::{ArgAction, Args};
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::error::Error;
use vandelay_engine::import::b1gmail::{B1gMailImport, MysqlConfig};
use zeroize::Zeroizing;

use super::global::GlobalArgs;
use super::{Action, FolderFilter};

#[derive(Args)]
pub struct B1gMailImportArgs {
    #[arg(long, value_name = "HOST", help = "MySQL host")]
    host: String,

    #[arg(long, value_name = "PORT", default_value_t = 3306, help = "MySQL port")]
    port: u16,

    #[arg(long, value_name = "USER", help = "MySQL user")]
    user: String,

    #[arg(
        long,
        value_name = "ENV",
        help = "Environment variable that holds the MySQL password"
    )]
    password_env: Option<String>,

    #[arg(long, value_name = "PATH", help = "File that holds the MySQL password")]
    password_file: Option<PathBuf>,

    #[arg(long, value_name = "NAME", help = "MySQL database")]
    database: String,

    #[arg(
        long,
        value_name = "PREFIX",
        default_value = "bm60_",
        help = "b1gMail table prefix"
    )]
    prefix: String,

    #[arg(long, help = "Require TLS for the MySQL connection")]
    tls: bool,

    #[arg(long, value_name = "DIR", help = "b1gMail data directory")]
    data: PathBuf,

    #[arg(
        long,
        value_name = "ADDRESS",
        help = "Account address, or its numeric id"
    )]
    account: String,

    #[arg(
        long,
        value_name = "REGEX",
        action = ArgAction::Append,
        help = "Folder include filter against the canonical path (repeatable)"
    )]
    include: Vec<String>,

    #[arg(
        long,
        value_name = "REGEX",
        action = ArgAction::Append,
        help = "Folder exclude filter against the canonical path (repeatable)"
    )]
    exclude: Vec<String>,

    #[arg(
        long,
        help = "Permit importing when the archive records a different b1gMail source"
    )]
    allow_source_change: bool,

    #[arg(
        value_name = "ARCHIVE",
        help = "Local SQLite archive (created if absent)"
    )]
    archive: PathBuf,

    #[command(flatten)]
    global: GlobalArgs,
}

impl B1gMailImportArgs {
    pub(super) fn resolve(self) -> Result<Action, Error> {
        let common = self.global.common_config(self.archive, None)?;
        let password = read_password(self.password_env.as_deref(), self.password_file.as_ref())?;
        Ok(Action::import(
            common,
            B1gMailImport {
                mysql: MysqlConfig {
                    host: self.host,
                    port: self.port,
                    user: self.user,
                    password,
                    database: self.database,
                    prefix: self.prefix,
                    tls: self.tls,
                },
                data: self.data,
                account: self.account,
                include: FolderFilter::Include.compile(&self.include)?,
                exclude: FolderFilter::Exclude.compile(&self.exclude)?,
                source_change: if self.allow_source_change {
                    SourceChange::Allow
                } else {
                    SourceChange::Reject
                },
            },
        ))
    }
}

fn read_password(
    env_name: Option<&str>,
    file: Option<&PathBuf>,
) -> Result<Zeroizing<String>, Error> {
    match (env_name, file) {
        (Some(_), Some(_)) => Err(Error::Usage(
            "--password-env and --password-file are mutually exclusive".to_owned(),
        )),
        (None, None) => Err(Error::Usage(
            "pass --password-env or --password-file; the MySQL password is not accepted as an argument"
                .to_owned(),
        )),
        (Some(name), None) => {
            let value = std::env::var(name).map_err(|_| {
                Error::Usage(format!("environment variable {name} is not set"))
            })?;
            if value.is_empty() {
                return Err(Error::Usage(format!("environment variable {name} is empty")));
            }
            Ok(Zeroizing::new(value))
        }
        (None, Some(path)) => {
            let bytes = fs::read(path).map_err(|error| {
                Error::Usage(format!("cannot read password file {}: {error}", path.display()))
            })?;
            let mut text = String::from_utf8(bytes)
                .map_err(|_| Error::Usage("password file is not UTF-8".to_owned()))?;
            if text.ends_with('\n') {
                text.pop();
                if text.ends_with('\r') {
                    text.pop();
                }
            }
            if text.is_empty() {
                return Err(Error::Usage("password file is empty".to_owned()));
            }
            Ok(Zeroizing::new(text))
        }
    }
}
