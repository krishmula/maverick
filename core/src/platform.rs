//! The application platform a posting lives on, as the user knows it.

use serde::{Deserialize, Serialize};

use crate::apply::{self, System};
use crate::jobs::{self, Posting};

/// Where a posting takes applications. Maverick fills and submits forms on Ashby, Greenhouse,
/// Lever, Workday, iCIMS and Eightfold. Other sites may need the user to submit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Platform {
    Ashby,
    Greenhouse,
    Workday,
    Icims,
    Lever,
    AmazonJobs,
    Eightfold,
    OracleCloud,
    Simplify,
    LinkedIn,
    CompanySite,
}

impl Platform {
    pub const ALL: [Self; 11] = [
        Self::Ashby,
        Self::Greenhouse,
        Self::Workday,
        Self::Icims,
        Self::Lever,
        Self::AmazonJobs,
        Self::Eightfold,
        Self::OracleCloud,
        Self::Simplify,
        Self::LinkedIn,
        Self::CompanySite,
    ];

    /// The platform of the posting at `address`.
    pub fn of(address: &str) -> Self {
        if let Some(system) = System::configured(address) {
            return match system {
                System::Ashby => Self::Ashby,
                System::Greenhouse => Self::Greenhouse,
                System::Lever => Self::Lever,
                System::Workday => Self::Workday,
                System::Icims => Self::Icims,
                System::Amazon => Self::AmazonJobs,
                System::Eightfold => Self::Eightfold,
                System::Generic => Self::CompanySite,
            };
        }
        let host = host(address);
        let on = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
        if on("simplify.jobs") {
            Self::Simplify
        } else if on("amazon.jobs") {
            Self::AmazonJobs
        } else if on("oraclecloud.com") {
            Self::OracleCloud
        } else if on("lever.co") {
            Self::Lever
        } else if on("linkedin.com") {
            Self::LinkedIn
        } else {
            Self::CompanySite
        }
    }

    /// Whether this platform starts selected in the default Auto-apply scope.
    pub fn fillable(self) -> bool {
        matches!(self, Self::Ashby | Self::Greenhouse | Self::Lever | Self::Workday)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Ashby => "Ashby",
            Self::Greenhouse => "Greenhouse",
            Self::Workday => "Workday",
            Self::Icims => "iCIMS",
            Self::Lever => "Lever",
            Self::AmazonJobs => "Amazon Jobs",
            Self::Eightfold => "Eightfold",
            Self::OracleCloud => "Oracle Cloud",
            Self::Simplify => "Simplify",
            Self::LinkedIn => "LinkedIn",
            Self::CompanySite => "Company site",
        }
    }
}

fn host(address: &str) -> &str {
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// The posting's own address: the one scoring found, else the one a job board's link wraps,
/// without anything a tracker or a campaign added.
pub fn address_of(posting: &Posting) -> String {
    let address = jobs::posting_address(posting.address.as_deref().unwrap_or(&posting.link));
    apply::posting_address(&address).unwrap_or(address)
}

/// Compare a tracker link and a posting without changing the URL used for navigation.
/// Workday can rename a job while retaining its requisition. Keep the host, tenant,
/// career site and complete requisition (including any numeric suffix).
pub fn application_key(link: &str) -> String {
    let address = jobs::posting_address(link);
    if let Some(workday) = crate::workday::posting_address(&address) {
        if let Some((site, slug)) = workday.rsplit_once("/job/")
            && let Some((_, id)) = slug.split_once('_')
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && id.bytes().any(|b| b.is_ascii_digit())
            && id.bytes().any(|b| b.is_ascii_alphabetic())
        {
            return format!("workday:{site}/{id}");
        }
        return workday;
    }
    apply::posting_address(&address).unwrap_or(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_address_names_its_platform() {
        for (address, platform) in [
            (
                "https://jobs.ashbyhq.com/example/0f3b8231-3a32-478a-b994-3441f4bb9401",
                Platform::Ashby,
            ),
            (
                "https://job-boards.greenhouse.io/example/jobs/123",
                Platform::Greenhouse,
            ),
            ("https://www.amazon.jobs/en/jobs/123/engineer", Platform::AmazonJobs),
            (
                "https://example.fa.us2.oraclecloud.com/hcmUI/job/1",
                Platform::OracleCloud,
            ),
            ("https://jobs.lever.co/example/1", Platform::Lever),
            ("https://example.eightfold.ai/careers/job/123", Platform::Eightfold),
            ("https://simplify.jobs/p/9", Platform::Simplify),
            ("https://careers.example.com/jobs/1", Platform::CompanySite),
        ] {
            assert_eq!(Platform::of(address), platform, "{address}");
        }
    }
}
