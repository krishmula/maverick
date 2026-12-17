//! Finds and caches email addresses for people Maverick tracks across the Jobs tab and Posts tab.
//!
//! Lookup runs as a waterfall from free local sources to enrichment APIs and public web fallbacks:
//! 1. Local data: LinkedIn `Connections.csv` export, hiring-post text, and job description text.
//! 2. Enrichment APIs (when configured in Keychain): Apollo.io, then Hunter.io.
//! 3. Free public/browser sources: LinkedIn Contact Info (when Chrome is connected) and GitHub.
//! 4. Company domain + email pattern inference (marked `likely`, never `verified`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use jiff::Timestamp;
use rusqlite::{OptionalExtension as _, params};
use serde_json::{Value, json};

use crate::bridge::Bridge;
use crate::credentials::{self, Password};
use crate::http;
use crate::jobs::stored_enum;
use crate::linkedin::{self, Reader, company_key, same_company};
use crate::store::{Store, StoreError, stored};

/// Keychain service holding optional API keys for email enrichment providers.
pub const KEY_SERVICE: &str = "dev.maverick.email-key";

/// How long a `not_found` result is cached before an automatic lookup retries.
const NOT_FOUND_TTL: jiff::SignedDuration = jiff::SignedDuration::from_hours(24 * 7);

stored_enum! {
    /// How confident Maverick is in a stored email lookup result.
    EmailStatus {
        Verified => "verified",
        Likely => "likely",
        NotFound => "not_found",
    }
}

impl EmailStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Likely => "likely",
            Self::NotFound => "not found",
        }
    }
}

stored_enum! {
    /// Where a stored email lookup came from.
    EmailSource {
        PostText => "post_text",
        PostingText => "posting_text",
        Connections => "connections",
        LinkedIn => "linkedin",
        GitHub => "github",
        Apollo => "apollo",
        Hunter => "hunter",
        Pattern => "pattern",
    }
}

impl EmailSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::PostText => "post",
            Self::PostingText => "posting",
            Self::Connections => "connections",
            Self::LinkedIn => "linkedin",
            Self::GitHub => "github",
            Self::Apollo => "apollo",
            Self::Hunter => "hunter",
            Self::Pattern => "pattern",
        }
    }
}

stored_enum! {
    /// Common corporate email local-part patterns.
    EmailPattern {
        FirstLast => "first.last",
        First => "first",
        FLast => "flast",
        FirstL => "firstl",
        FirstUnderscoreLast => "first_last",
        FirstLastConcat => "firstlast",
    }
}

impl EmailPattern {
    /// Parses Hunter's pattern syntax such as `{first}.{last}` or `{f}{last}`.
    pub fn from_hunter(pattern: &str) -> Option<Self> {
        match pattern.trim().to_ascii_lowercase().as_str() {
            "{first}.{last}" => Some(Self::FirstLast),
            "{first}" => Some(Self::First),
            "{f}{last}" => Some(Self::FLast),
            "{first}{l}" => Some(Self::FirstL),
            "{first}_{last}" => Some(Self::FirstUnderscoreLast),
            "{first}{last}" => Some(Self::FirstLastConcat),
            _ => None,
        }
    }
}

/// One cached email lookup result for a person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmailRecord {
    pub person_key: String,
    pub email: Option<String>,
    pub status: EmailStatus,
    pub source: EmailSource,
    pub checked_at: Timestamp,
}

impl EmailRecord {
    pub fn has_email(&self) -> bool {
        self.email.as_deref().is_some_and(|email| !email.trim().is_empty()) && self.status != EmailStatus::NotFound
    }
}

/// Cached email domain and optional naming pattern for a company.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanyDomain {
    pub company: String,
    pub domain: String,
    pub pattern: Option<EmailPattern>,
    pub found_at: Timestamp,
}

/// Who to look up an email for, with any context Maverick already holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookupTarget {
    pub name: String,
    pub company: String,
    pub profile_url: Option<String>,
    pub post_link: Option<String>,
    pub posting_address: Option<String>,
    pub extra_text: Option<String>,
}

impl LookupTarget {
    pub fn key(&self) -> String {
        person_key(self.profile_url.as_deref(), &self.name, &self.company)
    }
}

/// Canonical cache key for a person: their normalized LinkedIn profile URL when known, or a
/// normalized `named:<name>|<company>` fallback.
pub fn person_key(profile_url: Option<&str>, name: &str, company: &str) -> String {
    if let Some(url) = profile_url.filter(|url| url.contains("/in/")) {
        return linkedin::profile_address(url);
    }
    named_key(name, company)
}

/// Fallback key for a person before their LinkedIn profile URL is known.
pub fn named_key(name: &str, company: &str) -> String {
    format!("named:{}|{}", company_key(name), company_key(company))
}

/// Enrichment APIs Maverick can call when the user stores an API key in Settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EnrichmentProvider {
    Apollo,
    Hunter,
}

impl EnrichmentProvider {
    pub const ALL: [Self; 2] = [Self::Apollo, Self::Hunter];

    pub fn name(self) -> &'static str {
        match self {
            Self::Apollo => "Apollo",
            Self::Hunter => "Hunter",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Apollo => "apollo",
            Self::Hunter => "hunter",
        }
    }

    pub fn help(self) -> &'static str {
        match self {
            Self::Apollo => "Create an API key in Apollo under Settings -> Integrations -> API.",
            Self::Hunter => "Create an API key at hunter.io/api-keys.",
        }
    }
}

/// Whether an enrichment API key is stored and works.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderStatus {
    Ready(String),
    Present(String),
    Missing(String),
    Failed(String),
}

pub async fn stored_key(provider: EnrichmentProvider) -> Result<Option<Password>, String> {
    credentials::secret(KEY_SERVICE, provider.name()).await
}

pub async fn save_key(provider: EnrichmentProvider, key: &Password) -> Result<(), String> {
    credentials::store(KEY_SERVICE, provider.name(), key).await
}

pub async fn forget_key(provider: EnrichmentProvider) -> Result<(), String> {
    credentials::forget(KEY_SERVICE, provider.name()).await
}

/// Quick local check at no cost: is a Keychain API key stored for `provider`.
pub async fn look(provider: EnrichmentProvider) -> ProviderStatus {
    match stored_key(provider).await {
        Ok(Some(_)) => ProviderStatus::Present("key stored".to_owned()),
        Ok(None) => ProviderStatus::Missing("no key".to_owned()),
        Err(error) => ProviderStatus::Failed(error),
    }
}

