/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::time::Duration;

use mysql::prelude::Queryable;
use mysql::{Conn, OptsBuilder, Row, SslOpts, Value};

use super::vcard::Contact;
use super::{MysqlConfig, check_prefix};
use crate::error::Error;

const RECIPIENT: i64 = 2;
const PENDING: i64 = 4;
const WORKGROUP_MAIL: i64 = 1;

#[derive(Debug, Clone)]
pub struct DirectoryAccount {
    pub id: i64,
    pub email: String,
    pub display: String,
    pub disabled: bool,
    pub quota: Option<u64>,
    /// Stalwart identity cap: the group's alias limit, plus the account address.
    pub identity_quota: Option<u32>,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Directory {
    pub domains: Vec<String>,
    pub accounts: Vec<DirectoryAccount>,
}

#[derive(Debug, Clone)]
pub(super) struct UserRecord {
    pub id: i64,
    pub email: String,
    pub display: String,
    pub forward: bool,
    pub forward_to: String,
    pub forward_delete: bool,
}

#[derive(Debug, Clone)]
pub(super) struct FolderRow {
    pub id: i64,
    pub title: String,
    pub parent: i64,
    pub subscribed: bool,
    pub intelligent: bool,
}

#[derive(Debug, Clone)]
pub(super) struct MailRow {
    pub id: i64,
    pub folder: i64,
    pub flags: i64,
    pub fetched: i64,
    pub datum: i64,
    pub size: i64,
    pub blobstorage: i64,
    pub body: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub(super) struct SignatureRow {
    pub id: i64,
    pub title: String,
    pub text: String,
    pub html: String,
}

#[derive(Debug, Clone)]
pub(super) struct Autoresponder {
    pub active: bool,
    pub subject: String,
    pub body: String,
}

#[derive(Debug, Clone)]
pub(super) struct FilterParts {
    pub id: i64,
    pub title: String,
    pub link: i64,
    pub conditions: Vec<super::sieve::Condition>,
    pub actions: Vec<super::sieve::Action>,
}

#[derive(Debug, Clone)]
pub(super) struct Prefs {
    pub structured: bool,
    pub has_body: bool,
}

pub(super) struct Db {
    conn: Conn,
    prefix: String,
}

impl Db {
    pub(super) fn connect(config: &MysqlConfig) -> Result<Db, Error> {
        check_prefix(&config.prefix)?;
        let mut opts = OptsBuilder::new()
            .ip_or_hostname(Some(config.host.clone()))
            .tcp_port(config.port)
            .user(Some(config.user.clone()))
            .pass(Some(config.password.as_str()))
            .db_name(Some(config.database.clone()))
            .prefer_socket(false)
            .tcp_connect_timeout(Some(Duration::from_secs(15)));
        if config.tls {
            opts = opts.ssl_opts(Some(SslOpts::default()));
        }
        let mut conn = Conn::new(opts).map_err(sql_error)?;
        conn.query_drop("SET NAMES utf8mb4").map_err(sql_error)?;
        Ok(Db {
            conn,
            prefix: config.prefix.clone(),
        })
    }

    fn table(&self, name: &str) -> String {
        format!("{}{name}", self.prefix)
    }

    pub(super) fn prefs(&mut self) -> Result<Prefs, Error> {
        let table = self.table("prefs");
        let structured = self
            .conn
            .query_first::<Row, _>(format!(
                "SELECT structstorage FROM {table} ORDER BY id LIMIT 1"
            ))
            .map_err(sql_error)?
            .is_some_and(|row| text(&row, 0).eq_ignore_ascii_case("yes"));
        let mails = self.table("mails");
        let has_body = self
            .conn
            .query_iter(format!("SHOW COLUMNS FROM {mails} LIKE 'body'"))
            .map_err(sql_error)?
            .next()
            .transpose()
            .map_err(sql_error)?
            .is_some();
        Ok(Prefs {
            structured,
            has_body,
        })
    }

    pub(super) fn user(&mut self, account: &str) -> Result<Option<UserRecord>, Error> {
        let table = self.table("users");
        let by_email = self.conn.exec_first(
            format!(
                "SELECT id, email, absendername, forward, forward_to, forward_delete
                 FROM {table} WHERE email = ? LIMIT 1"
            ),
            (account,),
        );
        let row = match by_email {
            Ok(row) => row,
            Err(error) => return Err(sql_error(error)),
        };
        if let Some(row) = row {
            return Ok(Some(user_record(&row)));
        }
        if let Ok(id) = account.parse::<i64>() {
            let row = self
                .conn
                .exec_first(
                    format!(
                        "SELECT id, email, absendername, forward, forward_to, forward_delete
                         FROM {table} WHERE id = ? LIMIT 1"
                    ),
                    (id,),
                )
                .map_err(sql_error)?;
            return Ok(row.as_ref().map(user_record));
        }
        Ok(None)
    }

