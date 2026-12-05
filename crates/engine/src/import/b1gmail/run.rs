/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::path::Path;

use regex::Regex;
use url::Url;

use crate::archive::rows::{
    AddressBookRecord, ContactCardRecord, EmailRecord, IdentityRecord, MailboxRecord, MailboxRole,
    SieveScriptRecord, Subscribed, VacationRecord,
};
use crate::archive::sources::{SourceKey, SourceKind};
use crate::archive::{Archive, LocalId, SourceId};
use crate::error::Error;
use crate::import::{Progress, Upserted};
use crate::logging::{Logger, Phase};
use crate::net::http::RetryStats;
use crate::sync::calcard::JsContact;
use crate::sync::dates::Rfc3339;
use crate::sync::run::{GcFailure, ImportRun, SourceClaim, SourceLabel};
use crate::sync::{NotCopied, RunMode, RunOptions, RunOutcome, Summary, SummaryType, TypeCounts};
use crate::types::ObjectType;

use super::B1gMailImport;
use super::blob::{UserBlobs, locate, read_msg};
use super::db::{
    Autoresponder, Db, FilterParts, FolderRow, MailRow, Prefs, SignatureRow, UserRecord,
};
use super::flags::keywords;
use super::sieve::{self, Filter};
use super::vcard::{self, Contact};

const INBOX: i64 = 0;
const SENT: i64 = -2;
const DRAFTS: i64 = -3;
const SPAM: i64 = -4;
const TRASH: i64 = -5;
const BATCH: usize = 200;
const BOOK_KEY: &str = "contacts";
const SIEVE_KEY: &str = "b1gmail";
const BOOK_NAME: &str = "Contacts";

struct Counts {
    mailbox: TypeCounts,
    email: TypeCounts,
    book: TypeCounts,
    card: TypeCounts,
    identity: TypeCounts,
    sieve: TypeCounts,
    vacation: TypeCounts,
}

impl Default for Counts {
    fn default() -> Counts {
        Counts {
            mailbox: TypeCounts::default(),
            email: TypeCounts::default(),
            book: TypeCounts::default(),
            card: TypeCounts::default(),
            identity: TypeCounts::default(),
            sieve: TypeCounts::default(),
            vacation: TypeCounts::default(),
        }
    }
}

#[derive(Clone)]
pub(super) struct Loaded {
    pub user: UserRecord,
    pub prefs: Prefs,
    pub folders: Vec<FolderRow>,
    pub shared: HashSet<i64>,
    pub mails: Vec<MailRow>,
    pub contacts: Vec<Contact>,
    pub signatures: Vec<SignatureRow>,
    pub autoresponder: Option<Autoresponder>,
    pub aliases: Vec<String>,
    pub filters: Vec<FilterParts>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PlannedFolder {
    pub id: i64,
    pub name: String,
    pub path: String,
    pub parent: Option<i64>,
    pub role: Option<&'static str>,
    pub subscribed: bool,
}

struct Node {
    id: i64,
    title: String,
    parent: i64,
    subscribed: bool,
    role: Option<&'static str>,
}

impl B1gMailImport {
    pub fn run(self, options: RunOptions) -> RunOutcome {
        let failed = |error: Error| RunOutcome {
            summary: Summary::default(),
            error: Some(error),
        };
        let data = match std::fs::canonicalize(&self.data) {
            Ok(data) => data,
            Err(error) => {
                return failed(Error::Usage(format!(
                    "data directory {}: {error}",
                    self.data.display()
                )));
            }
        };
        let mut db = match Db::connect(&self.mysql) {
            Ok(db) => db,
            Err(error) => return failed(error),
        };
        let loaded = match load(&mut db, &self.account) {
            Ok(loaded) => loaded,
            Err(error) => return failed(error),
        };
        let Some(loaded) = loaded else {
            return failed(Error::Account(format!(
                "no b1gMail account matches {}",
                self.account
            )));
        };
        execute(&self, &data, loaded, options)
    }
}

fn load(db: &mut Db, account: &str) -> Result<Option<Loaded>, Error> {
    let Some(user) = db.user(account)? else {
        return Ok(None);
    };
    let prefs = db.prefs()?;
    let shared = db.shared_folders()?.into_iter().collect();
    let folders = db.folders(user.id)?;
    let mails = db.mails(user.id, prefs.has_body)?;
    let contacts = db.contacts(user.id)?;
    let signatures = db.signatures(user.id)?;
    let autoresponder = db.autoresponder(user.id)?;
    let aliases = db.sender_aliases(user.id)?;
    let filters = db.filters(user.id)?;
    Ok(Some(Loaded {
        user,
        prefs,
        folders,
        shared,
        mails,
        contacts,
        signatures,
        autoresponder,
        aliases,
        filters,
    }))
}

fn execute(import: &B1gMailImport, data: &Path, loaded: Loaded, options: RunOptions) -> RunOutcome {
    let logger = options.logger.clone();
    let session_url = session_url(import);
    let account_id = loaded.user.email.clone();
    let archive = match Archive::open(&options.archive) {
        Ok(archive) => archive,
        Err(error) => {
            return RunOutcome {
                summary: Summary::default(),
                error: Some(error.into()),
            };
        }
    };
    let key = SourceKey {
        kind: SourceKind::B1gMail,
        url: &session_url,
        account_id: &account_id,
    };
    let label = SourceLabel {
        name: Some(&account_id),
        username: &import.mysql.user,
    };
    let run = match ImportRun::start_on(archive, options, &key, label, import.source_change) {
        Ok(run) => run,
        Err(error) => {
            return RunOutcome {
                summary: Summary::default(),
                error: Some(error),
            };
        }
    };
    logger.progress(format_args!("b1gMail source {session_url}"));
    let mut job = Job {
        run,
        data: data.to_path_buf(),
        structured: loaded.prefs.structured,
        include: &import.include,
        exclude: &import.exclude,
        loaded,
        counts: Counts::default(),
        notes: Vec::new(),
        blobs: None,
    };
    let result = job.execute();
    job.finish(result)
}

struct Job<'a> {
    run: ImportRun,
    data: std::path::PathBuf,
    structured: bool,
    include: &'a [Regex],
    exclude: &'a [Regex],
    loaded: Loaded,
    counts: Counts,
    notes: Vec<String>,
    blobs: Option<UserBlobs>,
}