/// Live check that validates the stored key against `provider`'s auth/account endpoint.
pub async fn check(provider: EnrichmentProvider) -> ProviderStatus {
    let key = match stored_key(provider).await {
        Ok(Some(key)) => key,
        Ok(None) => return ProviderStatus::Missing("no key".to_owned()),
        Err(error) => return ProviderStatus::Failed(error),
    };
    let result = match provider {
        EnrichmentProvider::Apollo => http::get(
            "Apollo",
            "https://api.apollo.io/api/v1/auth/health",
            &[("X-Api-Key", key.reveal())],
        )
        .await
        .and_then(|reply| {
            if reply["is_logged_in"].as_bool() == Some(true) || reply["healthy"].as_bool() == Some(true) {
                Ok("key works".to_owned())
            } else {
                Err("Apollo did not accept this key".to_owned())
            }
        }),
        EnrichmentProvider::Hunter => {
            let url = format!(
                "https://api.hunter.io/v2/account?api_key={}",
                http::form_encoded(key.reveal())
            );
            http::get("Hunter", &url, &[]).await.map(|reply| {
                let left = reply["data"]["requests"]["searches"]["available"]
                    .as_i64()
                    .and_then(|avail| {
                        let used = reply["data"]["requests"]["searches"]["used"].as_i64()?;
                        Some((avail - used).max(0))
                    });
                match left {
                    Some(left) => format!("key works · {left} searches left"),
                    None => "key works".to_owned(),
                }
            })
        }
    };
    match result {
        Ok(detail) => ProviderStatus::Ready(detail),
        Err(error) => ProviderStatus::Failed(error),
    }
}

impl Store {
    /// Stores or updates a person's cached email lookup.
    pub fn save_person_email(&self, record: &EmailRecord) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO person_emails (person_key, email, status, source, checked_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (person_key) DO UPDATE SET
                 email = excluded.email,
                 status = excluded.status,
                 source = excluded.source,
                 checked_at = excluded.checked_at",
            params![
                record.person_key,
                record.email,
                record.status.as_str(),
                record.source.as_str(),
                record.checked_at.to_string(),
            ],
        )?;
        Ok(())
    }

    /// Reads every cached person email, keyed by `person_key`.
    pub fn person_emails(&self) -> Result<HashMap<String, EmailRecord>, StoreError> {
        let mut select = self
            .db
            .prepare("SELECT person_key, email, status, source, checked_at FROM person_emails")?;
        let rows = select.query_map([], |row| {
            let key: String = row.get(0)?;
            Ok((
                key.clone(),
                EmailRecord {
                    person_key: key,
                    email: row.get(1)?,
                    status: stored(row, 2, EmailStatus::parse)?,
                    source: stored(row, 3, EmailSource::parse)?,
                    checked_at: stored(row, 4, |text| text.parse().ok())?,
                },
            ))
        })?;
        rows.collect()
    }

    /// Reads the cached email record for one `person_key`, if any.
    pub fn person_email(&self, key: &str) -> Result<Option<EmailRecord>, StoreError> {
        self.db
            .query_row(
                "SELECT person_key, email, status, source, checked_at FROM person_emails WHERE person_key = ?1",
                [key],
                |row| {
                    Ok(EmailRecord {
                        person_key: row.get(0)?,
                        email: row.get(1)?,
                        status: stored(row, 2, EmailStatus::parse)?,
                        source: stored(row, 3, EmailSource::parse)?,
                        checked_at: stored(row, 4, |text| text.parse().ok())?,
                    })
                },
            )
            .optional()
    }

    /// Stores a company's email domain and optional naming pattern.
    /// Keeps an already-known pattern if the new update has `pattern: None`.
    pub fn save_company_domain(&self, entry: &CompanyDomain) -> Result<(), StoreError> {
        let key = company_key(&entry.company);
        if key.is_empty() || entry.domain.trim().is_empty() {
            return Ok(());
        }
        self.db.execute(
            "INSERT INTO company_domains (company, domain, pattern, found_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (company) DO UPDATE SET
                 domain = excluded.domain,
                 pattern = COALESCE(excluded.pattern, company_domains.pattern),
                 found_at = excluded.found_at",
            params![
                key,
                entry.domain.trim().to_ascii_lowercase(),
                entry.pattern.map(EmailPattern::as_str),
                entry.found_at.to_string(),
            ],
        )?;
        Ok(())
    }

    /// Reads the cached domain and pattern for `company`, if known.
    pub fn company_domain(&self, company: &str) -> Result<Option<CompanyDomain>, StoreError> {
        let key = company_key(company);
        if key.is_empty() {
            return Ok(None);
        }
        self.db
            .query_row(
                "SELECT company, domain, pattern, found_at FROM company_domains WHERE company = ?1",
                [key],
                |row| {
                    let pattern: Option<String> = row.get(2)?;
                    Ok(CompanyDomain {
                        company: row.get(0)?,
                        domain: row.get(1)?,
                        pattern: pattern.as_deref().and_then(EmailPattern::parse),
                        found_at: stored(row, 3, |text| text.parse().ok())?,
                    })
                },
            )
            .optional()
    }

    /// Learns a company's domain and naming pattern from a known corporate email for `name`.
    pub fn learn_company_from_email(
        &self,
        company: &str,
        name: &str,
        email: &str,
        at: Timestamp,
    ) -> Result<(), StoreError> {
        let Some((_, domain)) = email.split_once('@') else {
            return Ok(());
        };
        let domain = domain.trim().to_ascii_lowercase();
        if domain.is_empty() || is_freemail(&domain) {
            return Ok(());
        }
        let pattern = infer_pattern(name, email).map(|(_, pattern)| pattern);
        self.save_company_domain(&CompanyDomain {
            company: company.to_owned(),
            domain,
            pattern,
            found_at: at,
        })
    }

    /// Populates `person_emails` and `company_domains` from free local sources already in SQLite:
    /// LinkedIn `Connections.csv` emails and email addresses written inside read hiring posts.
    /// Never overwrites an already-verified email. Returns how many records were added or upgraded.
    pub fn sync_local_emails(&self, now: Timestamp) -> Result<usize, StoreError> {
        let existing = self.person_emails()?;
        let mut updated = 0usize;

        let mut save_if_better =
            |key: String, email: String, source: EmailSource, company: &str, name: &str| -> Result<(), StoreError> {
                let already_verified = existing
                    .get(&key)
                    .is_some_and(|saved| saved.status == EmailStatus::Verified && saved.has_email());
                if !already_verified {
                    self.save_person_email(&EmailRecord {
                        person_key: key,
                        email: Some(email.clone()),
                        status: EmailStatus::Verified,
                        source,
                        checked_at: now,
                    })?;
                    self.learn_company_from_email(company, name, &email, now)?;
                    updated += 1;
                }
                Ok(())
            };

        // 1. LinkedIn Connections.csv emails.
        for connection in self.connections()? {
            let Some(email) = connection
                .email
                .as_deref()
                .map(str::trim)
                .filter(|email| is_valid_email(email))
                .map(str::to_ascii_lowercase)
            else {
                continue;
            };
            let name = connection.name();
            let key = person_key(connection.profile_url.as_deref(), &name, &connection.company);
            save_if_better(key, email, EmailSource::Connections, &connection.company, &name)?;
        }

        // 2. Emails written directly in hiring-post text.
        let mut post_companies: HashMap<String, String> = HashMap::new();
        for post in self.hiring_posts()? {
            post_companies.insert(post.post_link, post.company);
        }
        let mut select = self
            .db
            .prepare("SELECT post_link, poster, poster_url, text FROM post_readings")?;
        let readings: Vec<(String, String, Option<String>, String)> = select
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
            .collect::<Result<_, _>>()?;
        for (post_link, poster, poster_url, text) in readings {
            let company = post_companies.get(&post_link).map(String::as_str).unwrap_or("");
            let Some(email) = best_email_in_text(&text, &poster, company, true) else {
                continue;
            };
            let key = person_key(poster_url.as_deref(), &poster, company);
            save_if_better(key, email, EmailSource::PostText, company, &poster)?;
        }

        Ok(updated)
    }
}

