//! Reads and scores real postings into a scratch database, so it runs only when asked:
//! `MAVERICK_E2E_PASTE="<link> <link>" cargo test -p maverick-core --test live_paste -- --ignored --nocapture`.
//! It scores with the user's own answers file when there is one.

use maverick_core::paste::{self, Added};
use maverick_core::score::Profile;
use maverick_core::store::Store;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "reads real postings and runs the scoring model"]
async fn pasted_jobs_land_in_review_with_a_title_and_company() {
    let links = std::env::var("MAVERICK_E2E_PASTE").expect("set MAVERICK_E2E_PASTE to posting links");
    let scratch = tempfile::tempdir().unwrap();
    let database = scratch.path().join("maverick.db");
    let profile = maverick_core::answers_path().and_then(|answers| Profile::load_optional(&answers).ok().flatten());
    for link in links.split_whitespace() {
        match paste::add_job(&database, profile.as_ref(), link).await {
            Ok(Added::New(posting)) => println!(
                "{link}\n  {} | {} | {:?} | score {:?} | {:?}\n  notes: {}",
                posting.title,
                posting.company,
                posting.stage,
                posting.score,
                posting.address,
                posting.notes.unwrap_or_default()
            ),
            Ok(Added::Known(posting)) => println!("{link}\n  known: {}", posting.title),
            Err(why) => println!("{link}\n  refused: {why}"),
        }
    }
    let held = Store::open(&database).unwrap().postings().unwrap();
    assert!(!held.is_empty(), "no posting was added");
    assert!(
        held.iter()
            .all(|posting| posting.stage == maverick_core::jobs::Stage::Review
                && !posting.title.is_empty()
                && !posting.company.is_empty())
    );
}
