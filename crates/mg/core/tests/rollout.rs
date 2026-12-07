//! Tests for rollout draws.

use fedi_decentralized_domain::Rollouts;

use super::*;

fn feature(name: &str) -> RolloutFeature {
    RolloutFeature::new(name).unwrap()
}

/// Seed `0, 1, ..., 31`.
fn test_seed() -> RolloutSeed {
    RolloutSeed(std::array::from_fn(|index| u8::try_from(index).unwrap()))
}

/// The draw format is fixed: an MG's draw must not change across releases,
/// or a rollout would reshuffle which MGs run a feature. The expected values
/// are SHA-256 computed outside this code.
#[test]
fn draws_follow_the_pinned_format() {
    assert_eq!(
        test_seed().draw(&feature("aleph_backup_batch")),
        RolloutDraw::new(2_412_067_763)
    );
    assert_eq!(
        test_seed().draw(&feature("seat_runtime")),
        RolloutDraw::new(3_521_439_432)
    );
}

/// At 50%, about half the MGs run each feature and about a quarter run
/// both: draws are independent between features and between seeds. A draw
/// that ignored the feature would put the same half in both; one that
/// ignored the seed would put all or none.
#[test]
fn draws_are_independent_between_mgs_and_features() {
    let half: Rollouts = serde_json::from_str(r#"{"a":[[0,50]],"b":[[0,50]]}"#).unwrap();
    let (a, b) = (feature("a"), feature("b"));
    let (mut in_a, mut in_b, mut in_both) = (0, 0, 0);
    for index in 0..2_000_u32 {
        let mut bytes = [0; 32];
        bytes[..4].copy_from_slice(&index.to_be_bytes());
        let seed = RolloutSeed(bytes);
        let runs =
            |feature: &RolloutFeature| half.get(feature).unwrap().includes(seed.draw(feature), 0);
        let (runs_a, runs_b) = (runs(&a), runs(&b));
        in_a += usize::from(runs_a);
        in_b += usize::from(runs_b);
        in_both += usize::from(runs_a && runs_b);
    }
    // Binomial standard deviations are about 22 and 19; allow 5 of them.
    assert!((890..=1_110).contains(&in_a), "{in_a}");
    assert!((890..=1_110).contains(&in_b), "{in_b}");
    assert!((405..=595).contains(&in_both), "{in_both}");
}

/// The seed is created once and kept: reopening the database draws the same.
#[tokio::test]
async fn the_seed_persists_across_reopening_the_database() {
    let temp = tempfile::tempdir().unwrap();
    let first = RolloutSeed::load(&Db::open(temp.path()).await.unwrap())
        .await
        .unwrap();
    let again = RolloutSeed::load(&Db::open(temp.path()).await.unwrap())
        .await
        .unwrap();
    assert_eq!(first.0, again.0);
    let other = tempfile::tempdir().unwrap();
    let fresh = RolloutSeed::load(&Db::open(other.path()).await.unwrap())
        .await
        .unwrap();
    assert_ne!(first.0, fresh.0);
}