    pub(super) fn shared_folders(&mut self) -> Result<Vec<i64>, Error> {
        let table = self.table("workgroups_shares");
        let query = format!("SELECT shareid FROM {table} WHERE sharetype = {WORKGROUP_MAIL}");
        match self.conn.query_map(query, |id: i64| id) {
            Ok(ids) => Ok(ids),
            Err(error) if missing_table(&error) => Ok(Vec::new()),
            Err(error) => Err(sql_error(error)),
        }
    }

    pub(super) fn folders(&mut self, user: i64) -> Result<Vec<FolderRow>, Error> {
        let table = self.table("folders");
        self.conn
            .exec_map(
                format!(
                    "SELECT id, titel, parent, subscribed, intelligent
                     FROM {table} WHERE userid = ? ORDER BY id"
                ),
                (user,),
                |row: Row| FolderRow {
                    id: num(&row, 0),
                    title: text(&row, 1),
                    parent: num(&row, 2),
                    subscribed: num(&row, 3) != 0,
                    intelligent: num(&row, 4) != 0,
                },
            )
            .map_err(sql_error)
    }

    pub(super) fn mails(&mut self, user: i64, body: bool) -> Result<Vec<MailRow>, Error> {
        let table = self.table("mails");
        let columns = if body {
            "id, folder, flags, fetched, datum, size, blobstorage, body"
        } else {
            "id, folder, flags, fetched, datum, size, blobstorage"
        };
        self.conn
            .exec_map(
                format!("SELECT {columns} FROM {table} WHERE userid = ? ORDER BY folder, id"),
                (user,),
                |row: Row| {
                    let stored = if body { blob_body(&row, 7) } else { None };
                    MailRow {
                        id: num(&row, 0),
                        folder: num(&row, 1),
                        flags: num(&row, 2),
                        fetched: num(&row, 3),
                        datum: num(&row, 4),
                        size: num(&row, 5),
                        blobstorage: num(&row, 6),
                        body: stored,
                    }
                },
            )
            .map_err(sql_error)
    }

    pub(super) fn contacts(&mut self, user: i64) -> Result<Vec<Contact>, Error> {
        let table = self.table("adressen");
        let mut contacts = self
            .conn
            .exec_map(
                format!(
                    "SELECT id, vorname, nachname, anrede, firma, position, strassenr, plz, ort, land,
                            tel, fax, handy, email, work_strassenr, work_plz, work_ort, work_land,
                            work_tel, work_fax, work_handy, work_email, web, kommentar, geburtsdatum,
                            dav_uid, picture
                     FROM {table} WHERE user = ? ORDER BY id"
                ),
                (user,),
                |row: Row| Contact {
                    id: num(&row, 0),
                    first: text(&row, 1),
                    last: text(&row, 2),
                    salutation: text(&row, 3),
                    company: text(&row, 4),
                    position: text(&row, 5),
                    street: text(&row, 6),
                    zip: text(&row, 7),
                    city: text(&row, 8),
                    country: text(&row, 9),
                    tel: text(&row, 10),
                    fax: text(&row, 11),
                    mobile: text(&row, 12),
                    email: text(&row, 13),
                    work_street: text(&row, 14),
                    work_zip: text(&row, 15),
                    work_city: text(&row, 16),
                    work_country: text(&row, 17),
                    work_tel: text(&row, 18),
                    work_fax: text(&row, 19),
                    work_mobile: text(&row, 20),
                    work_email: text(&row, 21),
                    web: text(&row, 22),
                    comment: text(&row, 23),
                    birthday: num(&row, 24),
                    uid: text(&row, 25),
                    picture: bytes(&row, 26),
                    groups: Vec::new(),
                },
            )
            .map_err(sql_error)?;
        let members = self.table("adressen_gruppen_member");
        let groups = self.table("adressen_gruppen");
        let links: Vec<(i64, String)> = self
            .conn
            .exec(
                format!(
                    "SELECT m.adresse, g.title
                     FROM {members} m
                     JOIN {groups} g ON g.id = m.gruppe
                     WHERE g.user = ?"
                ),
                (user,),
            )
            .map_err(sql_error)?;
        let by_id: HashMap<i64, usize> = contacts
            .iter()
            .enumerate()
            .map(|(index, contact)| (contact.id, index))
            .collect();
        for (contact, title) in links {
            if let Some(index) = by_id.get(&contact) {
                contacts[*index].groups.push(title);
            }
        }
        Ok(contacts)
    }

