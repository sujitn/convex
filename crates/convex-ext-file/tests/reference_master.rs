use convex_ext_file::MemoryReferenceRepository;
use std::sync::Arc;
#[path = "../../convex-ports/tests/support/master_conformance.rs"]
mod conformance;

#[tokio::test]
async fn remap_preserves_identity_and_historical_resolution() {
    conformance::remap_preserves_identity_and_historical_resolution(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}
#[tokio::test]
async fn ambiguity_and_missing_terms_fail_closed() {
    conformance::ambiguity_and_missing_terms_fail_closed(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}
#[tokio::test]
async fn schedule_correction_preserves_snapshot_replay() {
    conformance::schedule_correction_preserves_snapshot_replay(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}
#[tokio::test]
async fn entity_resources_and_corrections_are_pinned() {
    conformance::entity_resources_and_corrections_are_pinned(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn master_compare_and_set_race() {
    conformance::master_compare_and_set_race(Arc::new(MemoryReferenceRepository::default())).await;
}

#[tokio::test]
async fn limit_sets_and_proposals_commit_together_and_list_by_kind() {
    conformance::limit_sets_and_proposals_commit_together_and_list_by_kind(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn limit_acknowledgements_compare_and_set_and_list_by_kind() {
    conformance::limit_acknowledgements_compare_and_set_and_list_by_kind(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn books_page_in_order_and_version_with_compare_and_set() {
    conformance::books_page_in_order_and_version_with_compare_and_set(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn a_closed_book_version_retires_the_book_from_its_end() {
    conformance::a_closed_book_version_retires_the_book_from_its_end(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn a_pricing_rule_can_be_ended_after_its_bond_is_deleted() {
    conformance::a_pricing_rule_can_be_ended_after_its_bond_is_deleted(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn a_bounded_pricing_rule_or_benchmark_set_version_ends_it() {
    conformance::a_bounded_pricing_rule_or_benchmark_set_version_ends_it(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn pricing_rules_and_benchmark_sets_link_to_stored_bonds() {
    conformance::pricing_rules_and_benchmark_sets_link_to_stored_bonds(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn fx_and_cross_currency_observables_link_to_their_conventions() {
    conformance::fx_and_cross_currency_observables_link_to_their_conventions(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn observables_and_bindings_link_to_their_resources() {
    conformance::observables_and_bindings_link_to_their_resources(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn an_observable_keeps_its_listed_contract() {
    conformance::an_observable_keeps_its_listed_contract(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn an_overnight_future_fits_its_contract() {
    conformance::an_overnight_future_fits_its_contract(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn curve_definitions_link_to_keys_and_dependencies() {
    conformance::curve_definitions_link_to_keys_and_dependencies(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn curve_groups_link_to_the_groups_they_depend_on() {
    conformance::curve_groups_link_to_the_groups_they_depend_on(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn the_largest_curve_definition_commits() {
    conformance::the_largest_curve_definition_commits(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn market_overrides_expire_and_prune() {
    conformance::market_overrides_expire_and_prune(Arc::new(MemoryReferenceRepository::default()))
        .await;
}

#[tokio::test]
async fn only_a_curve_of_zero_rates_is_shifted() {
    let repo = Arc::new(MemoryReferenceRepository::default());
    conformance::only_a_curve_of_zero_rates_is_shifted(repo).await;
}

#[tokio::test]
async fn a_set_is_frozen_by_date() {
    conformance::a_set_is_frozen_by_date(Arc::new(MemoryReferenceRepository::default())).await;
}

#[tokio::test]
async fn market_data_rules_select_observed_keys() {
    conformance::market_data_rules_select_observed_keys(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn calendars_are_revised_open_ended_and_named_by_id() {
    conformance::calendars_are_revised_open_ended_and_named_by_id(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn inflation_records_link_to_their_index() {
    conformance::inflation_records_link_to_their_index(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn a_resources_versions_list_in_order_from_any_version() {
    conformance::a_resources_versions_list_in_order_from_any_version(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}

#[tokio::test]
async fn a_floating_note_reads_its_index_calendar_at_the_cutoff() {
    conformance::a_floating_note_reads_its_index_calendar_at_the_cutoff(Arc::new(
        MemoryReferenceRepository::default(),
    ))
    .await;
}