/// Runs the full email-finding waterfall for `target`, caching the result in SQLite.
///
/// When `force` is false, a fresh cached result is returned immediately. When `force` is true,
/// external providers and fallbacks are tried again (useful after adding an API key or connecting
/// Chrome, or to upgrade a pattern guess).
pub async fn find_email(
    database: &Path,
    bridge: Option<Arc<Bridge>>,
    target: &LookupTarget,
    force: bool,
) -> Result<EmailRecord, String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let now = Timestamp::now();
    let key = target.key();
    let fallback_key = named_key(&target.name, &target.company);

    // 0. Check cache.
    if !force {
        let store = Store::open(database).map_err(said)?;
        let cached = store.person_email(&key).map_err(said)?.or_else(|| {
            if fallback_key != key {
                store.person_email(&fallback_key).ok().flatten()
            } else {
                None
            }
        });
        if let Some(record) = cached {
            let fresh_not_found =
                record.status == EmailStatus::NotFound && now.duration_since(record.checked_at) < NOT_FOUND_TTL;
            if record.has_email() || fresh_not_found {
                return Ok(record);
            }
        }
    }

    // 1. Tier 0: Free local sources (Connections.csv, post text, extra posting text).
    if let Some((email, source)) = find_local(database, target).map_err(said)? {
        let record = EmailRecord {
            person_key: key,
            email: Some(email.clone()),
            status: EmailStatus::Verified,
            source,
            checked_at: now,
        };
        let store = Store::open(database).map_err(said)?;
        store.save_person_email(&record).map_err(said)?;
        store
            .learn_company_from_email(&target.company, &target.name, &email, now)
            .map_err(said)?;
        return Ok(record);
    }

    // Seed any domain we can immediately derive from the posting URL before API calls.
    if let Some(domain) = target.posting_address.as_deref().and_then(domain_from_url)
        && let Ok(store) = Store::open(database)
    {
        let _ = store.save_company_domain(&CompanyDomain {
            company: target.company.clone(),
            domain,
            pattern: None,
            found_at: now,
        });
    }

    let known_domain = Store::open(database)
        .ok()
        .and_then(|store| store.company_domain(&target.company).ok().flatten())
        .map(|entry| entry.domain);

    let mut errors: Vec<String> = Vec::new();

    // 2. Tier 2: Paid enrichment APIs (when configured in Keychain).
    match stored_key(EnrichmentProvider::Apollo).await {
        Ok(Some(key_secret)) => match apollo_lookup(&key_secret, target, known_domain.as_deref()).await {
            Ok(Some(hit)) => {
                let record = EmailRecord {
                    person_key: key,
                    email: Some(hit.email.clone()),
                    status: hit.status,
                    source: EmailSource::Apollo,
                    checked_at: now,
                };
                let store = Store::open(database).map_err(said)?;
                store.save_person_email(&record).map_err(said)?;
                if let Some(domain) = hit.domain {
                    let _ = store.save_company_domain(&CompanyDomain {
                        company: target.company.clone(),
                        domain,
                        pattern: infer_pattern(&target.name, &hit.email).map(|(_, pattern)| pattern),
                        found_at: now,
                    });
                } else {
                    let _ = store.learn_company_from_email(&target.company, &target.name, &hit.email, now);
                }
                return Ok(record);
            }
            Ok(None) => {}
            Err(error) => errors.push(format!("Apollo: {error}")),
        },
        Ok(None) => {}
        Err(error) => errors.push(format!("Apollo key: {error}")),
    }

    match stored_key(EnrichmentProvider::Hunter).await {
        Ok(Some(key_secret)) => {
            let domain = match known_domain.clone() {
                Some(domain) => Some(domain),
                None => match hunter_domain_search(&key_secret, &target.company).await {
                    Ok(Some((domain, pattern))) => {
                        if let Ok(store) = Store::open(database) {
                            let _ = store.save_company_domain(&CompanyDomain {
                                company: target.company.clone(),
                                domain: domain.clone(),
                                pattern,
                                found_at: now,
                            });
                        }
                        Some(domain)
                    }
                    Ok(None) => None,
                    Err(error) => {
                        errors.push(format!("Hunter domain search: {error}"));
                        None
                    }
                },
            };
            match hunter_email_finder(&key_secret, target, domain.as_deref()).await {
                Ok(Some(hit)) => {
                    let record = EmailRecord {
                        person_key: key,
                        email: Some(hit.email.clone()),
                        status: hit.status,
                        source: EmailSource::Hunter,
                        checked_at: now,
                    };
                    let store = Store::open(database).map_err(said)?;
                    store.save_person_email(&record).map_err(said)?;
                    let _ = store.learn_company_from_email(&target.company, &target.name, &hit.email, now);
                    return Ok(record);
                }
                Ok(None) => {}
                Err(error) => errors.push(format!("Hunter: {error}")),
            }
        }
        Ok(None) => {}
        Err(error) => errors.push(format!("Hunter key: {error}")),
    }

    // 3. Tier 1: Free public/browser lookups (LinkedIn Contact Info + GitHub).
    if let (Some(bridge), Some(profile_url)) = (bridge, target.profile_url.as_deref()) {
        match linkedin_contact_lookup(bridge, profile_url).await {
            Ok(Some(email)) => {
                let record = EmailRecord {
                    person_key: key,
                    email: Some(email.clone()),
                    status: EmailStatus::Verified,
                    source: EmailSource::LinkedIn,
                    checked_at: now,
                };
                let store = Store::open(database).map_err(said)?;
                store.save_person_email(&record).map_err(said)?;
                if email
                    .split_once('@')
                    .is_some_and(|(_, domain)| domain_matches_company(domain, &target.company))
                {
                    let _ = store.learn_company_from_email(&target.company, &target.name, &email, now);
                }
                return Ok(record);
            }
            Ok(None) => {}
            Err(error) => errors.push(format!("LinkedIn: {error}")),
        }
    }

    match github_lookup(&target.name, &target.company).await {
        Ok(Some(email)) => {
            let domain = email.split_once('@').map(|(_, domain)| domain).unwrap_or("");
            let domain_matches = known_domain
                .as_deref()
                .is_some_and(|known| domain.eq_ignore_ascii_case(known));
            let record = EmailRecord {
                person_key: key,
                email: Some(email.clone()),
                status: if domain_matches {
                    EmailStatus::Verified
                } else {
                    EmailStatus::Likely
                },
                source: EmailSource::GitHub,
                checked_at: now,
            };
            let store = Store::open(database).map_err(said)?;
            store.save_person_email(&record).map_err(said)?;
            // Only teach company_domains from a GitHub email when its domain clearly belongs to the company.
            if domain_matches || domain_matches_company(domain, &target.company) {
                let _ = store.learn_company_from_email(&target.company, &target.name, &email, now);
            }
            return Ok(record);
        }
        Ok(None) => {}
        Err(error) => errors.push(format!("GitHub: {error}")),
    }

    // 4. Tier 3: Company domain + email pattern inference.
    match pattern_fallback(database, target, now).await {
        Ok(Some((email, domain, pattern))) => {
            let record = EmailRecord {
                person_key: key,
                email: Some(email),
                status: EmailStatus::Likely,
                source: EmailSource::Pattern,
                checked_at: now,
            };
            let store = Store::open(database).map_err(said)?;
            store.save_person_email(&record).map_err(said)?;
            let _ = store.save_company_domain(&CompanyDomain {
                company: target.company.clone(),
                domain,
                pattern,
                found_at: now,
            });
            return Ok(record);
        }
        Ok(None) => {}
        Err(error) => errors.push(format!("Domain lookup: {error}")),
    }

    // If one or more providers errored and nothing else matched, surface the failure instead of
    // caching a false 7-day `not_found`.
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }

    let missed = EmailRecord {
        person_key: key,
        email: None,
        status: EmailStatus::NotFound,
        source: EmailSource::Pattern,
        checked_at: now,
    };
    Store::open(database)
        .and_then(|store| store.save_person_email(&missed))
        .map_err(said)?;
    Ok(missed)
}

