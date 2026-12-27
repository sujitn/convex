//! What a configuration comparison names, and what the published schema admits.
#[path = "support/configuration_fixtures.rs"]
mod fixture;

use convex_ports::configuration::{configuration_diff, ReloadClass, SettingChange};
use convex_ports::snapshot::SharedCalibration;
use convex_ports::storage::OptionModelAssumption;
use fixture::document;

fn assumption(volatility: f64) -> OptionModelAssumption {
    OptionModelAssumption {
        mean_reversion: 0.03,
        volatility,
        reason: "explicit desk assumption".into(),
    }
}

/// An option model added, removed or changed in any part is named, and applies hot.
#[test]
fn a_changed_option_model_is_named_and_applies_hot() {
    let configured = |option_model: Option<OptionModelAssumption>| {
        let mut document = document(1);
        document.pricing.option_model = option_model;
        document
    };
    let base = configured(Some(assumption(0.01)));
    let named = [SettingChange {
        field: "pricing.option_model".into(),
        reload: ReloadClass::Hot,
    }];
    for option_model in [
        None,
        Some(assumption(0.02)),
        Some(OptionModelAssumption {
            mean_reversion: 0.05,
            ..assumption(0.01)
        }),
        Some(OptionModelAssumption {
            reason: "restated".into(),
            ..assumption(0.01)
        }),
    ] {
        assert_eq!(configuration_diff(&base, &configured(option_model)), named);
    }
    assert_eq!(configuration_diff(&configured(None), &base), named);
    assert!(configuration_diff(&base, &base).is_empty());
}

/// Captures listed in another order, or a capture's curves in another order, are no change,
/// and give one assembly, in the order a snapshot holds them; a changed, added or removed
/// capture needs a restart.
#[test]
fn only_a_changed_capture_is_named_and_needs_a_restart() {
    let capture = |graph_id: &str, curve_ids: &[&str]| -> SharedCalibration {
        fixture::snapshot::calibration(graph_id, curve_ids).into()
    };
    let listed = |captures: &[&SharedCalibration]| {
        let mut document = document(1);
        document.assembly.calibrations = captures.iter().copied().cloned().collect();
        document
    };
    let eur = capture("EUR", &["EUR-FIXTURE"]);
    let usd = capture("USD", &["USD-DISCOUNT", "USD-PROJECTION"]);
    let base = listed(&[&eur, &usd]);
    let mut relisted = usd.clone();
    relisted.make_mut().curves.reverse();
    let reordered = listed(&[&relisted, &eur]);
    assert_ne!(relisted, usd);
    assert!(configuration_diff(&base, &reordered).is_empty());
    let at = fixture::snapshot::time("2026-10-02T15:00:00Z");
    let effective = reordered.effective_assembly(at, at, fixture::snapshot::version(1));
    assert_eq!(effective.unwrap().calibrations, base.assembly.calibrations);

    let named = [SettingChange {
        field: "assembly.curves".into(),
        reload: ReloadClass::RestartRequired,
    }];
    let mut revised = eur.clone();
    revised.make_mut().version = fixture::snapshot::version(12);
    let gbp = capture("GBP", &["GBP-FIXTURE"]);
    for changed in [
        listed(&[&revised, &usd]),
        listed(&[&usd]),
        listed(&[&eur, &gbp, &usd]),
    ] {
        assert_eq!(configuration_diff(&base, &changed), named);
    }
}

/// The published schema admits exactly the option model's settings, under the pricing
/// configuration.
#[test]
fn the_configuration_schema_holds_the_option_model() {
    let schema = convex_ports::configuration_schema::configuration_schema();
    let definition = |name: &str| {
        schema["$defs"][name]["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("no {name}"))
    };
    assert!(definition("pricing").contains_key("option_model"));
    let wire = serde_json::to_value(assumption(0.01)).unwrap();
    let written: Vec<_> = wire.as_object().unwrap().keys().collect();
    let admitted: Vec<_> = definition("option_model").keys().collect();
    assert_eq!(admitted, written);
}
