//! Explicit fixture settings, never used by production construction.
#![allow(dead_code)] // Each test suite uses a subset of these shared fixture constructors.
use convex_core::contracts::*;
use convex_core::daycounts::DayCountConvention;
use convex_ports::reference_data::BondReferenceData;
use convex_ports::reference_master::*;
use std::str::FromStr;

pub fn terms(bond: &BondReferenceData) -> BondContractTerms {
    let mut value: BondContractTerms =
        serde_json::from_str(include_str!("../fixtures/bond_contract_terms.json")).unwrap();
    value.dated_date = BusinessDate::try_from(bond.issue_date).unwrap();
    value.stub = if bond.first_coupon_date.is_some() {
        BondStub::ShortFirst
    } else {
        BondStub::None
    };
    value.issuer.entity_id = EntityId::new(&bond.issuer_id).unwrap();
    value.settings.day_count = DayCountConvention::from_str(&bond.day_count).unwrap();
    value.convention.id =
        ReferenceDataId::new(format!("fixture-{:?}", value.settings.day_count)).unwrap();
    value
}

pub fn complete(mut bond: BondReferenceData) -> BondReferenceData {
    // Make an existing implicit short front period explicit in fictional test inputs.
    // This keeps the maturity-anchored cash-flow dates of the original fixtures.
    if bond.first_coupon_date.is_none() && [1, 2, 4, 12].contains(&bond.frequency) {
        let months = (12 / bond.frequency) as i32;
        let mut date = bond.maturity_date.unwrap();
        let mut first = date;
        for _ in 0..1200 {
            let previous = date.add_months(-months).unwrap();
            if previous <= bond.issue_date {
                if previous != bond.issue_date {
                    bond.first_coupon_date = Some(first);
                }
                break;
            }
            date = previous;
            first = date;
        }
    }
    bond.contractual_terms = Some(terms(&bond));
    bond
}

/// `bond`'s issuer, calendar and convention, its calendar compiled SIFMA.
pub fn resources(bond: &BondReferenceData) -> Vec<MasterChange> {
    resources_on(bond, BondCalendar::Sifma)
}

/// `bond`'s issuer, calendar and convention, its calendar compiled to `code`.
pub fn resources_on(bond: &BondReferenceData, code: BondCalendar) -> Vec<MasterChange> {
    let terms = bond.contractual_terms.as_ref().unwrap();
    let provenance = terms.provenance.clone();
    let effective = terms.effective;
    vec![
        MasterChange {
            expected_version: None,
            definition: MasterDefinition::Entity(Box::new(EntityDefinition {
                entity_id: terms.issuer.entity_id.clone(),
                legal_name: bond.issuer_name.clone(),
                parent: None,
                country: bond.country_of_risk.clone(),
                effective,
                provenance: provenance.clone(),
            })),
        },
        MasterChange {
            expected_version: None,
            definition: MasterDefinition::Calendar(std::sync::Arc::new(CalendarDefinition {
                calendar_id: terms.calendar_id.clone(),
                rules: CalendarRules::Compiled {
                    code,
                    rule_version: ModelId::new(SUPPORTED_BOND_CALENDAR_RULES).unwrap(),
                },
                coverage_from: BusinessDate::parse("1900-01-01").unwrap(),
                coverage_until: BusinessDate::parse("2100-12-31").unwrap(),
                effective,
                provenance: provenance.clone(),
            })),
        },
        MasterChange {
            expected_version: None,
            definition: MasterDefinition::Convention(Box::new(ConventionDefinition {
                convention_id: terms.convention.id.clone(),
                settings: convex_ports::reference_master::ConventionSettings::Bond(
                    terms.settings.clone(),
                ),
                effective,
                provenance,
            })),
        },
    ]
}

/// `bond` as a SOFR floating rate note at 45 bp over rate index `rate_index_id`, version 1,
/// reset semi-annually and paid two business days late.
pub fn floating_note(mut bond: BondReferenceData, rate_index_id: &str) -> BondReferenceData {
    bond.bond_type = convex_ports::reference_data::BondType::FloatingRate;
    bond.coupon_rate = None;
    bond.floating_terms = Some(
        serde_json::from_value(serde_json::json!({
            "index": "Sofr", "spread": "45", "reset_frequency": 2, "cap": null, "floor": null
        }))
        .unwrap(),
    );
    let terms = bond.contractual_terms.as_mut().unwrap();
    terms.payment_lag = 2;
    terms.floating_mechanics = Some(FloatingMechanics {
        index: ReferencePin {
            id: ReferenceDataId::new(rate_index_id).unwrap(),
            version: Version::new(1).unwrap(),
        },
        overrides: FloatingConventions::default(),
    });
    bond
}

/// SOFR as rate index `rate_index_id` on calendar `calendar_id`, published a business day
/// late at 13:00 UTC, with a two-day lookback, in force with `bond`'s terms.
pub fn sofr_index(
    bond: &BondReferenceData,
    rate_index_id: &str,
    calendar_id: ReferenceDataId,
) -> RateIndexDefinition {
    let terms = bond.contractual_terms.as_ref().unwrap();
    RateIndexDefinition {
        rate_index_id: ReferenceDataId::new(rate_index_id).unwrap(),
        index_id: IndexId::new("USD-SOFR").unwrap(),
        currency: bond.currency,
        kind: RateIndexKind::Overnight,
        fixing_source: SourceId::new("fixture-administrator").unwrap(),
        calendar_id,
        publication_lag_business_days: 1,
        publication_utc_seconds: 13 * 3600,
        conventions: FloatingConventions {
            lookback_business_days: Some(2),
            observation_shift: Some(false),
            lockout_business_days: Some(0),
            ..FloatingConventions::default()
        },
        effective: terms.effective,
        provenance: terms.provenance.clone(),
    }
}