/// Tier 0 lookup against local SQLite tables and any text already fetched.
fn find_local(database: &Path, target: &LookupTarget) -> Result<Option<(String, EmailSource)>, StoreError> {
    let store = Store::open(database)?;

    // Check LinkedIn Connections.csv export.
    let target_profile = target.profile_url.as_deref().map(linkedin::profile_address);
    let target_name = company_key(&target.name);
    for connection in store.connections()? {
        let Some(email) = connection
            .email
            .as_deref()
            .map(str::trim)
            .filter(|email| is_valid_email(email))
            .map(str::to_ascii_lowercase)
        else {
            continue;
        };
        let by_profile = target_profile.is_some() && connection.profile_url == target_profile;
        let by_name = !target_name.is_empty()
            && company_key(&connection.name()) == target_name
            && (target.company.is_empty() || same_company(&connection.company, &target.company));
        if by_profile || by_name {
            return Ok(Some((email, EmailSource::Connections)));
        }
    }

    // Check hiring-post text for this post or poster.
    if let Some(post_link) = target.post_link.as_deref()
        && let Some(post) = store.post_reading(post_link)?
        && let Some(email) = best_email_in_text(&post.text, &target.name, &target.company, true)
    {
        return Ok(Some((email, EmailSource::PostText)));
    }
    if let Some(profile) = target_profile.as_deref() {
        let mut select = store
            .db
            .prepare("SELECT text FROM post_readings WHERE poster_url = ?1")?;
        let texts: Vec<String> = select
            .query_map([profile], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        for text in texts {
            if let Some(email) = best_email_in_text(&text, &target.name, &target.company, true) {
                return Ok(Some((email, EmailSource::PostText)));
            }
        }
    }

    // Check extra text (e.g., job posting description).
    if let Some(extra) = target.extra_text.as_deref()
        && let Some(email) = best_email_in_text(extra, &target.name, &target.company, false)
    {
        return Ok(Some((email, EmailSource::PostingText)));
    }

    Ok(None)
}

struct ProviderHit {
    email: String,
    status: EmailStatus,
    domain: Option<String>,
}

/// Calls Apollo.io's `/api/v1/people/match` endpoint using LinkedIn URL when available, or
/// name + company/domain otherwise.
async fn apollo_lookup(
    api_key: &Password,
    target: &LookupTarget,
    domain: Option<&str>,
) -> Result<Option<ProviderHit>, String> {
    let mut body = serde_json::Map::new();
    if let Some(profile) = target.profile_url.as_deref().filter(|url| url.contains("/in/")) {
        body.insert("linkedin_url".into(), json!(linkedin::profile_address(profile)));
    }
    if let Some((first, last)) = split_name(&target.name) {
        body.insert("first_name".into(), json!(first));
        body.insert("last_name".into(), json!(last));
    }
    if !target.company.trim().is_empty() {
        body.insert("organization_name".into(), json!(target.company.trim()));
    }
    if let Some(domain) = domain {
        body.insert("domain".into(), json!(domain));
    }
    if body.is_empty() {
        return Ok(None);
    }
    let reply = http::post(
        "Apollo",
        "https://api.apollo.io/api/v1/people/match",
        &[("X-Api-Key", api_key.reveal())],
        &Value::Object(body),
    )
    .await?;
    Ok(parse_apollo_reply(&reply))
}

fn parse_apollo_reply(reply: &Value) -> Option<ProviderHit> {
    let person = &reply["person"];
    let email = person["email"]
        .as_str()
        .map(str::trim)
        .filter(|email| is_valid_email(email))
        .map(str::to_ascii_lowercase)?;
    let status = match person["email_status"].as_str().map(str::to_ascii_lowercase).as_deref() {
        Some("verified") => EmailStatus::Verified,
        _ => EmailStatus::Likely,
    };
    let domain = person["organization"]["primary_domain"]
        .as_str()
        .map(str::trim)
        .filter(|domain| !domain.is_empty() && !is_freemail(domain))
        .map(str::to_ascii_lowercase);
    Some(ProviderHit { email, status, domain })
}

/// Calls Hunter.io's `domain-search` endpoint to learn a company's domain and naming pattern.
async fn hunter_domain_search(
    api_key: &Password,
    company: &str,
) -> Result<Option<(String, Option<EmailPattern>)>, String> {
    if company.trim().is_empty() {
        return Ok(None);
    }
    let url = format!(
        "https://api.hunter.io/v2/domain-search?company={}&limit=1&api_key={}",
        http::form_encoded(company.trim()),
        http::form_encoded(api_key.reveal()),
    );
    let reply = http::get("Hunter", &url, &[]).await?;
    Ok(parse_hunter_domain(&reply))
}

fn parse_hunter_domain(reply: &Value) -> Option<(String, Option<EmailPattern>)> {
    let data = &reply["data"];
    let domain = data["domain"]
        .as_str()
        .map(str::trim)
        .filter(|domain| !domain.is_empty() && !is_freemail(domain))
        .map(str::to_ascii_lowercase)?;
    let pattern = data["pattern"].as_str().and_then(EmailPattern::from_hunter);
    Some((domain, pattern))
}

/// Calls Hunter.io's `email-finder` endpoint for `target`.
async fn hunter_email_finder(
    api_key: &Password,
    target: &LookupTarget,
    domain: Option<&str>,
) -> Result<Option<ProviderHit>, String> {
    let Some((first, last)) = split_name(&target.name) else {
        return Ok(None);
    };
    let mut url = format!(
        "https://api.hunter.io/v2/email-finder?first_name={}&last_name={}&api_key={}",
        http::form_encoded(&first),
        http::form_encoded(&last),
        http::form_encoded(api_key.reveal()),
    );
    if let Some(domain) = domain {
        url.push_str(&format!("&domain={}", http::form_encoded(domain)));
    } else if !target.company.trim().is_empty() {
        url.push_str(&format!("&company={}", http::form_encoded(target.company.trim())));
    } else {
        return Ok(None);
    }
    let reply = http::get("Hunter", &url, &[]).await?;
    Ok(parse_hunter_finder(&reply))
}

fn parse_hunter_finder(reply: &Value) -> Option<ProviderHit> {
    let data = &reply["data"];
    let email = data["email"]
        .as_str()
        .map(str::trim)
        .filter(|email| is_valid_email(email))
        .map(str::to_ascii_lowercase)?;
    let score = data["score"].as_u64().unwrap_or(0);
    let valid = data["verification"]["status"].as_str() == Some("valid");
    let status = if valid || score >= 80 {
        EmailStatus::Verified
    } else {
        EmailStatus::Likely
    };
    Some(ProviderHit {
        email,
        status,
        domain: None,
    })
}

/// Reads a person's public email from LinkedIn's Contact Info overlay in a background tab.
async fn linkedin_contact_lookup(bridge: Arc<Bridge>, profile_url: &str) -> Result<Option<String>, String> {
    let mut reader = Reader::open(bridge, 1).await.map_err(|stop| stop.to_string())?;
    let email = reader.contact_email(profile_url).await.map_err(|stop| stop.to_string());
    reader.close().await;
    Ok(email?.filter(|email| is_valid_email(email)))
}

/// Searches GitHub's public API for an engineer matching `name` and `company`, then checks their
/// public profile email and recent public PushEvent commit metadata.
async fn github_lookup(name: &str, company: &str) -> Result<Option<String>, String> {
    let Some((first, last)) = split_name(name) else {
        return Ok(None);
    };
    let headers = [("User-Agent", "Maverick"), ("Accept", "application/vnd.github+json")];
    let query = format!("fullname:\"{first} {last}\"");
    let search_url = format!(
        "https://api.github.com/search/users?q={}&per_page=5",
        http::form_encoded(&query)
    );
    let found = http::get("GitHub", &search_url, &headers).await?;
    let items = found["items"].as_array().into_iter().flatten();
    let mut checked = 0usize;
    for item in items {
        let Some(login) = item["login"].as_str() else {
            continue;
        };
        if checked >= 3 {
            break;
        }
        checked += 1;
        let Ok(profile) = http::get("GitHub", &format!("https://api.github.com/users/{login}"), &headers).await else {
            continue;
        };
        if !github_profile_matches(&profile, name, company) {
            continue;
        }
        if let Some(email) = profile["email"]
            .as_str()
            .map(str::trim)
            .filter(|email| is_valid_email(email) && !is_github_noreply(email))
            .map(str::to_ascii_lowercase)
        {
            return Ok(Some(email));
        }
        if let Ok(events) = http::get(
            "GitHub",
            &format!("https://api.github.com/users/{login}/events/public?per_page=10"),
            &headers,
        )
        .await
            && let Some(email) = github_commit_email(&events, name)
        {
            return Ok(Some(email));
        }
    }
    Ok(None)
}

fn github_profile_matches(profile: &Value, name: &str, company: &str) -> bool {
    let Some((first, last)) = split_name(name) else {
        return false;
    };
    let profile_name = profile["name"].as_str().unwrap_or("").to_ascii_lowercase();
    if !(profile_name.contains(&first) && profile_name.contains(&last)) {
        return false;
    }
    if company.trim().is_empty() {
        return true;
    }
    let gh_company = profile["company"].as_str().unwrap_or("").trim().trim_start_matches('@');
    if !gh_company.is_empty() && same_company(gh_company, company) {
        return true;
    }
    let target_key = company_key(company);
    if target_key.len() < 3 {
        return false;
    }
    let bio = profile["bio"].as_str().unwrap_or("").to_ascii_lowercase();
    let blog = profile["blog"].as_str().unwrap_or("").to_ascii_lowercase();
    bio.contains(&target_key) || blog.contains(&target_key.replace(' ', ""))
}

fn github_commit_email(events: &Value, name: &str) -> Option<String> {
    let (first, last) = split_name(name)?;
    for event in events.as_array().into_iter().flatten() {
        if event["type"].as_str() != Some("PushEvent") {
            continue;
        }
        for commit in event["payload"]["commits"].as_array().into_iter().flatten() {
            let author = commit["author"]["name"].as_str().unwrap_or("").to_ascii_lowercase();
            let email = commit["author"]["email"].as_str().unwrap_or("").trim();
            if is_valid_email(email) && !is_github_noreply(email) && author.contains(&first) && author.contains(&last) {
                return Some(email.to_ascii_lowercase());
            }
        }
    }
    None
}

fn is_github_noreply(email: &str) -> bool {
    email.to_ascii_lowercase().ends_with("noreply.github.com")
}

/// Resolves a company's email domain from local cache, connections, posting URL, or Clearbit's
/// public autocomplete endpoint, then generates a candidate email from the learned pattern (or
/// `first.last` as the default fallback).
async fn pattern_fallback(
    database: &Path,
    target: &LookupTarget,
    now: Timestamp,
) -> Result<Option<(String, String, Option<EmailPattern>)>, String> {
    if target.company.trim().is_empty() {
        return Ok(None);
    }
    let (mut domain, mut pattern) = match Store::open(database)
        .ok()
        .and_then(|store| store.company_domain(&target.company).ok().flatten())
    {
        Some(entry) => (Some(entry.domain), entry.pattern),
        None => (None, None),
    };

    // Check existing connections at the same company for domain/pattern clues.
    if (domain.is_none() || pattern.is_none())
        && let Ok(store) = Store::open(database)
        && let Ok(connections) = store.connections()
    {
        for connection in connections {
            if !same_company(&connection.company, &target.company) {
                continue;
            }
            let Some(email) = connection.email.as_deref().filter(|email| is_valid_email(email)) else {
                continue;
            };
            if let Some((found_domain, found_pattern)) = infer_pattern(&connection.name(), email) {
                domain = Some(found_domain);
                pattern = Some(found_pattern);
                break;
            }
            if domain.is_none()
                && let Some((_, d)) = email.split_once('@')
                && !is_freemail(d)
            {
                domain = Some(d.to_ascii_lowercase());
            }
        }
    }

    if domain.is_none() {
        domain = target.posting_address.as_deref().and_then(domain_from_url);
    }

    if domain.is_none() {
        domain = clearbit_domain(&target.company).await?;
        if let Some(found) = &domain
            && let Ok(store) = Store::open(database)
        {
            let _ = store.save_company_domain(&CompanyDomain {
                company: target.company.clone(),
                domain: found.clone(),
                pattern,
                found_at: now,
            });
        }
    }

    let Some(domain) = domain else {
        return Ok(None);
    };
    let chosen = pattern.unwrap_or(EmailPattern::FirstLast);
    Ok(format_pattern(&target.name, &domain, chosen).map(|candidate| (candidate, domain, pattern)))
}

/// Resolves a company's primary website domain via Clearbit's public autocomplete API.
async fn clearbit_domain(company: &str) -> Result<Option<String>, String> {
    let url = format!(
        "https://autocomplete.clearbit.com/v1/companies/suggest?query={}",
        http::form_encoded(company.trim())
    );
    let reply = http::get("Clearbit", &url, &[]).await?;
    Ok(parse_clearbit_domain(&reply, company))
}

fn parse_clearbit_domain(reply: &Value, company: &str) -> Option<String> {
    for item in reply.as_array().into_iter().flatten() {
        let name = item["name"].as_str().unwrap_or("");
        let domain = item["domain"]
            .as_str()
            .map(str::trim)
            .filter(|domain| !domain.is_empty() && !is_freemail(domain))
            .map(str::to_ascii_lowercase);
        if let Some(domain) = domain
            && same_company(name, company)
        {
            return Some(domain);
        }
    }
    None
}

/// Extracts all plausible non-automated email addresses from `text`, lowercased, in order.
pub fn extract_emails(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for raw in text.split_whitespace() {
        let cleaned = raw
            .trim_matches(|c: char| {
                matches!(
                    c,
                    '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | ',' | ';' | ':' | '!' | '?'
                )
            })
            .trim_end_matches('.');
        let cleaned = cleaned.strip_prefix("mailto:").unwrap_or(cleaned);
        let candidate = cleaned.split(['?', '#']).next().unwrap_or("");
        if is_valid_email(candidate) && !is_automated_email(candidate) {
            let lowered = candidate.to_ascii_lowercase();
            if !found.contains(&lowered) {
                found.push(lowered);
            }
        }
    }
    found
}

/// Picks the best email in `text` for `person_name` at `company`.
///
/// When `allow_direct_inbox` is true (as in a hiring post written by the person), a non-automated
/// email in the post is kept even if its local part does not spell the person's name (such as
/// `founders@company.com`). When false (such as a job description), only an email whose local
/// part matches the person's name is returned.
pub fn best_email_in_text(text: &str, person_name: &str, company: &str, allow_direct_inbox: bool) -> Option<String> {
    let emails = extract_emails(text);
    if emails.is_empty() {
        return None;
    }
    if let Some((first, last)) = split_name(person_name)
        && let Some(matched) = emails.iter().find(|email| {
            let local = email.split('@').next().unwrap_or("");
            local_matches_name(local, &first, &last)
        })
    {
        return Some(matched.clone());
    }
    if !allow_direct_inbox {
        return None;
    }
    let company_token = company_key(company).replace(' ', "");
    if company_token.len() >= 3
        && let Some(matched) = emails.iter().find(|email| {
            email
                .split('@')
                .nth(1)
                .is_some_and(|domain| domain.replace('-', "").contains(&company_token))
        })
    {
        return Some(matched.clone());
    }
    emails.into_iter().next()
}

/// True when an email's local part unambiguously matches `(first, last)` rather than merely
/// sharing a single fragment with a different person (such as `jane.smith` for `John Smith`).
fn local_matches_name(local: &str, first: &str, last: &str) -> bool {
    let local = local.trim().to_ascii_lowercase();
    let (Some(f), Some(l)) = (first.chars().next(), last.chars().next()) else {
        return false;
    };
    if local == first && first.len() >= 3 {
        return true;
    }
    let exact_patterns = [
        format!("{first}.{last}"),
        format!("{first}_{last}"),
        format!("{first}-{last}"),
        format!("{first}{last}"),
        format!("{f}{last}"),
        format!("{f}.{last}"),
        format!("{f}_{last}"),
        format!("{first}{l}"),
        format!("{first}.{l}"),
    ];
    if exact_patterns.contains(&local) {
        return true;
    }
    first.len() >= 2 && last.len() >= 2 && local.contains(first) && local.contains(last)
}

/// True when `domain`'s host name plausibly belongs to `company` (so personal domains like
/// `janedoe.dev` are not learned as corporate domains for `Stripe`).
pub fn domain_matches_company(domain: &str, company: &str) -> bool {
    let domain = domain.trim().to_ascii_lowercase();
    if domain.is_empty() || is_freemail(&domain) {
        return false;
    }
    let company_token = company_key(company).replace(' ', "");
    if company_token.len() < 3 {
        return false;
    }
    let label = domain
        .rsplit_once('.')
        .map(|(rest, _)| rest.rsplit('.').next().unwrap_or(rest))
        .unwrap_or(&domain)
        .replace('-', "");
    label.len() >= 3 && (label == company_token || label.contains(&company_token) || company_token.contains(&label))
}

/// Checks basic syntax for a single email address and excludes image-asset `@2x.png` false hits.
pub fn is_valid_email(text: &str) -> bool {
    let text = text.trim();
    let Some((local, domain)) = text.split_once('@') else {
        return false;
    };
    if local.is_empty()
        || local.len() > 64
        || domain.len() < 4
        || domain.len() > 253
        || domain.contains('@')
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
    {
        return false;
    }
    let local_ok = local
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._%+-".contains(&b));
    let domain_ok = domain.bytes().all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b));
    if !local_ok || !domain_ok {
        return false;
    }
    let Some((_, tld)) = domain.rsplit_once('.') else {
        return false;
    };
    let tld_lower = tld.to_ascii_lowercase();
    const ASSET_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "svg", "webp", "ico", "css", "js", "pdf"];
    tld.len() >= 2
        && tld.len() <= 24
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
        && !ASSET_EXTS.contains(&tld_lower.as_str())
}

