//! Adds a job the user found and pasted, so it waits in the Jobs tab like any posting intake found.
//!
//! The posting is read and scored like the others, but it always lands in Review: the user chose
//! it, so a rule that would skip it only leaves a note.

use std::path::Path;

use jiff::Timestamp;

use crate::description::{self, Description, Fetched, Source};
use crate::jobs::{Posting, Stage, posting_address};
use crate::linkedin;
use crate::platform::address_of;
use crate::score::{self, Profile};
use crate::store::{Store, StoreError};
use crate::text::{decoded, plain};

/// The `source` of a posting the user pasted.
pub const SOURCE: &str = "Pasted";

/// What adding a job by its link came to.
#[derive(Debug, PartialEq)]
pub enum Added {
    New(Posting),
    /// Maverick already held the posting, as it stands now.
    Known(Posting),
}

/// The job link the user pasted, without anything a tracker added, or why it is not one.
pub fn pasted_job_link(text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("Paste a job's link first.".into());
    }
    if !(text.starts_with("https://") || text.starts_with("http://")) || text.contains(char::is_whitespace) {
        return Err("That is not a link. Copy the job's address from the browser and paste it here.".into());
    }
    let link = posting_address(text);
    let link = link.split('#').next().unwrap_or_default().to_owned();
    Ok(crate::apply::posting_address(&link).unwrap_or(link))
}

/// Adds the job at the pasted link to the Jobs tab: reads it, scores it when the user's profile
/// has something to score against, and keeps it in Review. A job Maverick already holds keeps its
/// record, and comes back to Review when scoring had set it aside.
pub async fn add_job(database: &Path, profile: Option<&Profile>, pasted: &str) -> Result<Added, String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let link = pasted_job_link(pasted)?;
    let link = if linkedin::is_short_link(&link) {
        pasted_job_link(&unshortened(&link).await?)?
    } else {
        link
    };
    if let Some(known) = known(database, &link).map_err(said)? {
        return brought_back(database, known).map_err(said);
    }
    let read = read(&link).await?;
    // A job board's copy can lead to a posting Maverick already holds.
    if let Some(address) = &read.address
        && let Some(known) = known(database, address).map_err(said)?
    {
        return brought_back(database, known).map_err(said);
    }
    let found = Posting {
        link: link.clone(),
        found_at: Timestamp::now(),
        source: SOURCE.to_owned(),
        company: read.company.clone().unwrap_or_else(|| company_from_address(&link)),
        title: if read.title.is_empty() {
            "Untitled job".to_owned()
        } else {
            read.title.clone()
        },
        location: read.location.clone(),
        email_subject: None,
        stage: Stage::Review,
        score: None,
        variant: None,
        flags: None,
        notes: None,
        address: read.address.clone(),
        sponsorship: None,
    };
    let posting = match (
        profile.filter(|profile| !profile.background.is_empty()),
        scorable(&read),
    ) {
        (Some(profile), true) => kept_in_review(score::judge(found, &read, profile).await),
        (None, _) => noted(
            found,
            "Added by you; not scored, since Settings has no resume to score against",
        ),
        (_, false) => noted(
            found,
            "Added by you; Maverick could not read this page well enough to score it",
        ),
    };
    let mut store = Store::open(database).map_err(said)?;
    store.add_found(std::slice::from_ref(&posting)).map_err(said)?;
    Ok(Added::New(posting))
}

/// Where a LinkedIn short link, as in a hiring post, leads.
async fn unshortened(link: &str) -> Result<String, String> {
    let (_, page) = description::get(link)
        .await
        .map_err(|error| format!("Maverick could not open that link: {error}."))?;
    linkedin::short_link_target(&page).ok_or_else(|| "LinkedIn did not say where that short link leads.".to_owned())
}

/// The posting at `address` when the store holds it, found by its link or its own address.
fn known(database: &Path, address: &str) -> Result<Option<Posting>, StoreError> {
    let wanted = crate::apply::posting_address(address).unwrap_or_else(|| address.to_owned());
    let postings = Store::open(database)?.postings()?;
    Ok(postings
        .into_iter()
        .find(|posting| posting.link == address || address_of(posting) == wanted))
}

/// A held posting, back in Review when scoring or a rule had set it aside, so it shows in the Jobs tab.
fn brought_back(database: &Path, posting: Posting) -> Result<Added, StoreError> {
    if !matches!(posting.stage, Stage::Skipped | Stage::Duplicate) {
        return Ok(Added::Known(posting));
    }
    let posting = Posting {
        stage: Stage::Review,
        notes: Some(match &posting.notes {
            Some(notes) => format!("Added by you; scoring had set it aside: {notes}"),
            None => "Added by you".to_owned(),
        }),
        ..posting
    };
    Store::open(database)?.save_decisions(std::slice::from_ref(&posting))?;
    Ok(Added::Known(posting))
}