    pub(super) fn signatures(&mut self, user: i64) -> Result<Vec<SignatureRow>, Error> {
        let table = self.table("signaturen");
        self.conn
            .exec_map(
                format!("SELECT id, titel, text, html FROM {table} WHERE user = ? ORDER BY id"),
                (user,),
                |row: Row| SignatureRow {
                    id: num(&row, 0),
                    title: text(&row, 1),
                    text: text(&row, 2),
                    html: text(&row, 3),
                },
            )
            .map_err(sql_error)
    }

    pub(super) fn autoresponder(&mut self, user: i64) -> Result<Option<Autoresponder>, Error> {
        let table = self.table("autoresponder");
        let row = self
            .conn
            .exec_first(
                format!("SELECT active, betreff, mitteilung FROM {table} WHERE userid = ? LIMIT 1"),
                (user,),
            )
            .map_err(sql_error)?;
        Ok(row.map(|row: Row| Autoresponder {
            active: text(&row, 0).eq_ignore_ascii_case("yes"),
            subject: text(&row, 1),
            body: text(&row, 2),
        }))
    }

    pub(super) fn sender_aliases(&mut self, user: i64) -> Result<Vec<String>, Error> {
        let table = self.table("aliase");
        let rows: Vec<(String, i64)> = self
            .conn
            .exec(
                format!("SELECT email, type FROM {table} WHERE user = ?"),
                (user,),
            )
            .map_err(sql_error)?;
        Ok(rows
            .into_iter()
            .filter(|(_, bits)| bits & 1 != 0 && bits & PENDING == 0)
            .map(|(email, _)| email)
            .collect())
    }

    pub(super) fn filters(&mut self, user: i64) -> Result<Vec<FilterParts>, Error> {
        let filters = self.table("filter");
        let mut parts: Vec<FilterParts> = self
            .conn
            .exec_map(
                format!(
                    "SELECT id, title, link FROM {filters}
                     WHERE userid = ? AND active = 1 ORDER BY orderpos, id"
                ),
                (user,),
                |row: Row| FilterParts {
                    id: num(&row, 0),
                    title: text(&row, 1),
                    link: num(&row, 2),
                    conditions: Vec::new(),
                    actions: Vec::new(),
                },
            )
            .map_err(sql_error)?;
        if parts.is_empty() {
            return Ok(parts);
        }
        let conditions = self.table("filter_conditions");
        let actions = self.table("filter_actions");
        let condition_rows: Vec<(i64, i64, i64, String)> = self
            .conn
            .exec(
                format!(
                    "SELECT c.filter, c.field, c.op, c.val
                     FROM {conditions} c JOIN {filters} f ON f.id = c.filter
                     WHERE f.userid = ?"
                ),
                (user,),
            )
            .map_err(sql_error)?;
        let action_rows: Vec<(i64, i64, i64, String)> = self
            .conn
            .exec(
                format!(
                    "SELECT a.filter, a.op, a.val, a.text_val
                     FROM {actions} a JOIN {filters} f ON f.id = a.filter
                     WHERE f.userid = ?"
                ),
                (user,),
            )
            .map_err(sql_error)?;
        let mut index: HashMap<i64, usize> = parts
            .iter()
            .enumerate()
            .map(|(index, filter)| (filter.id, index))
            .collect();
        for (filter, field, op, val) in condition_rows {
            if let Some(slot) = index.get(&filter) {
                parts[*slot]
                    .conditions
                    .push(super::sieve::Condition { field, op, val });
            }
        }
        for (filter, op, val, text) in action_rows {
            if let Some(slot) = index.get(&filter) {
                parts[*slot]
                    .actions
                    .push(super::sieve::Action { op, val, text });
            }
        }
        let _ = &mut index;
        Ok(parts)
    }