fn is_automated_email(email: &str) -> bool {
    let lowered = email.to_ascii_lowercase();
    let Some((local, domain)) = lowered.split_once('@') else {
        return true;
    };
    const BAD_LOCALS: &[&str] = &[
        "noreply",
        "no-reply",
        "no_reply",
        "donotreply",
        "do-not-reply",
        "mailer-daemon",
        "postmaster",
        "privacy",
        "legal",
        "security",
        "support",
        "press",
        "abuse",
        "dmca",
    ];
    const BAD_DOMAINS: &[&str] = &[
        "example.com",
        "example.org",
        "example.net",
        "example.test",
        "sentry.io",
        "wixpress.com",
        "linkedin.com",
        "users.noreply.github.com",
    ];
    BAD_LOCALS
        .iter()
        .any(|bad| local == *bad || local.starts_with(&format!("{bad}+")))
        || BAD_DOMAINS
            .iter()
            .any(|bad| domain == *bad || domain.ends_with(&format!(".{bad}")))
}

/// True for personal/consumer email providers that should not be saved as a company's domain.
pub fn is_freemail(domain: &str) -> bool {
    const FREEMAIL: &[&str] = &[
        "gmail.com",
        "googlemail.com",
        "yahoo.com",
        "ymail.com",
        "outlook.com",
        "hotmail.com",
        "live.com",
        "msn.com",
        "icloud.com",
        "me.com",
        "mac.com",
        "proton.me",
        "protonmail.com",
        "pm.me",
        "fastmail.com",
        "aol.com",
        "hey.com",
    ];
    let domain = domain.trim().to_ascii_lowercase();
    FREEMAIL.contains(&domain.as_str())
}

