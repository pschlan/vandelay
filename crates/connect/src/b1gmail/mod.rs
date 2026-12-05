/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use smallvec::{SmallVec, smallvec};
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::import::Import;
use vandelay_engine::import::b1gmail::{
    B1gMailImport, Directory, MysqlConfig, account_folders, directory,
};
use vandelay_engine::net::http::TlsPolicy;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use zeroize::Zeroizing;

use crate::error::ConnectError;
use crate::mail::Login;
use crate::model::{
    Access, AccessCheck, AccountAccess, Capabilities, Configured, Credential, Cx, DkimKey,
    Inventory, Loss, Method, Pacing, PasswordSource, Principal, PrincipalKind, Reason, Settings,
    SettingsCarrier, Surfaces,
};
use crate::plan::{self, HostAccessPlan, PlanSecrets, SecretRef, SecretSlot};

const DEFAULT_PORT: u16 = 3306;
const DEFAULT_PREFIX: &str = "bm60_";

fn default_port() -> u16 {
    DEFAULT_PORT
}

fn default_prefix() -> String {
    DEFAULT_PREFIX.to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub user: String,
    pub password: SecretRef,
    pub database: String,
    #[serde(default = "default_prefix")]
    pub prefix: String,
    pub data: PathBuf,
    #[serde(default)]
    pub tls: bool,
}

impl Plan {
    pub fn secrets(&self) -> PlanSecrets<'_> {
        let mut secrets = PlanSecrets::new();
        secrets.push((SecretSlot::MasterPassword, &self.password));
        secrets
    }

    pub fn tls_policy(&self) -> TlsPolicy {
        TlsPolicy::Verify
    }

    pub fn host(&self) -> Option<&HostAccessPlan> {
        None
    }

    pub fn resolve_paths(&mut self, project_root: &Path) {
        self.password.resolve_paths(project_root);
        plan::resolve(project_root, &mut self.data);
    }
}

pub struct Source {
    mysql: MysqlConfig,
    data: PathBuf,
    directory: Directory,
}

impl Source {
    pub fn from_plan(plan: &Plan, cx: &Cx<'_>) -> Result<Source, ConnectError> {
        let secret = cx.secret(SecretSlot::MasterPassword, &plan.password)?;
        let mysql = MysqlConfig {
            host: plan.host.clone(),
            port: plan.port,
            user: plan.user.clone(),
            password: Zeroizing::new(secret.expose().to_owned()),
            database: plan.database.clone(),
            prefix: plan.prefix.clone(),
            tls: plan.tls,
        };
        let found = directory(&mysql)?;
        Ok(Source {
            mysql,
            data: plan.data.clone(),
            directory: found,
        })
    }

    pub fn probe(&self, _cx: &Cx<'_>) -> Result<Capabilities, ConnectError> {
        let sql = Access::Yes(Method::B1gMailSql);
        Ok(Capabilities {
            surfaces: Surfaces {
                mail: sql.clone(),
                sieve: sql.clone(),
                calendars: Access::No(Reason::NotProvided),
                contacts: sql.clone(),
                files: Access::No(Reason::NotProvided),
                settings: sql.clone(),
                hashes: Access::No(Reason::NotProvided),
                dkim: Access::No(Reason::NotProvided),
                discovery: sql,
            },
            settings_carrier: SettingsCarrier::Separate,
            pacing: Pacing::Unlimited,
            host_connections: None,
        })
    }

    pub fn inventory(&self, _cx: &Cx<'_>) -> Result<Inventory, ConnectError> {
        let mut domains = Vec::new();
        let mut losses = Vec::new();
        for name in &self.directory.domains {
            match DomainName::parse(name) {
                Ok(name) => domains.push(crate::model::Domain::new(name)),
                Err(_) => losses.push(Loss::directory(format_args!(
                    "domain {name:?} was not copied"
                ))),
            }
        }
        domains.sort_by(|left, right| left.name.cmp(&right.name));
        domains.dedup_by(|left, right| left.name == right.name);
        let mut principals = Vec::new();
        for account in &self.directory.accounts {
            let Ok(address) = EmailAddress::parse(&account.email) else {
                losses.push(Loss::directory(format_args!(
                    "account {:?} was not copied",
                    account.email
                )));
                continue;
            };
            let mut principal = Principal::new(PrincipalKind::User, address);
            if !account.display.trim().is_empty() {
                principal.display = Some(account.display.trim().into());
            }
            principal.disabled = account.disabled;
            principal.quota = account.quota;
            principal.identity_quota = account.identity_quota;
            principal.password = PasswordSource::None;
            for alias in &account.aliases {
                match EmailAddress::parse(alias) {
                    Ok(alias) if alias != principal.address => principal.add_alias(alias),
                    Ok(_) => {}
                    Err(_) => losses.push(Loss::directory(format_args!(
                        "alias {alias:?} of {} was not copied",
                        principal.address
                    ))),
                }
            }
            principals.push(principal);
        }
        principals.sort_by(|left, right| left.address.cmp(&right.address));
        Ok(Inventory {
            domains,
            principals,
            memberships: Vec::new(),
            losses,
        })
    }

    pub fn access(&self, account: &Principal, _cx: &Cx<'_>) -> Result<AccountAccess, ConnectError> {
        if account.disabled {
            return Ok(AccountAccess::disabled(account));
        }
        if !self
            .directory
            .accounts
            .iter()
            .any(|row| row.email.eq_ignore_ascii_case(account.address.as_str()))
        {
            return Err(ConnectError::UnknownAccount(
                account.address.as_str().into(),
            ));
        }
        let import = B1gMailImport {
            mysql: MysqlConfig {
                host: self.mysql.host.clone(),
                port: self.mysql.port,
                user: self.mysql.user.clone(),
                password: self.mysql.password.clone(),
                database: self.mysql.database.clone(),
                prefix: self.mysql.prefix.clone(),
                tls: self.mysql.tls,
            },
            data: self.data.clone(),
            account: account.address.as_str().to_owned(),
            include: Vec::new(),
            exclude: Vec::new(),
            source_change: SourceChange::Reject,
        };
        Ok(AccountAccess {
            imports: smallvec![Configured {
                import: Import::from(import),
                budgets: SmallVec::new(),
            }],
            losses: Vec::new(),
        })
    }

    pub fn check_access(
        &self,
        account: &Principal,
        _cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        if account.disabled {
            return Login::Passwordless.disabled_check(account);
        }
        let folders = account_folders(&self.mysql, account.address.as_str())?;
        Ok(AccessCheck {
            login: crate::model::LoginForm::Passwordless,
            inbox: folders.is_some(),
            folders: u32::try_from(folders.unwrap_or(0)).unwrap_or(u32::MAX),
            sieve: Access::Yes(Method::B1gMailSql),
            dav: Access::No(Reason::NotProvided),
            settings: Access::Yes(Method::B1gMailSql),
        })
    }

    pub fn credential(
        &self,
        _account: &Principal,
        _cx: &Cx<'_>,
    ) -> Result<Credential, ConnectError> {
        Ok(Credential::None)
    }

    pub fn settings(&self, account: &Principal, _cx: &Cx<'_>) -> Result<Settings, ConnectError> {
        Ok(Settings {
            rows: None,
            losses: vec![Loss::setting(format_args!(
                "{} keeps an md5 password hash Stalwart cannot check, so the account gets a temporary password",
                account.address
            ))],
        })
    }

    pub fn dkim(
        &self,
        _domain: &DomainName,
        _cx: &Cx<'_>,
    ) -> Result<Option<DkimKey>, ConnectError> {
        Ok(None)
    }
}