    pub(super) fn directory(&mut self) -> Result<Directory, Error> {
        let domains = self.table("domains");
        let domain_names: Vec<String> = self
            .conn
            .query(format!("SELECT domain FROM {domains}"))
            .map_err(sql_error)?;
        let users = self.table("users");
        let groups = self.table("gruppen");
        let accounts = self
            .conn
            .query_map(
                format!(
                    "SELECT u.id, u.email, u.absendername, u.gesperrt, g.storage, g.aliase
                     FROM {users} u LEFT JOIN {groups} g ON g.id = u.gruppe
                     ORDER BY u.id"
                ),
                |row: Row| {
                    let storage = num(&row, 4);
                    DirectoryAccount {
                        id: num(&row, 0),
                        email: text(&row, 1),
                        display: text(&row, 2),
                        disabled: !text(&row, 3).eq_ignore_ascii_case("no"),
                        quota: u64::try_from(storage).ok().filter(|quota| *quota > 0),
                        identity_quota: optional_num(&row, 5).map(identity_quota),
                        aliases: Vec::new(),
                    }
                },
            )
            .map_err(sql_error)?;
        let mut accounts = accounts;
        let aliases = self.table("aliase");
        let alias_rows: Vec<(i64, String, i64)> = self
            .conn
            .query(format!("SELECT user, email, type FROM {aliases}"))
            .map_err(sql_error)?;
        let index: HashMap<i64, usize> = accounts
            .iter()
            .enumerate()
            .map(|(index, account)| (account.id, index))
            .collect();
        for (user, email, bits) in alias_rows {
            if bits & RECIPIENT == 0 || bits & PENDING != 0 {
                continue;
            }
            if let Some(slot) = index.get(&user) {
                accounts[*slot].aliases.push(email);
            }
        }
        Ok(Directory {
            domains: domain_names,
            accounts,
        })
    }
}

pub fn directory(config: &MysqlConfig) -> Result<Directory, Error> {
    Db::connect(config)?.directory()
}

pub fn account_folders(config: &MysqlConfig, account: &str) -> Result<Option<usize>, Error> {
    let mut db = Db::connect(config)?;
    let Some(user) = db.user(account)? else {
        return Ok(None);
    };
    Ok(Some(db.folders(user.id)?.len()))
}

fn user_record(row: &Row) -> UserRecord {
    UserRecord {
        id: num(row, 0),
        email: text(row, 1),
        display: text(row, 2),
        forward: text(row, 3).eq_ignore_ascii_case("yes"),
        forward_to: text(row, 4),
        forward_delete: text(row, 5).eq_ignore_ascii_case("yes"),
    }
}

fn num(row: &Row, index: usize) -> i64 {
    optional_num(row, index).unwrap_or(0)
}

fn optional_num(row: &Row, index: usize) -> Option<i64> {
    match row.as_ref(index) {
        None | Some(Value::NULL) => None,
        Some(Value::Int(value)) => Some(*value),
        Some(Value::UInt(value)) => Some(i64::try_from(*value).unwrap_or(i64::MAX)),
        Some(Value::Bytes(bytes)) => std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| text.parse().ok()),
        _ => None,
    }
}

/// `aliase` is how many extra addresses the group allows. Stalwart counts the account address too.
fn identity_quota(aliase: i64) -> u32 {
    u32::try_from(aliase).unwrap_or(0).saturating_add(1)
}

fn text(row: &Row, index: usize) -> String {
    match row.as_ref(index) {
        Some(Value::Bytes(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        Some(Value::Int(value)) => value.to_string(),
        Some(Value::UInt(value)) => value.to_string(),
        _ => String::new(),
    }
}

fn bytes(row: &Row, index: usize) -> Vec<u8> {
    match row.as_ref(index) {
        Some(Value::Bytes(bytes)) => bytes.clone(),
        _ => Vec::new(),
    }
}

fn blob_body(row: &Row, index: usize) -> Option<Vec<u8>> {
    let bytes = bytes(row, index);
    if bytes.is_empty() || bytes == b"file" {
        None
    } else {
        Some(bytes)
    }
}

fn missing_table(error: &mysql::Error) -> bool {
    matches!(error, mysql::Error::MySqlError(server) if server.code == 1146)
}

fn sql_error(error: mysql::Error) -> Error {
    Error::Connection(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::identity_quota;

    #[test]
    fn alias_limit_includes_the_account_address() {
        assert_eq!(identity_quota(5), 6);
        assert_eq!(identity_quota(0), 1);
        assert_eq!(identity_quota(-1), 1);
    }
}