/// Extracts a company's likely email domain from a non-ATS URL (such as `https://careers.stripe.com/jobs`).
pub fn domain_from_url(url: &str) -> Option<String> {
    let without_scheme = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))?;
    let host = without_scheme
        .split(['/', '?', '#', ':'])
        .next()?
        .trim()
        .to_ascii_lowercase();
    if !host.contains('.') {
        return None;
    }
    const ATS_HOSTS: &[&str] = &[
        "simplify.jobs",
        "greenhouse.io",
        "lever.co",
        "ashbyhq.com",
        "myworkdayjobs.com",
        "myworkdaysite.com",
        "icims.com",
        "linkedin.com",
        "smartrecruiters.com",
        "breezy.hr",
        "bamboohr.com",
        "workable.com",
        "rippling.com",
        "jobvite.com",
        "taleo.net",
        "ultipro.com",
        "paylocity.com",
        "paycomonline.net",
        "applytojob.com",
        "jazzhr.com",
        "wellfound.com",
        "ycombinator.com",
        "workatastartup.com",
        "github.com",
    ];
    if ATS_HOSTS
        .iter()
        .any(|ats| host == *ats || host.ends_with(&format!(".{ats}")))
    {
        return None;
    }
    const SUBDOMAINS: &[&str] = &[
        "www.",
        "careers.",
        "jobs.",
        "apply.",
        "boards.",
        "join.",
        "work.",
        "talent.",
        "recruiting.",
        "hiring.",
    ];
    let mut trimmed = host.as_str();
    for prefix in SUBDOMAINS {
        if let Some(rest) = trimmed.strip_prefix(prefix)
            && rest.contains('.')
        {
            trimmed = rest;
        }
    }
    (!is_freemail(trimmed)).then(|| trimmed.to_owned())
}

