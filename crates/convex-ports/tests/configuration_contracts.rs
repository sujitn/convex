//! What a configuration comparison names, and what the published schema admits.
#[path = "support/configuration_fixtures.rs"]
mod fixture;

use convex_ports::configuration::{configuration_diff, ReloadClass, SettingChange};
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