impl Job<'_> {
    fn logger(&self) -> &Logger {
        &self.run.options().logger
    }

    fn execute(&mut self) -> Result<(), Error> {
        let folders = plan_folders(
            &self.loaded.folders,
            &self.loaded.shared,
            self.include,
            self.exclude,
        );
        let paths: HashMap<i64, String> = folders
            .iter()
            .map(|folder| (folder.id, folder.path.clone()))
            .collect();
        let apply = self.run.options().mode == RunMode::Apply;
        let source = match *self.run.claim() {
            SourceClaim::Registered(source) => source,
            SourceClaim::DryRun(source) => {
                self.dry(&folders, source);
                return Ok(());
            }
        };
        if !apply {
            self.dry(&folders, Some(source));
            return Ok(());
        }
        self.run.checkpoint()?;
        self.write_folders(source, &folders)?;
        self.write_mail(source)?;
        self.write_contacts(source)?;
        self.write_identities(source)?;
        self.write_vacation(source)?;
        self.write_sieve(source, &paths)?;
        Ok(())
    }

    fn dry(&mut self, folders: &[PlannedFolder], source: Option<SourceId>) {
        let known = |ty: ObjectType| -> HashSet<String> {
            let Some(source) = source else {
                return HashSet::new();
            };
            self.run
                .store()
                .b1gmail_ids(source)
                .all(ty)
                .unwrap_or_default()
                .into_keys()
                .collect()
        };
        count_keys(
            &mut self.counts.mailbox,
            &known(ObjectType::Mailbox),
            folders.iter().map(|folder| folder.id.to_string()),
        );
        let folder_ids: HashSet<i64> = folders.iter().map(|folder| folder.id).collect();
        let mail_keys = self
            .loaded
            .mails
            .iter()
            .filter(|mail| folder_ids.contains(&mail.folder))
            .map(|mail| mail.id.to_string());
        count_keys(&mut self.counts.email, &known(ObjectType::Email), mail_keys);
        if !self.loaded.contacts.is_empty() {
            count_keys(
                &mut self.counts.book,
                &known(ObjectType::AddressBook),
                std::iter::once(BOOK_KEY.to_owned()),
            );
        }
        count_keys(
            &mut self.counts.card,
            &known(ObjectType::ContactCard),
            self.loaded
                .contacts
                .iter()
                .map(|contact| contact.id.to_string()),
        );
        count_keys(
            &mut self.counts.identity,
            &known(ObjectType::Identity),
            identity_keys(&self.loaded).into_iter(),
        );
        if self.loaded.autoresponder.is_some() {
            self.counts.vacation.created += 1;
            self.counts.vacation.fetched += 1;
        }
    }

    fn write_folders(&mut self, source: SourceId, folders: &[PlannedFolder]) -> Result<(), Error> {
        self.logger()
            .phase(ObjectType::Mailbox.into(), Phase::Enumerating);
        let tx = self.run.archive().transaction()?;
        let store = tx.store();
        let ids = store.b1gmail_ids(source);
        let mailboxes = store.mailboxes();
        let mut local: HashMap<i64, LocalId> = HashMap::new();
        let mut kept = HashSet::new();
        for folder in folders {
            let key = folder.id.to_string();
            kept.insert(key.clone());
            let parent = folder.parent.and_then(|id| local.get(&id).copied());
            let record = MailboxRecord {
                name: &folder.name,
                parent,
                role: folder.role.map(MailboxRole::source),
                sort_order: 0,
                subscribed: Subscribed::from(folder.subscribed),
            };
            if let Some(id) = ids.local_id(ObjectType::Mailbox, &key)? {
                Upserted::from(mailboxes.update(id, &record)?)
                    .count_listed(&mut self.counts.mailbox);
                local.insert(folder.id, id);
            } else {
                let id = mailboxes.insert(&record)?;
                ids.insert(ObjectType::Mailbox, &key, id)?;
                Upserted::Created.count_listed(&mut self.counts.mailbox);
                local.insert(folder.id, id);
            }
        }
        let existing = ids.all(ObjectType::Mailbox)?;
        let mut vanished: Vec<(i64, String, LocalId)> = existing
            .into_iter()
            .filter(|(key, _)| !kept.contains(key))
            .filter_map(|(key, id)| key.parse().ok().map(|folder| (folder, key, id)))
            .collect();
        vanished.sort_by_key(|(folder, _, _)| std::cmp::Reverse(depth_of(*folder, folders)));
        for (_, key, id) in vanished {
            mailboxes.delete(id)?;
            ids.delete(ObjectType::Mailbox, &key)?;
            self.counts.mailbox.deleted += 1;
        }
        tx.commit()?;
        Ok(())
    }

    fn write_mail(&mut self, source: SourceId) -> Result<(), Error> {
        let logger = self.logger().clone();
        logger.phase(ObjectType::Email.into(), Phase::Fetching);
        let folder_of = mailbox_ids(&self.run, source)?;
        let cancel = self.run.options().cancel.clone();
        let mut progress = Progress::new(
            ObjectType::Email,
            Some(self.loaded.mails.len() as u64),
            self.run.options(),
        );
        let user = self.loaded.user.id;
        let mails = self.loaded.mails.clone();
        let mut kept = HashSet::new();
        let mut pending = 0;
        let mut tx = self.run.archive().transaction()?;
        for mail in &mails {
            if !cancel.is_running() {
                return Err(Error::Cancelled);
            }
            let key = mail.id.to_string();
            let Some(&mailbox) = folder_of.get(&mail.folder) else {
                self.counts.email.skipped += 1;
                progress.advance(&logger, 0);
                continue;
            };
            let bytes =
                match message_bytes(&self.data, user, self.structured, mail, &mut self.blobs) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        logger.warn(format_args!("{error}"));
                        self.counts.email.failed += 1;
                        progress.advance(&logger, 0);
                        continue;
                    }
                };
            let store = tx.store();
            let blob = store.blobs().intern(&bytes)?;
            let when = received(mail);
            let flags = keywords(mail.flags);
            let record = EmailRecord {
                blob,
                received_at: &when,
                mailboxes: &[mailbox],
                keywords: &flags,
                message_match: None,
            };
            let ids = store.b1gmail_ids(source);
            if let Some(id) = ids.local_id(ObjectType::Email, &key)? {
                Upserted::from(store.emails().update(id, &record)?).count(&mut self.counts.email);
            } else {
                let id = store.emails().insert(&record)?;
                ids.insert(ObjectType::Email, &key, id)?;
                Upserted::Created.count(&mut self.counts.email);
            }
            kept.insert(key);
            pending += 1;
            progress.advance(&logger, bytes.len() as u64);
            if pending >= BATCH {
                tx.commit()?;
                self.run.checkpoint()?;
                tx = self.run.archive().transaction()?;
                pending = 0;
            }
        }
        tx.commit()?;
        let removed = self.delete_missing(source, ObjectType::Email, &kept)?;
        self.counts.email.deleted += removed;
        Ok(())
    }

    fn write_contacts(&mut self, source: SourceId) -> Result<(), Error> {
        if self.loaded.contacts.is_empty() {
            let removed = self.delete_missing(source, ObjectType::ContactCard, &HashSet::new())?;
            self.counts.card.deleted += removed;
            let removed = self.delete_missing(source, ObjectType::AddressBook, &HashSet::new())?;
            self.counts.book.deleted += removed;
            return Ok(());
        }
        let tx = self.run.archive().transaction()?;
        let store = tx.store();
        let ids = store.b1gmail_ids(source);
        let book = if let Some(id) = ids.local_id(ObjectType::AddressBook, BOOK_KEY)? {
            let record = AddressBookRecord {
                name: BOOK_NAME,
                description: None,
                sort_order: 0,
                is_default: true,
                subscribed: Subscribed::Yes,
            };
            Upserted::from(store.address_books().update(id, &record)?)
                .count_listed(&mut self.counts.book);
            id
        } else {
            let id = store.address_books().insert(&AddressBookRecord {
                name: BOOK_NAME,
                description: None,
                sort_order: 0,
                is_default: true,
                subscribed: Subscribed::Yes,
            })?;
            ids.insert(ObjectType::AddressBook, BOOK_KEY, id)?;
            Upserted::Created.count_listed(&mut self.counts.book);
            id
        };
        let mut kept = HashSet::new();
        for contact in &self.loaded.contacts {
            let key = contact.id.to_string();
            kept.insert(key.clone());
            let rendered = vcard::render(contact, self.loaded.user.id);
            let card = match JsContact::from_vcard(&rendered, &key) {
                Ok(card) => card,
                Err(error) => {
                    self.notes
                        .push(format!("contact {key} was not copied: {error}"));
                    self.counts.card.failed += 1;
                    continue;
                }
            };
            let data = card.data.to_string();
            let record = ContactCardRecord {
                uid: &card.uid,
                address_books: &[book],
                data: &data,
            };
            if let Some(id) = ids.local_id(ObjectType::ContactCard, &key)? {
                Upserted::from(store.contact_cards().update(id, &record)?)
                    .count(&mut self.counts.card);
            } else {
                let id = store.contact_cards().insert(&record)?;
                ids.insert(ObjectType::ContactCard, &key, id)?;
                Upserted::Created.count(&mut self.counts.card);
            }
        }
        let existing = ids.all(ObjectType::ContactCard)?;
        for (key, id) in existing {
            if !kept.contains(&key) {
                store.contact_cards().delete(id)?;
                ids.delete(ObjectType::ContactCard, &key)?;
                self.counts.card.deleted += 1;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn write_identities(&mut self, source: SourceId) -> Result<(), Error> {
        let tx = self.run.archive().transaction()?;
        let store = tx.store();
        let ids = store.b1gmail_ids(source);
        let planned = identities(&self.loaded);
        let mut kept = HashSet::new();
        for identity in &planned {
            kept.insert(identity.key.clone());
            let record = IdentityRecord {
                name: &identity.name,
                email: &identity.email,
                reply_to: None,
                bcc: None,
                text_signature: &identity.text,
                html_signature: &identity.html,
            };
            if let Some(id) = ids.local_id(ObjectType::Identity, &identity.key)? {
                Upserted::from(store.identities().update(id, &record)?)
                    .count(&mut self.counts.identity);
            } else {
                let id = store.identities().insert(&record)?;
                ids.insert(ObjectType::Identity, &identity.key, id)?;
                Upserted::Created.count(&mut self.counts.identity);
            }
        }
        let existing = ids.all(ObjectType::Identity)?;
        for (key, id) in existing {
            if !kept.contains(&key) {
                store.identities().delete(id)?;
                ids.delete(ObjectType::Identity, &key)?;
                self.counts.identity.deleted += 1;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn write_vacation(&mut self, source: SourceId) -> Result<(), Error> {
        let store = self.run.store();
        let vacation = store.vacation();
        let Some(reply) = &self.loaded.autoresponder else {
            if vacation.clear(source)? > 0 {
                self.counts.vacation.deleted += 1;
            }
            return Ok(());
        };
        let subject = reply.subject.trim();
        let body = reply.body.trim();
        let record = VacationRecord {
            is_enabled: reply.active,
            from_date: None,
            to_date: None,
            subject: (!subject.is_empty()).then_some(subject),
            text_body: (!body.is_empty()).then_some(body),
            html_body: None,
        };
        match vacation.load()? {
            Some(stored) if stored.matches(&record) => {}
            Some(_) => {
                vacation.store(source, &record)?;
                self.counts.vacation.updated += 1;
                self.counts.vacation.fetched += 1;
            }
            None => {
                vacation.store(source, &record)?;
                self.counts.vacation.created += 1;
                self.counts.vacation.fetched += 1;
            }
        }
        Ok(())
    }

    fn write_sieve(&mut self, source: SourceId, paths: &HashMap<i64, String>) -> Result<(), Error> {
        let forward = self
            .loaded
            .user
            .forward
            .then(|| sieve::address(&self.loaded.user.forward_to))
            .flatten()
            .map(|address| (address, self.loaded.user.forward_delete));
        if self.loaded.user.forward
            && forward.is_none()
            && !self.loaded.user.forward_to.trim().is_empty()
        {
            self.notes.push(format!(
                "account forward to {:?} was not copied",
                self.loaded.user.forward_to
            ));
        }
        let filters = self
            .loaded
            .filters
            .iter()
            .map(|filter| Filter {
                title: filter.title.clone(),
                link: filter.link,
                conditions: filter.conditions.clone(),
                actions: filter.actions.clone(),
            })
            .collect::<Vec<_>>();
        let script = sieve::compile(forward, &filters, paths);
        self.notes.extend(script.notes.iter().cloned());
        if script.text.is_empty() {
            let removed = self.delete_missing(source, ObjectType::SieveScript, &HashSet::new())?;
            self.counts.sieve.deleted += removed;
            return Ok(());
        }
        let tx = self.run.archive().transaction()?;
        let store = tx.store();
        let blob = store.blobs().intern(script.text.as_bytes())?;
        let ids = store.b1gmail_ids(source);
        let scripts = store.sieve_scripts();
        let record = SieveScriptRecord {
            name: Some("b1gmail"),
            is_active: true,
            blob,
        };
        if let Some(id) = ids.local_id(ObjectType::SieveScript, SIEVE_KEY)? {
            if scripts.active()? != Some(id) {
                scripts.set_active(None)?;
            }
            Upserted::from(scripts.update(id, &record)?).count(&mut self.counts.sieve);
        } else {
            scripts.set_active(None)?;
            let id = scripts.insert(&record)?;
            ids.insert(ObjectType::SieveScript, SIEVE_KEY, id)?;
            Upserted::Created.count(&mut self.counts.sieve);
        }
        let existing = ids.all(ObjectType::SieveScript)?;
        for (key, local) in existing {
            if key != SIEVE_KEY {
                scripts.delete(local)?;
                ids.delete(ObjectType::SieveScript, &key)?;
                self.counts.sieve.deleted += 1;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn delete_missing(
        &mut self,
        source: SourceId,
        ty: ObjectType,
        kept: &HashSet<String>,
    ) -> Result<u64, Error> {
        let tx = self.run.archive().transaction()?;
        let store = tx.store();
        let ids = store.b1gmail_ids(source);
        let existing = ids.all(ty)?;
        let mut removed = 0;
        for (key, id) in existing {
            if kept.contains(&key) {
                continue;
            }
            match ty {
                ObjectType::Email => store.emails().delete(id)?,
                ObjectType::Mailbox => store.mailboxes().delete(id)?,
                ObjectType::AddressBook => store.address_books().delete(id)?,
                ObjectType::ContactCard => store.contact_cards().delete(id)?,
                ObjectType::Identity => store.identities().delete(id)?,
                ObjectType::SieveScript => store.sieve_scripts().delete(id)?,
                _ => {}
            }
            ids.delete(ty, &key)?;
            removed += 1;
        }
        tx.commit()?;
        Ok(removed)
    }

    fn finish(self, result: Result<(), Error>) -> RunOutcome {
        let Job {
            mut run,
            counts,
            notes,
            ..
        } = self;
        let logger = run.options().logger.clone();
        let summary = run.summary();
        for note in notes {
            logger.warn(format_args!("{note}"));
            summary.not_copied.push(NotCopied::note(note));
        }
        summary.record(&logger, ObjectType::Mailbox, counts.mailbox);
        summary.record(&logger, ObjectType::Email, counts.email);
        summary.record(&logger, ObjectType::AddressBook, counts.book);
        summary.record(&logger, ObjectType::ContactCard, counts.card);
        summary.record(&logger, ObjectType::Identity, counts.identity);
        summary.record(&logger, ObjectType::SieveScript, counts.sieve);
        summary.record(&logger, SummaryType::VacationResponse, counts.vacation);
        match result {
            Ok(()) => run.finish(RetryStats::default(), GcFailure::Warn),
            Err(error) => run.abort(error, RetryStats::default()),
        }
    }
}

fn session_url(import: &B1gMailImport) -> String {
    let mut url = Url::parse("mysql://localhost/").expect("static url");
    let _ = url.set_username(&import.mysql.user);
    let _ = url.set_host(Some(&import.mysql.host));
    let _ = url.set_port(Some(import.mysql.port));
    url.set_path(&format!(
        "/{}",
        import.mysql.database.trim_start_matches('/')
    ));
    url.query_pairs_mut()
        .append_pair("prefix", &import.mysql.prefix);
    url.to_string()
}

fn message_bytes(
    data: &Path,
    user: i64,
    structured: bool,
    mail: &MailRow,
    open: &mut Option<UserBlobs>,
) -> Result<Vec<u8>, Error> {
    if let Some(body) = &mail.body {
        if body != b"file" {
            return Ok(body.clone());
        }
    }
    if mail.blobstorage == 0 {
        let path = locate(data, mail.id, "msg", structured);
        return read_msg(&path, mail.id, mail.size);
    }
    if open.is_none() {
        let path = locate(data, user, "blobdb", structured);
        *open = Some(UserBlobs::open(&path)?);
    }
    match open.as_ref().unwrap().mail(mail.id, mail.size)? {
        Some(bytes) => Ok(bytes),
        None => Err(Error::Partial(format!(
            "mail {} is not in the blob database",
            mail.id
        ))),
    }
}

fn received(mail: &MailRow) -> String {
    let secs = if mail.fetched > 0 {
        mail.fetched
    } else {
        mail.datum
    };
    Rfc3339::from_unix(u64::try_from(secs).unwrap_or(0))
}

fn mailbox_ids(run: &ImportRun, source: SourceId) -> Result<HashMap<i64, LocalId>, Error> {
    let rows = run.store().b1gmail_ids(source).all(ObjectType::Mailbox)?;
    let mut map = HashMap::new();
    for (key, id) in rows {
        if let Ok(folder) = key.parse() {
            map.insert(folder, id);
        }
    }
    Ok(map)
}

fn depth_of(folder: i64, folders: &[PlannedFolder]) -> usize {
    folders
        .iter()
        .find(|planned| planned.id == folder)
        .map(|planned| planned.path.chars().filter(|ch| *ch == '/').count())
        .unwrap_or(0)
}

struct PlannedIdentity {
    key: String,
    name: String,
    email: String,
    text: String,
    html: String,
}

fn identities(loaded: &Loaded) -> Vec<PlannedIdentity> {
    let email = loaded.user.email.clone();
    let display = if loaded.user.display.trim().is_empty() {
        email.clone()
    } else {
        loaded.user.display.trim().to_owned()
    };
    let mut planned = Vec::new();
    let first = loaded.signatures.first();
    planned.push(PlannedIdentity {
        key: "primary".to_owned(),
        name: display.clone(),
        email: email.clone(),
        text: first.map(|sig| sig.text.clone()).unwrap_or_default(),
        html: first.map(|sig| sig.html.clone()).unwrap_or_default(),
    });
    for signature in loaded.signatures.iter().skip(1) {
        let name = if signature.title.trim().is_empty() {
            format!("Signature {}", signature.id)
        } else {
            signature.title.trim().to_owned()
        };
        planned.push(PlannedIdentity {
            key: format!("sig:{}", signature.id),
            name,
            email: email.clone(),
            text: signature.text.clone(),
            html: signature.html.clone(),
        });
    }
    for alias in &loaded.aliases {
        if alias.eq_ignore_ascii_case(&email) {
            continue;
        }
        planned.push(PlannedIdentity {
            key: format!("alias:{alias}"),
            name: display.clone(),
            email: alias.clone(),
            text: String::new(),
            html: String::new(),
        });
    }
    planned
}

fn identity_keys(loaded: &Loaded) -> Vec<String> {
    identities(loaded)
        .into_iter()
        .map(|identity| identity.key)
        .collect()
}

fn count_keys(
    counts: &mut TypeCounts,
    known: &HashSet<String>,
    keys: impl Iterator<Item = String>,
) {
    let mut seen = HashSet::new();
    for key in keys {
        if known.contains(&key) {
            counts.fetched += 1;
        } else {
            counts.created += 1;
            counts.fetched += 1;
        }
        seen.insert(key);
    }
    counts.deleted += known.iter().filter(|key| !seen.contains(*key)).count() as u64;
}

pub(super) fn plan_folders(
    custom: &[FolderRow],
    shared: &HashSet<i64>,
    include: &[Regex],
    exclude: &[Regex],
) -> Vec<PlannedFolder> {
    let mut nodes = system_nodes();
    for folder in custom {
        if folder.intelligent || shared.contains(&folder.id) || folder.id <= 0 {
            continue;
        }
        nodes.push(Node {
            id: folder.id,
            title: folder.title.clone(),
            parent: folder.parent,
            subscribed: folder.subscribed,
            role: None,
        });
    }
    let by_id: HashMap<i64, usize> = nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id, index))
        .collect();
    let mut children: HashMap<i64, Vec<i64>> = HashMap::new();
    for node in &nodes {
        let parent = if by_id.contains_key(&node.parent) {
            node.parent
        } else {
            i64::MIN
        };
        children.entry(parent).or_default().push(node.id);
    }
    let mut order = Vec::new();
    fn walk(
        id: i64,
        children: &HashMap<i64, Vec<i64>>,
        order: &mut Vec<i64>,
        seen: &mut HashSet<i64>,
    ) {
        if !seen.insert(id) {
            return;
        }
        order.push(id);
        if let Some(kids) = children.get(&id) {
            for child in kids {
                walk(*child, children, order, seen);
            }
        }
    }
    let mut seen = HashSet::new();
    for id in children.get(&i64::MIN).cloned().unwrap_or_default() {
        walk(id, &children, &mut order, &mut seen);
    }
    for node in &nodes {
        walk(node.id, &children, &mut order, &mut seen);
    }
    let mut leaves: HashMap<i64, (String, Option<i64>)> = HashMap::new();
    let mut used: HashMap<Option<i64>, HashSet<String>> = HashMap::new();
    for id in &order {
        let node = &nodes[by_id[id]];
        let parent = if by_id.contains_key(&node.parent) {
            Some(node.parent)
        } else {
            None
        };
        let mut leaf = sanitize_title(&node.title, node.id);
        let names = used.entry(parent).or_default();
        if !names.insert(leaf.clone()) {
            leaf = format!("{leaf}-{}", node.id);
            names.insert(leaf.clone());
        }
        leaves.insert(node.id, (leaf, parent));
    }
    let mut paths: HashMap<i64, String> = HashMap::new();
    for id in &order {
        let (leaf, parent) = &leaves[id];
        let path = match parent.and_then(|parent| paths.get(&parent)) {
            Some(parent) => format!("{parent}/{leaf}"),
            None => leaf.clone(),
        };
        paths.insert(*id, path);
    }
    let explicit = |path: &str| include.iter().any(|rule| rule.is_match(path));
    let excluded = |path: &str| exclude.iter().any(|rule| rule.is_match(path));
    let mut under_excluded = HashSet::new();
    for id in &order {
        let parent = leaves[id].1;
        if parent
            .is_some_and(|parent| under_excluded.contains(&parent) || excluded(&paths[&parent]))
        {
            under_excluded.insert(*id);
        }
    }
    let mut keep = HashSet::new();
    for id in order.iter().rev() {
        let path = &paths[id];
        if excluded(path) {
            continue;
        }
        if under_excluded.contains(id) {
            if explicit(path) {
                keep.insert(*id);
            }
            continue;
        }
        let child_kept = children
            .get(id)
            .is_some_and(|kids| kids.iter().any(|kid| keep.contains(kid)));
        if include.is_empty() || explicit(path) || child_kept {
            keep.insert(*id);
        }
    }
    let mut planned = Vec::new();
    let mut placed: HashMap<i64, String> = HashMap::new();
    let mut used_at: HashMap<Option<i64>, HashSet<String>> = HashMap::new();
    for id in &order {
        if !keep.contains(id) {
            continue;
        }
        let node = &nodes[by_id[id]];
        let parent = leaves[id].1.filter(|parent| keep.contains(parent));
        let mut leaf = sanitize_title(&node.title, node.id);
        let names = used_at.entry(parent).or_default();
        if !names.insert(leaf.clone()) {
            leaf = format!("{leaf}-{}", node.id);
            names.insert(leaf.clone());
        }
        let path = match parent.and_then(|parent| placed.get(&parent)) {
            Some(parent) => format!("{parent}/{leaf}"),
            None => leaf.clone(),
        };
        placed.insert(node.id, path.clone());
        planned.push(PlannedFolder {
            id: node.id,
            name: leaf,
            path,
            parent,
            role: node.role,
            subscribed: node.subscribed || node.role.is_some(),
        });
    }
    planned
}

fn system_nodes() -> Vec<Node> {
    vec![
        Node {
            id: INBOX,
            title: "INBOX".to_owned(),
            parent: i64::MIN,
            subscribed: true,
            role: Some("inbox"),
        },
        Node {
            id: SENT,
            title: "Sent".to_owned(),
            parent: i64::MIN,
            subscribed: true,
            role: Some("sent"),
        },
        Node {
            id: DRAFTS,
            title: "Drafts".to_owned(),
            parent: i64::MIN,
            subscribed: true,
            role: Some("drafts"),
        },
        Node {
            id: SPAM,
            title: "Spam".to_owned(),
            parent: i64::MIN,
            subscribed: true,
            role: Some("junk"),
        },
        Node {
            id: TRASH,
            title: "Trash".to_owned(),
            parent: i64::MIN,
            subscribed: true,
            role: Some("trash"),
        },
    ]
}

fn sanitize_title(title: &str, id: i64) -> String {
    let cleaned = title.trim().replace('/', "-");
    if cleaned.is_empty() {
        format!("folder-{id}")
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::plan_folders;
    use crate::import::b1gmail::db::FolderRow;

    fn folder(id: i64, title: &str, parent: i64) -> FolderRow {
        FolderRow {
            id,
            title: title.to_owned(),
            parent,
            subscribed: true,
            intelligent: false,
        }
    }

    #[test]
    fn shared_and_intelligent_folders_are_left_out() {
        let custom = vec![
            folder(9, "News", -128),
            folder(10, "Shared", -128),
            FolderRow {
                intelligent: true,
                ..folder(11, "Unread", -128)
            },
        ];
        let mut shared = HashSet::new();
        shared.insert(10);
        let planned = plan_folders(&custom, &shared, &[], &[]);
        let paths: Vec<_> = planned.iter().map(|folder| folder.path.as_str()).collect();
        assert!(paths.contains(&"INBOX"));
        assert!(paths.contains(&"News"));
        assert!(!paths.iter().any(|path| path.contains("Shared")));
        assert!(!paths.iter().any(|path| path.contains("Unread")));
        assert_eq!(
            planned.iter().find(|folder| folder.id == 0).unwrap().role,
            Some("inbox")
        );
    }

    #[test]
    fn slash_in_a_title_becomes_a_dash_and_children_nest() {
        let custom = vec![folder(4, "A/B", 0), folder(5, "Child", 4)];
        let planned = plan_folders(&custom, &HashSet::new(), &[], &[]);
        let child = planned.iter().find(|folder| folder.id == 5).unwrap();
        assert_eq!(child.path, "INBOX/A-B/Child");
        assert_eq!(child.parent, Some(4));
    }

    #[test]
    fn excluded_parent_drops_children_unless_one_is_included() {
        let custom = vec![
            folder(4, "News", -128),
            folder(5, "Keep", 4),
            folder(6, "Drop", 4),
        ];
        let include = vec![regex::Regex::new("^News/Keep$").unwrap()];
        let exclude = vec![regex::Regex::new("^News$").unwrap()];
        let planned = plan_folders(&custom, &HashSet::new(), &include, &exclude);
        let paths: HashSet<_> = planned.iter().map(|folder| folder.path.clone()).collect();
        assert!(paths.contains("Keep"));
        assert!(
            !paths
                .iter()
                .any(|path| path == "News" || path.contains("Drop"))
        );
        assert_eq!(
            planned.iter().find(|folder| folder.id == 5).unwrap().parent,
            None
        );
    }

    #[test]
    fn synthetic_account_round_trips_and_a_second_run_adds_nothing() {
        use std::io::Write;

        use flate2::Compression;
        use flate2::write::ZlibEncoder;
        use rusqlite::Connection;
        use tempfile::TempDir;

        use super::{Autoresponder, FilterParts, Loaded, Prefs, SignatureRow, UserRecord, execute};
        use crate::archive::Archive;
        use crate::archive::sources::{SourceKey, SourceKind};
        use crate::import::b1gmail::sieve::{AND, Action, CONTAINS, Condition, MOVE, SUBJECT};
        use crate::import::b1gmail::vcard::Contact;
        use crate::import::b1gmail::{B1gMailImport, MysqlConfig};
        use crate::logging::{Level, Logger, Sink};
        use crate::sync::RunOptions;
        use crate::types::ObjectType;

        let root = TempDir::new().unwrap();
        let raw = b"From: ada@example.test\r\nSubject: stored\r\n\r\nhello\r\n";
        std::fs::write(root.path().join("3.msg"), raw).unwrap();
        let blobdb = root.path().join("7.blobdb");
        let conn = Connection::open(&blobdb).unwrap();
        conn.execute_batch(
            "CREATE TABLE blobs (type INTEGER, id INTEGER, flags INTEGER, size INTEGER, data BLOB, PRIMARY KEY(type, id))",
        )
        .unwrap();
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(8));
        encoder.write_all(raw).unwrap();
        let compressed = encoder.finish().unwrap();
        conn.execute(
            "INSERT INTO blobs (type, id, flags, size, data) VALUES (0, 8, 1, ?1, ?2)",
            rusqlite::params![raw.len() as i64, compressed],
        )
        .unwrap();
        drop(conn);

        let loaded = Loaded {
            user: UserRecord {
                id: 7,
                email: "ada@example.test".to_owned(),
                display: "Ada Lovelace".to_owned(),
                forward: false,
                forward_to: String::new(),
                forward_delete: false,
            },
            prefs: Prefs {
                structured: false,
                has_body: true,
            },
            folders: vec![folder(9, "News", -128), folder(10, "Shared", -128)],
            shared: HashSet::from([10]),
            mails: vec![
                crate::import::b1gmail::db::MailRow {
                    id: 3,
                    folder: 0,
                    flags: 0,
                    fetched: 1_700_000_000,
                    datum: 0,
                    size: raw.len() as i64,
                    blobstorage: 0,
                    body: None,
                },
                crate::import::b1gmail::db::MailRow {
                    id: 8,
                    folder: 9,
                    flags: 16,
                    fetched: 0,
                    datum: 1_700_000_100,
                    size: raw.len() as i64,
                    blobstorage: 1,
                    body: None,
                },
                crate::import::b1gmail::db::MailRow {
                    id: 11,
                    folder: 10,
                    flags: 0,
                    fetched: 1,
                    datum: 1,
                    size: 4,
                    blobstorage: 0,
                    body: Some(b"skip".to_vec()),
                },
                crate::import::b1gmail::db::MailRow {
                    id: 12,
                    folder: 0,
                    flags: 1,
                    fetched: 1,
                    datum: 1,
                    size: 3,
                    blobstorage: 1,
                    body: None,
                },
            ],
            contacts: vec![Contact {
                id: 4,
                first: "Grace".to_owned(),
                last: "Hopper".to_owned(),
                salutation: String::new(),
                company: String::new(),
                position: String::new(),
                street: String::new(),
                zip: String::new(),
                city: String::new(),
                country: String::new(),
                tel: String::new(),
                fax: String::new(),
                mobile: String::new(),
                email: "grace@example.test".to_owned(),
                work_street: String::new(),
                work_zip: String::new(),
                work_city: String::new(),
                work_country: String::new(),
                work_tel: String::new(),
                work_fax: String::new(),
                work_mobile: String::new(),
                work_email: String::new(),
                web: String::new(),
                comment: String::new(),
                birthday: 0,
                uid: String::new(),
                picture: Vec::new(),
                groups: vec!["Crew".to_owned()],
            }],
            signatures: vec![SignatureRow {
                id: 1,
                title: "Work".to_owned(),
                text: "-- Ada".to_owned(),
                html: String::new(),
            }],
            autoresponder: Some(Autoresponder {
                active: false,
                subject: "Away".to_owned(),
                body: "Back Monday".to_owned(),
            }),
            aliases: vec!["ada.alias@example.test".to_owned()],
            filters: vec![FilterParts {
                id: 1,
                title: "news".to_owned(),
                link: AND,
                conditions: vec![Condition {
                    field: SUBJECT,
                    op: CONTAINS,
                    val: "newsletter".to_owned(),
                }],
                actions: vec![Action {
                    op: MOVE,
                    val: 9,
                    text: String::new(),
                }],
            }],
        };
        let import = B1gMailImport {
            mysql: MysqlConfig {
                host: "127.0.0.1".to_owned(),
                port: 3306,
                user: "reader".to_owned(),
                password: zeroize::Zeroizing::new("secret".to_owned()),
                database: "mail".to_owned(),
                prefix: "bm60_".to_owned(),
                tls: false,
            },
            data: root.path().to_path_buf(),
            account: "ada@example.test".to_owned(),
            include: Vec::new(),
            exclude: Vec::new(),
            source_change: crate::archive::sources::SourceChange::Reject,
        };
        let archive_path = root.path().join("archive.sqlite");
        let options = || {
            RunOptions::new(
                archive_path.clone(),
                Logger::new(Level::Quiet).with_sink(Sink::Discard),
            )
        };
        let first = execute(&import, root.path(), loaded.clone(), options());
        assert!(first.error.is_none(), "{:?}", first.error);
        assert_eq!(first.summary.get(ObjectType::Email).unwrap().failed, 1);
        assert_eq!(first.summary.get(ObjectType::Email).unwrap().skipped, 1);
        assert_eq!(first.summary.get(ObjectType::Email).unwrap().created, 2);

        let archive = Archive::open(&archive_path).unwrap();
        let store = archive.store();
        let source = store.sources().of_kind(SourceKind::B1gMail).unwrap()[0];
        let names: Vec<String> = store
            .connection()
            .prepare("SELECT name FROM mailboxes ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(names.iter().any(|name| name == "News"));
        assert!(!names.iter().any(|name| name == "Shared"));
        for (key, flags) in [("3", r#"["$seen"]"#), ("8", r#"["$flagged","$seen"]"#)] {
            let local = store
                .b1gmail_ids(source)
                .local_id(ObjectType::Email, key)
                .unwrap()
                .unwrap();
            let (blob, keywords) = store.emails().keywords(local).unwrap().unwrap();
            assert_eq!(keywords, flags);
            assert_eq!(store.blobs().bytes(blob).unwrap().unwrap(), raw);
        }
        assert!(
            store
                .b1gmail_ids(source)
                .local_id(ObjectType::Email, "11")
                .unwrap()
                .is_none()
        );
        let card: String = store
            .connection()
            .query_row("SELECT data FROM contact_cards", [], |row| row.get(0))
            .unwrap();
        assert!(card.contains("Crew"));
        let script_blob: i64 = store
            .connection()
            .query_row(
                "SELECT blob_id FROM sieve_scripts WHERE is_active = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let script = store
            .blobs()
            .bytes(crate::archive::BlobId::from_raw(script_blob))
            .unwrap()
            .unwrap();
        let script = String::from_utf8(script).unwrap();
        assert!(script.contains("fileinto \"News\""));
        let vacation = store.vacation().load().unwrap().unwrap();
        assert!(!vacation.is_enabled);
        assert_eq!(vacation.subject.as_deref(), Some("Away"));
        let key = SourceKey {
            kind: SourceKind::B1gMail,
            url: "mysql://reader@127.0.0.1:3306/mail?prefix=bm60_",
            account_id: "ada@example.test",
        };
        assert_eq!(store.sources().find(&key).unwrap(), Some(source));
        drop(archive);

        let second = execute(&import, root.path(), loaded, options());
        assert!(second.error.is_none(), "{:?}", second.error);
        for ty in [
            ObjectType::Email,
            ObjectType::Mailbox,
            ObjectType::ContactCard,
            ObjectType::Identity,
            ObjectType::SieveScript,
        ] {
            let counts = second.summary.get(ty).unwrap();
            assert_eq!(counts.created, 0, "{ty:?}");
            assert_eq!(counts.updated, 0, "{ty:?}");
            assert_eq!(counts.deleted, 0, "{ty:?}");
        }
    }
}