/// Splits a full name into ASCII-lowercased `(first, last)` tokens, ignoring bracketed nicknames
/// and trailing credentials such as `, PhD`.
pub fn split_name(full: &str) -> Option<(String, String)> {
    // Strip credentials after a comma, such as "Jane Doe, PhD".
    let before_comma = full.split(',').next().unwrap_or(full);
    // Strip bracketed nicknames, such as "Yao (Jason) Lu".
    let mut plain = String::new();
    let mut depth = 0i32;
    for ch in before_comma.chars() {
        match ch {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = (depth - 1).max(0),
            _ if depth == 0 => plain.push(ch),
            _ => {}
        }
    }
    const HONORIFICS: &[&str] = &["dr", "mr", "ms", "mrs", "prof"];
    let words: Vec<String> = plain
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| {
            word.chars()
                .filter(char::is_ascii_alphanumeric)
                .map(|c| c.to_ascii_lowercase())
                .collect::<String>()
        })
        .filter(|word| !word.is_empty())
        .skip_while(|word| HONORIFICS.contains(&word.as_str()))
        .collect();
    if words.len() < 2 {
        return None;
    }
    Some((words.first()?.clone(), words.last()?.clone()))
}

/// Infers `(domain, pattern)` from a person's name and a known non-freemail corporate email.
pub fn infer_pattern(name: &str, email: &str) -> Option<(String, EmailPattern)> {
    let (first, last) = split_name(name)?;
    let (local, domain) = email
        .trim()
        .to_ascii_lowercase()
        .split_once('@')
        .map(|(l, d)| (l.to_owned(), d.to_owned()))?;
    if is_freemail(&domain) {
        return None;
    }
    let f = first.chars().next()?;
    let l = last.chars().next()?;
    let pattern = if local == format!("{first}.{last}") {
        EmailPattern::FirstLast
    } else if local == first {
        EmailPattern::First
    } else if local == format!("{f}{last}") {
        EmailPattern::FLast
    } else if local == format!("{first}{l}") {
        EmailPattern::FirstL
    } else if local == format!("{first}_{last}") {
        EmailPattern::FirstUnderscoreLast
    } else if local == format!("{first}{last}") {
        EmailPattern::FirstLastConcat
    } else {
        return None;
    };
    Some((domain, pattern))
}