/// A scored posting, kept in Review whatever scoring decided, with what scoring said.
fn kept_in_review(scored: Posting) -> Posting {
    let notes = scored.notes.clone().unwrap_or_default();
    let notes = match scored.stage {
        Stage::Skipped => format!("Added by you; scoring would skip it: {notes}"),
        _ if notes.is_empty() => "Added by you".to_owned(),
        _ => notes,
    };
    Posting {
        stage: Stage::Review,
        notes: Some(notes),
        ..scored
    }
}

fn noted(posting: Posting, note: &str) -> Posting {
    Posting {
        notes: Some(note.to_owned()),
        ..posting
    }
}

/// True when the description has enough text to score.
fn scorable(description: &Description) -> bool {
    description.text.len() >= 200
}

/// Reads the job at `link`. A site no source covers is read as a plain page, which many career
/// sites fill in with scripts, so its title and text may be missing.
async fn read(link: &str) -> Result<Description, String> {
    if Source::of(link).is_some() {
        return match description::fetch(link).await {
            Ok(Fetched::Open(description)) => Ok(description),
            Ok(Fetched::Closed) => Err("That job is closed: its site no longer lists it.".into()),
            Err(error) => Err(format!("Maverick could not read that job: {error}.")),
        };
    }
    let (status, page) = description::get(link)
        .await
        .map_err(|error| format!("Maverick could not open that link: {error}."))?;
    if status == 404 || status == 410 {
        return Err("That job is closed: its site says the page is gone.".into());
    }
    let readable = status == 200;
    let company = company_from_address(link);
    Ok(Description {
        title: readable
            .then(|| page_title(&page, &company))
            .flatten()
            .unwrap_or_default(),
        location: None,
        text: if readable { plain(&page) } else { String::new() },
        address: None,
        company: Some(company),
    })
}

/// The job's title from the page's `<title>`, when it names more than the site.
fn page_title(page: &str, company: &str) -> Option<String> {
    let lower = page.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let start = start + lower[start..].find('>')? + 1;
    let end = start + lower[start..].find("</title")?;
    let title = decoded(&page[start..end]);
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    // Sites put their own name after a bar or a dash: "Backend Engineer | Example Careers".
    let title = title
        .split(" | ")
        .next()
        .unwrap_or_default()
        .split(" - ")
        .filter(|part| !part.to_lowercase().contains(&company.to_lowercase()))
        .collect::<Vec<_>>()
        .join(" - ");
    let generic = ["", "careers", "jobs", "job details", "linkedin", "bamboohr", "home"];
    (!generic.contains(&title.to_lowercase().trim()) && title.len() > 3).then_some(title)
}

/// Hosts where the company is the first part of the path, as in `jobs.lever.co/example/…`.
const BOARDS_BY_PATH: &[&str] = &[
    "jobs.ashbyhq.com",
    "boards.greenhouse.io",
    "job-boards.greenhouse.io",
    "jobs.lever.co",
    "jobs.eu.lever.co",
    "apply.workable.com",
    "jobs.smartrecruiters.com",
];

/// Domains where the company is the host's first part, as in `example.wd5.myworkdayjobs.com`.
const BOARDS_BY_HOST: &[&str] = &[
    "myworkdayjobs.com",
    "icims.com",
    "bamboohr.com",
    "recruitee.com",
    "breezy.hr",
    "applytojob.com",
    "oraclecloud.com",
    "eightfold.ai",
];

