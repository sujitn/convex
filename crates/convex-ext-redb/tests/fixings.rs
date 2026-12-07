//! Published fixings on the redb database: several keys read in one transaction resolve
//! as each read alone does.
#[path = "../../convex-ports/tests/support/snapshot_fixtures.rs"]
mod fixture;

use convex_core::contracts::BusinessDate;
use convex_ext_redb::open_redb_storage;
use convex_ports::fixing::FixingRepository;

#[tokio::test]
async fn keys_read_together_resolve_as_each_read_alone() {
    let directory = tempfile::tempdir().unwrap();
    let fixings = open_redb_storage(directory.path().join("inputs.redb"))
        .unwrap()
        .fixings;
    let known_at = fixture::time("2026-10-02T15:00:00Z");
    let mut thursday = fixture::fixing(1, "2026-10-02T14:00:00Z", "2026-10-02T14:00:01Z", "0.041");
    thursday.key.observation_date = BusinessDate::parse("2026-09-30").unwrap();
    let first = fixture::fixing(1, "2026-10-02T14:00:00Z", "2026-10-02T14:00:01Z", "0.042");
    // A revision recorded after the cutoff is not known by it.
    let revised = fixture::fixing(2, "2026-10-02T14:30:00Z", "2026-10-03T09:00:00Z", "0.05");
    fixings
        .publish(&[thursday.clone(), first.clone(), revised])
        .await
        .unwrap();
    let mut absent = fixture::fixing_key();
    absent.observation_date = BusinessDate::parse("2026-09-29").unwrap();
    let keys = [first.key.clone(), absent, thursday.key.clone()];
    let together = fixings.get_many_at(&keys, known_at).await.unwrap();
    assert_eq!(together, [Some(first), None, Some(thursday)]);
    for (key, fixing) in keys.iter().zip(&together) {
        assert_eq!(&fixings.get_at(key, known_at).await.unwrap(), fixing);
    }
}