/// Formats a candidate email address for `name` at `domain` using `pattern`.
pub fn format_pattern(name: &str, domain: &str, pattern: EmailPattern) -> Option<String> {
    let (first, last) = split_name(name)?;
    let domain = domain.trim().to_ascii_lowercase();
    if domain.is_empty() {
        return None;
    }
    let f = first.chars().next()?;
    let l = last.chars().next()?;
    let local = match pattern {
        EmailPattern::FirstLast => format!("{first}.{last}"),
        EmailPattern::First => first,
        EmailPattern::FLast => format!("{f}{last}"),
        EmailPattern::FirstL => format!("{first}{l}"),
        EmailPattern::FirstUnderscoreLast => format!("{first}_{last}"),
        EmailPattern::FirstLastConcat => format!("{first}{last}"),
    };
    Some(format!("{local}@{domain}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{HiringPost, Outreach};
    use crate::linkedin::{Connection, Post};

    #[test]
    fn extracts_emails_from_hiring_posts_and_ignores_junk() {
        let text = "We're hiring backend engineers at Acme! Send your resume to Jane.Doe@acme.io, or ping \
                    noreply@acme.io. Asset icon@2x.png is ignored.";
        assert_eq!(extract_emails(text), vec!["jane.doe@acme.io"]);
        assert_eq!(
            best_email_in_text(text, "Jane Doe", "Acme", true).as_deref(),
            Some("jane.doe@acme.io")
        );
        // Generic inbox allowed on a personal hiring post, not on a multi-person job description.
        let startup = "We are hiring SWEs! Email founders@coolai.dev with your GitHub.";
        assert_eq!(
            best_email_in_text(startup, "Alex Smith", "CoolAI", true).as_deref(),
            Some("founders@coolai.dev")
        );
        assert_eq!(best_email_in_text(startup, "Alex Smith", "CoolAI", false), None);
    }

    #[test]
    fn splits_names_and_infers_and_formats_patterns() {
        assert_eq!(split_name("Yao (Jason) Lu, PhD"), Some(("yao".into(), "lu".into())));
        assert_eq!(split_name("Dr. Ada Lovelace"), Some(("ada".into(), "lovelace".into())));
        assert_eq!(
            infer_pattern("Jane Doe", "jdoe@stripe.com"),
            Some(("stripe.com".into(), EmailPattern::FLast))
        );
        assert_eq!(infer_pattern("Jane Doe", "jane.doe@gmail.com"), None);
        assert_eq!(
            format_pattern("Bo Sample", "stripe.com", EmailPattern::FLast).as_deref(),
            Some("bsample@stripe.com")
        );
        assert_eq!(
            EmailPattern::from_hunter("{first}.{last}"),
            Some(EmailPattern::FirstLast)
        );
        assert_eq!(EmailPattern::from_hunter("{f}{last}"), Some(EmailPattern::FLast));
    }

    #[test]
    fn extracts_company_domain_only_from_non_ats_urls() {
        assert_eq!(
            domain_from_url("https://careers.stripe.com/jobs/listing/123"),
            Some("stripe.com".into())
        );
        assert_eq!(
            domain_from_url("https://www.anthropic.com/careers"),
            Some("anthropic.com".into())
        );
        assert_eq!(domain_from_url("https://boards.greenhouse.io/stripe/jobs/1"), None);
        assert_eq!(domain_from_url("https://jobs.ashbyhq.com/openai/abc"), None);
        assert_eq!(domain_from_url("https://simplify.jobs/p/123"), None);
    }

    #[test]
    fn sync_local_emails_imports_connections_and_post_text_and_learns_company_patterns() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("maverick.db");
        let mut store = Store::open(&path).unwrap();
        let now: Timestamp = "2026-12-03T12:00:00Z".parse().unwrap();

        store
            .replace_connections(&[Connection {
                first_name: "Ada".into(),
                last_name: "Lovelace".into(),
                profile_url: Some("https://www.linkedin.com/in/ada-lovelace/".into()),
                email: Some("alovelace@analytical.io".into()),
                company: "Analytical Inc.".into(),
                position: "Staff Engineer".into(),
                connected_on: None,
            }])
            .unwrap();
        store
            .add_hiring_post(&HiringPost {
                post_link: "https://www.linkedin.com/posts/sam_hiring/".into(),
                role: "Backend Engineer".into(),
                found_at: now,
                poster: "Sam Builder".into(),
                company: "BuildCorp".into(),
                score: 88,
                variant: "Backend".into(),
                outreach: Outreach::NotStarted,
                notes: None,
            })
            .unwrap();
        store
            .save_post_reading(
                "https://www.linkedin.com/posts/sam_hiring/",
                &Post {
                    poster: "Sam Builder".into(),
                    poster_url: Some("https://www.linkedin.com/in/sam-builder/".into()),
                    headline: "EM at BuildCorp".into(),
                    degree: Some("2nd".into()),
                    text: "Hiring backend engineers! Email me at sam.builder@buildcorp.com.".into(),
                    complete: true,
                    links: Vec::new(),
                },
                now,
            )
            .unwrap();

        // `replace_connections` already synced Ada's connection email.
        assert!(
            store
                .person_email("https://www.linkedin.com/in/ada-lovelace/")
                .unwrap()
                .is_some()
        );
        // `sync_local_emails` picks up Sam's email from the hiring post text.
        let added = store.sync_local_emails(now).unwrap();
        assert_eq!(added, 1);

        let all = store.person_emails().unwrap();
        let ada = &all["https://www.linkedin.com/in/ada-lovelace/"];
        assert_eq!(ada.email.as_deref(), Some("alovelace@analytical.io"));
        assert_eq!(ada.status, EmailStatus::Verified);
        assert_eq!(ada.source, EmailSource::Connections);

        let sam = &all["https://www.linkedin.com/in/sam-builder/"];
        assert_eq!(sam.email.as_deref(), Some("sam.builder@buildcorp.com"));
        assert_eq!(sam.status, EmailStatus::Verified);
        assert_eq!(sam.source, EmailSource::PostText);

        let analytical = store.company_domain("Analytical").unwrap().unwrap();
        assert_eq!(analytical.domain, "analytical.io");
        assert_eq!(analytical.pattern, Some(EmailPattern::FLast));

        let buildcorp = store.company_domain("BuildCorp").unwrap().unwrap();
        assert_eq!(buildcorp.domain, "buildcorp.com");
        assert_eq!(buildcorp.pattern, Some(EmailPattern::FirstLast));
    }

    #[test]
    fn parses_apollo_hunter_github_and_clearbit_payloads() {
        let apollo = json!({
            "person": {
                "email": "jane.doe@stripe.com",
                "email_status": "verified",
                "organization": { "primary_domain": "stripe.com" }
            }
        });
        let hit = parse_apollo_reply(&apollo).unwrap();
        assert_eq!(hit.email, "jane.doe@stripe.com");
        assert_eq!(hit.status, EmailStatus::Verified);
        assert_eq!(hit.domain.as_deref(), Some("stripe.com"));

        let hunter_domain = json!({ "data": { "domain": "stripe.com", "pattern": "{first}.{last}" } });
        assert_eq!(
            parse_hunter_domain(&hunter_domain),
            Some(("stripe.com".into(), Some(EmailPattern::FirstLast)))
        );

        let hunter_email = json!({
            "data": { "email": "jane@stripe.com", "score": 92, "verification": { "status": "valid" } }
        });
        let hit = parse_hunter_finder(&hunter_email).unwrap();
        assert_eq!(hit.email, "jane@stripe.com");
        assert_eq!(hit.status, EmailStatus::Verified);

        let gh_profile = json!({
            "name": "Jane Doe",
            "company": "@Stripe",
            "bio": "Systems engineer",
            "blog": ""
        });
        assert!(github_profile_matches(&gh_profile, "Jane Doe", "Stripe"));
        assert!(!github_profile_matches(&gh_profile, "Jane Doe", "Meta"));

        let gh_events = json!([
            {
                "type": "PushEvent",
                "payload": {
                    "commits": [
                        { "author": { "name": "Jane Doe", "email": "123+janedoe@users.noreply.github.com" } },
                        { "author": { "name": "Jane Doe", "email": "jane@janedoe.dev" } }
                    ]
                }
            }
        ]);
        assert_eq!(
            github_commit_email(&gh_events, "Jane Doe").as_deref(),
            Some("jane@janedoe.dev")
        );

        let clearbit = json!([
            { "name": "Stripe, Inc.", "domain": "stripe.com" },
            { "name": "Stripes", "domain": "stripes.com" }
        ]);
        assert_eq!(
            parse_clearbit_domain(&clearbit, "Stripe").as_deref(),
            Some("stripe.com")
        );
    }

    #[tokio::test]
    async fn find_email_uses_learned_company_pattern_for_new_teammate() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("maverick.db");
        let now: Timestamp = "2026-12-03T12:00:00Z".parse().unwrap();
        {
            let store = Store::open(&path).unwrap();
            store
                .save_company_domain(&CompanyDomain {
                    company: "Acme Corp".into(),
                    domain: "acme.dev".into(),
                    pattern: Some(EmailPattern::FLast),
                    found_at: now,
                })
                .unwrap();
        }
        // Only run when neither Apollo nor Hunter keys exist in test environment?
        // Instead, test pattern_fallback directly so the unit test never touches the network or Keychain.
        let target = LookupTarget {
            name: "Grace Hopper".into(),
            company: "Acme Corp".into(),
            profile_url: Some("https://www.linkedin.com/in/grace-hopper/".into()),
            post_link: None,
            posting_address: None,
            extra_text: None,
        };
        let guessed = pattern_fallback(&path, &target, now).await.unwrap().unwrap();
        assert_eq!(guessed.0, "ghopper@acme.dev");
        assert_eq!(guessed.1, "acme.dev");
        assert_eq!(guessed.2, Some(EmailPattern::FLast));
    }

    #[test]
    fn ambiguous_name_fragments_and_personal_domains_are_rejected() {
        // John Smith must not match Jane Smith's email in a job description or commit log.
        let jd = "Contact Jane Smith at jane.smith@acme.io for questions.";
        assert_eq!(best_email_in_text(jd, "John Smith", "Acme", false), None);
        assert_eq!(
            best_email_in_text(jd, "Jane Smith", "Acme", false).as_deref(),
            Some("jane.smith@acme.io")
        );

        let gh_events = json!([
            {
                "type": "PushEvent",
                "payload": {
                    "commits": [
                        { "author": { "name": "Jane Smith", "email": "jane@smith.dev" } }
                    ]
                }
            }
        ]);
        assert_eq!(github_commit_email(&gh_events, "John Smith"), None);
        assert_eq!(
            github_commit_email(&gh_events, "Jane Smith").as_deref(),
            Some("jane@smith.dev")
        );

        assert!(domain_matches_company("stripe.com", "Stripe, Inc."));
        assert!(!domain_matches_company("janedoe.dev", "Stripe"));
        assert!(!domain_matches_company("gmail.com", "Gmail"));
    }
}