/// A company name read from the job's address, for a site that does not say it.
pub fn company_from_address(address: &str) -> String {
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let path = rest[host.len().min(rest.len())..].trim_start_matches('/');
    let labels: Vec<&str> = host.split('.').collect();
    let slug = if BOARDS_BY_PATH.contains(&host.as_str()) {
        path.split(['/', '?', '#']).next().unwrap_or_default()
    } else if BOARDS_BY_HOST
        .iter()
        .any(|domain| host.ends_with(&format!(".{domain}")))
    {
        labels[0].trim_start_matches("careers-").trim_end_matches("-careers")
    } else if labels.len() >= 2 {
        labels[labels.len() - 2]
    } else {
        &host
    };
    let name: Vec<String> = slug
        .split(['-', '_'])
        .filter(|word| !word.is_empty())
        .map(|word| {
            // A short slug is most often an acronym, such as `xyz`.
            if word.len() <= 3 && slug.len() <= 3 {
                return word.to_uppercase();
            }
            let mut letters = word.chars();
            letters
                .next()
                .map(|first| first.to_uppercase().chain(letters).collect())
                .unwrap_or_default()
        })
        .collect();
    if name.is_empty() { host } else { name.join(" ") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pasted_link_loses_its_tracking_and_anything_else_is_refused() {
        assert_eq!(
            pasted_job_link(
                "  https://jobs.ashbyhq.com/example/0b5a5bb6-8a2f-4b4e-9a63-2f4c7c1d2e3f/application?utm_source=x \n"
            ),
            Ok("https://jobs.ashbyhq.com/example/0b5a5bb6-8a2f-4b4e-9a63-2f4c7c1d2e3f".into())
        );
        assert_eq!(
            pasted_job_link("https://links.notify.careers/CL0/https:%2F%2Fcareers.example.com%2Fjobs%2F42/1/x"),
            Ok("https://careers.example.com/jobs/42".into())
        );
        assert_eq!(
            pasted_job_link("https://careers.example.com/jobs?id=42#apply"),
            Ok("https://careers.example.com/jobs?id=42".into())
        );
        assert!(pasted_job_link("").is_err());
        assert!(pasted_job_link("Backend Engineer at Example").is_err());
        assert!(pasted_job_link("https://example.com/a b").is_err());
    }

    #[test]
    fn the_company_comes_from_the_address_when_the_site_does_not_say() {
        for (address, company) in [
            ("https://jobs.lever.co/example-labs/0b5a5bb6", "Example Labs"),
            ("https://jobs.lever.co/xyz/0b5a5bb6", "XYZ"),
            ("https://job-boards.greenhouse.io/example/jobs/1", "Example"),
            ("https://example.wd5.myworkdayjobs.com/Careers/job/x", "Example"),
            ("https://careers-example.icims.com/jobs/1/job", "Example"),
            ("https://example.eightfold.ai/careers/job/137484449509", "Example"),
            ("https://jobs.example.com/en/position/1/detail", "Example"),
            ("https://www.example.co/careers/42", "Example"),
        ] {
            assert_eq!(company_from_address(address), company, "{address}");
        }
    }

    #[test]
    fn a_page_title_counts_only_when_it_names_the_job() {
        let page = |title: &str| format!("<html><head><TITLE>{title}</TITLE></head></html>");
        assert_eq!(
            page_title(&page("Backend Engineer | Example Careers"), "Example"),
            Some("Backend Engineer".into())
        );
        assert_eq!(
            page_title(&page("Example - Platform Engineer &amp; SRE"), "Example"),
            Some("Platform Engineer & SRE".into())
        );
        assert_eq!(page_title(&page(" \n BambooHR \t"), "Investco"), None);
        assert_eq!(page_title(&page("Example Careers"), "Example"), None);
        assert_eq!(page_title("<html></html>", "Example"), None);
    }

    #[test]
    fn a_scored_job_stays_in_review_with_what_scoring_said() {
        let posting = Posting {
            link: "https://careers.example.com/jobs/42".into(),
            found_at: "2026-12-01T00:00:00Z".parse().unwrap(),
            source: SOURCE.into(),
            company: "Example".into(),
            title: "Engineer".into(),
            location: None,
            email_subject: None,
            stage: Stage::Skipped,
            score: Some(40),
            variant: None,
            flags: None,
            notes: Some("Skipped - 5+ years required".into()),
            address: None,
            sponsorship: None,
        };
        let kept = kept_in_review(posting.clone());
        assert_eq!(kept.stage, Stage::Review);
        assert_eq!(
            kept.notes.as_deref(),
            Some("Added by you; scoring would skip it: Skipped - 5+ years required")
        );
        let ready = Posting {
            stage: Stage::Review,
            notes: Some("Review - 70, Backend/Infra: fits".into()),
            ..posting
        };
        assert_eq!(kept_in_review(ready.clone()), ready);
    }

    #[test]
    fn a_pasted_job_the_store_holds_comes_back_to_review_once_and_is_not_added_twice() {
        let folder = tempfile::tempdir().unwrap();
        let database = folder.path().join("maverick.db");
        let held = |link: &str, stage: Stage| Posting {
            link: link.into(),
            found_at: "2026-12-01T00:00:00Z".parse().unwrap(),
            source: "Simplify".into(),
            company: "Example".into(),
            title: "Engineer".into(),
            location: None,
            email_subject: None,
            stage,
            score: None,
            variant: None,
            flags: None,
            notes: Some("Skipped - title".into()),
            address: Some("https://jobs.lever.co/example/0b5a5bb6-8a2f-4b4e-9a63-2f4c7c1d2e3f".into()),
            sponsorship: None,
        };
        Store::open(&database)
            .unwrap()
            .add_found(&[held("https://simplify.jobs/p/1", Stage::Skipped)])
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let pasted = "https://jobs.lever.co/example/0b5a5bb6-8a2f-4b4e-9a63-2f4c7c1d2e3f/apply?lever-source=x";
        let Added::Known(back) = runtime.block_on(add_job(&database, None, pasted)).unwrap() else {
            panic!("the job is held already");
        };
        assert_eq!(back.link, "https://simplify.jobs/p/1");
        assert_eq!(back.stage, Stage::Review);
        assert_eq!(
            back.notes.as_deref(),
            Some("Added by you; scoring had set it aside: Skipped - title")
        );
        let postings = Store::open(&database).unwrap().postings().unwrap();
        assert_eq!(postings.len(), 1);
        assert_eq!(postings[0], back);
        assert_eq!(
            runtime.block_on(add_job(&database, None, pasted)).unwrap(),
            Added::Known(back)
        );
    }
}
