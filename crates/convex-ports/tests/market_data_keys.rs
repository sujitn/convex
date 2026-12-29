//! Market data keys render from their definitions, bindings are bounded, and schema 2
//! observation events leave schema 1 bond quote bytes unchanged.
use convex_core::contracts::*;
use convex_core::ids::{CurrencyPair, Tenor, YearMonth};
use convex_core::types::SpreadType;
use convex_core::Currency;
use convex_ports::market_data::*;
use convex_ports::market_data_keys::*;
use convex_ports::quote_event::{ObservationEvent, QuoteUnit};
use convex_ports::reference_master::*;
use convex_ports::reference_repository::ReferenceError;
use serde_json::json;

fn time(value: &str) -> UtcTimestamp {
    UtcTimestamp::parse(value).unwrap()
}

fn definition(
    key: &str,
    kind: ObservableKind,
    schedule: Option<ObservableSchedule>,
    unit: QuoteUnit,
) -> ObservableDefinition {
    // An explicit-dated key ends at maturity.
    let until = match &schedule {
        Some(ObservableSchedule::Explicit { end, .. }) => {
            Some(time(&format!("{}T00:00:00Z", String::from(*end))))
        }
        _ => None,
    };
    ObservableDefinition {
        market_data_key: MarketDataKey::new(key).unwrap(),
        convention: matches!(
            kind,
            ObservableKind::Deposit { .. }
                | ObservableKind::Ois { .. }
                | ObservableKind::Swap { .. }
                | ObservableKind::Fra { .. }
                | ObservableKind::TenorBasis { .. }
                | ObservableKind::CrossCurrencyBasis { .. }
                | ObservableKind::RepoRate { .. }
                | ObservableKind::InflationZeroCoupon { .. }
                | ObservableKind::InflationYearOnYear { .. }
                | ObservableKind::FxSpot { .. }
                | ObservableKind::FxSwapPoints { .. }
        )
        .then(|| ReferencePin {
            id: ReferenceDataId::new("CONVENTION").unwrap(),
            version: Version::new(1).unwrap(),
        }),
        kind,
        schedule,
        qualifier: None,
        unit,
        sides: SuppliedSides::Mid,
        effective: EffectiveInterval {
            from: time("2026-01-01T00:00:00Z"),
            until,
        },
        provenance: ReferenceProvenance {
            source: SourceId::new("fixture").unwrap(),
            evidence_reference: "fixture".into(),
        },
    }
}

fn index(id: &str) -> ReferenceDataId {
    ReferenceDataId::new(id).unwrap()
}

fn date(value: &str) -> BusinessDate {
    BusinessDate::parse(value).unwrap()
}

#[test]
fn every_schedule_form_renders_one_canonical_key() {
    let sofr = || ObservableKind::Ois {
        rate_index_id: index("USD.SOFR"),
    };
    let cases = [
        (
            "ois:USD.SOFR:5Y",
            sofr(),
            Some(ObservableSchedule::Spot {
                tenor: Tenor::Years(5),
            }),
            QuoteUnit::DecimalRate,
        ),
        (
            "ois:USD.SOFR:1Y1Y",
            sofr(),
            Some(ObservableSchedule::ForwardStart {
                start: Tenor::Years(1),
                tenor: Tenor::Years(1),
            }),
            QuoteUnit::DecimalRate,
        ),
        (
            "ois:USD.SOFR:mtg.2027-01-28",
            sofr(),
            Some(ObservableSchedule::MeetingDated {
                meeting: date("2027-01-28"),
            }),
            QuoteUnit::PercentRate,
        ),
        (
            "swap:USD.SOFR:2027-03-17.2032-03-17",
            ObservableKind::Swap {
                rate_index_id: index("USD.SOFR"),
            },
            Some(ObservableSchedule::Explicit {
                start: date("2027-03-17"),
                end: date("2032-03-17"),
            }),
            QuoteUnit::DecimalRate,
        ),
        (
            "rate_future:USD.SOFR:imm.2027-03",
            ObservableKind::RateFuture {
                rate_index_id: index("USD.SOFR"),
                futures_id: InstrumentId::new("SR3H7").unwrap(),
            },
            Some(ObservableSchedule::Imm {
                contract: YearMonth::new(2027, 3),
            }),
            QuoteUnit::FuturePrice100MinusRate,
        ),
        (
            "futures_convexity:USD.SOFR:imm.2027-03",
            ObservableKind::FuturesConvexity {
                rate_index_id: index("USD.SOFR"),
                futures_id: InstrumentId::new("SR3H7").unwrap(),
            },
            Some(ObservableSchedule::Imm {
                contract: YearMonth::new(2027, 3),
            }),
            QuoteUnit::DecimalRate,
        ),
        (
            "tenor_basis:USD.SOFR/USD.TERM3M:5Y",
            ObservableKind::TenorBasis {
                rate_index_id: index("USD.SOFR"),
                basis_rate_index_id: index("USD.TERM3M"),
            },
            Some(ObservableSchedule::Spot {
                tenor: Tenor::Years(5),
            }),
            QuoteUnit::SpreadBasisPoints,
        ),
        (
            "fx_spot:EURUSD",
            ObservableKind::FxSpot {
                pair: CurrencyPair::new(Currency::EUR, Currency::USD),
            },
            None,
            QuoteUnit::ExchangeRate,
        ),
        (
            "cds_upfront:ACME/senior_unsecured/USD/100bp:5Y",
            ObservableKind::CdsUpfront {
                entity_id: EntityId::new("ACME").unwrap(),
                seniority: index("senior_unsecured"),
                currency: Currency::USD,
                running_coupon_bps: 100,
            },
            Some(ObservableSchedule::Spot {
                tenor: Tenor::Years(5),
            }),
            QuoteUnit::UpfrontFraction,
        ),
        (
            "bond:UST-10Y/asw_yield_yield",
            ObservableKind::BondLevel {
                instrument_id: InstrumentId::new("UST-10Y").unwrap(),
                measure: LevelMeasure::Spread(SpreadType::AssetSwapYieldYield),
            },
            None,
            QuoteUnit::SpreadBasisPoints,
        ),
        (
            "bond:UST-10Y/xccy_asw_yield_yield",
            ObservableKind::BondLevel {
                instrument_id: InstrumentId::new("UST-10Y").unwrap(),
                measure: LevelMeasure::Spread(SpreadType::CrossCurrencyAssetSwapYieldYield),
            },
            None,
            QuoteUnit::SpreadBasisPoints,
        ),
        (
            "curve_value:D.OIS/discount_factor:t50",
            ObservableKind::CurveValue {
                curve_id: CurveId::new("D.OIS").unwrap(),
                measure: CurveValueMeasure::DiscountFactor,
            },
            Some(ObservableSchedule::ModelTime {
                years: ExactDecimal::parse("50.0").unwrap(),
            }),
            QuoteUnit::DiscountFactor,
        ),
    ];
    for (key, kind, schedule, unit) in cases {
        let observable = definition(key, kind, schedule, unit);
        assert_eq!(observable.canonical_key().unwrap(), key);
        observable
            .validate()
            .unwrap_or_else(|error| panic!("{key}: {error:?}"));
    }
}

#[test]
fn a_definition_refuses_what_its_kind_does_not_take() {
    let base = || {
        definition(
            "ois:USD.SOFR:5Y",
            ObservableKind::Ois {
                rate_index_id: index("USD.SOFR"),
            },
            Some(ObservableSchedule::Spot {
                tenor: Tenor::Years(5),
            }),
            QuoteUnit::DecimalRate,
        )
    };
    let refused = |observable: ObservableDefinition| {
        assert!(matches!(
            observable.validate(),
            Err(ReferenceError::InvalidInput(_))
        ));
    };
    let mut misnamed = base();
    misnamed.market_data_key = MarketDataKey::new("ois:USD.SOFR:10Y").unwrap();
    refused(misnamed);
    let mut no_convention = base();
    no_convention.convention = None;
    refused(no_convention);
    let mut wrong_unit = base();
    wrong_unit.unit = QuoteUnit::PricePer100;
    refused(wrong_unit);
    let mut imm = base();
    imm.schedule = Some(ObservableSchedule::Imm {
        contract: YearMonth::new(2027, 3),
    });
    refused(imm);
    let mut zero_tenor = base();
    zero_tenor.schedule = Some(ObservableSchedule::Spot {
        tenor: Tenor::Years(0),
    });
    refused(zero_tenor);
    let mut long_tenor = base();
    long_tenor.schedule = Some(ObservableSchedule::Spot {
        tenor: Tenor::Years(151),
    });
    refused(long_tenor);
    let mut separator = base();
    separator.kind = ObservableKind::Ois {
        rate_index_id: index("USD/SOFR"),
    };
    refused(separator);
    let mut reversed = definition(
        "swap:USD.SOFR:2032-03-17.2027-03-17",
        ObservableKind::Swap {
            rate_index_id: index("USD.SOFR"),
        },
        Some(ObservableSchedule::Explicit {
            start: date("2032-03-17"),
            end: date("2027-03-17"),
        }),
        QuoteUnit::DecimalRate,
    );
    refused(reversed.clone());
    reversed.market_data_key = MarketDataKey::new("swap:USD.SOFR:2027-03-17.2032-03-17").unwrap();
    refused(reversed);
    let explicit = || {
        definition(
            "swap:USD.SOFR:2027-03-17.2032-03-17",
            ObservableKind::Swap {
                rate_index_id: index("USD.SOFR"),
            },
            Some(ObservableSchedule::Explicit {
                start: date("2027-03-17"),
                end: date("2032-03-17"),
            }),
            QuoteUnit::DecimalRate,
        )
    };
    let mut retired_early = explicit();
    retired_early.effective.until = Some(time("2030-01-01T00:00:00Z"));
    retired_early.validate().unwrap();
    let mut open_ended = explicit();
    open_ended.effective.until = None;
    refused(open_ended);
    let mut past_maturity = explicit();
    past_maturity.effective.until = Some(time("2032-03-17T00:00:01Z"));
    refused(past_maturity);
    let mut two_sided_value = definition(
        "curve_value:D.OIS/discount_factor:t50",
        ObservableKind::CurveValue {
            curve_id: CurveId::new("D.OIS").unwrap(),
            measure: CurveValueMeasure::DiscountFactor,
        },
        Some(ObservableSchedule::ModelTime {
            years: ExactDecimal::parse("50").unwrap(),
        }),
        QuoteUnit::DiscountFactor,
    );
    two_sided_value.sides = SuppliedSides::BidAsk;
    refused(two_sided_value);
}

#[test]
fn a_bond_level_names_a_library_spread_type() {
    for (spread, wire) in [
        (SpreadType::AssetSwapPar, "AssetSwapPar"),
        (SpreadType::AssetSwapYieldYield, "AssetSwapYieldYield"),
        (
            SpreadType::CrossCurrencyAssetSwapYieldYield,
            "CrossCurrencyAssetSwapYieldYield",
        ),
    ] {
        let measure = LevelMeasure::Spread(spread);
        let written = json!({ "spread": wire });
        assert_eq!(serde_json::to_value(measure).unwrap(), written);
        assert_eq!(
            serde_json::from_value::<LevelMeasure>(written).unwrap(),
            measure
        );
    }
    assert!(serde_json::from_value::<LevelMeasure>(json!({ "spread": "NoSuchSpread" })).is_err());
}

#[test]
fn a_bond_convention_is_written_bare_and_a_rates_convention_under_rates() {
    let bond = json!({
        "day_count": "Thirty360US",
        "business_day_convention": "Following",
        "end_of_month": true,
        "settlement_days": 2,
        "ex_coupon_days": 0
    });
    let settings: ConventionSettings = serde_json::from_value(bond.clone()).unwrap();
    assert!(matches!(settings, ConventionSettings::Bond(_)));
    assert_eq!(serde_json::to_value(&settings).unwrap(), bond);
    let mut unknown = bond.clone();
    unknown["roll"] = json!("imm");
    let error = serde_json::from_value::<ConventionSettings>(unknown).unwrap_err();
    assert!(
        error.to_string().contains("unknown field `roll`"),
        "{error}"
    );
    let rates = json!({"rates": {
        "spot_lag_business_days": 2,
        "legs": [{
            "rate": {"kind": "fixed"},
            "frequency": "Annual",
            "day_count": "Act360",
            "business_day_convention": "ModifiedFollowing",
            "calendar": "USNY",
            "payment_lag_business_days": 2,
            "end_of_month": false,
            "stub": "short_first"
        }]
    }});
    let settings: ConventionSettings = serde_json::from_value(rates.clone()).unwrap();
    assert!(matches!(&settings, ConventionSettings::Rates(r) if r.legs.len() == 1));
    assert_eq!(serde_json::to_value(&settings).unwrap(), rates);
    settings.validate().unwrap();
}

/// An FX pair's convention is written under `fx`, naming a pair of two currencies, its
/// points scale a power of ten up to 10^8. A leg's notional is written only when it resets, as one floating leg of a
/// two-leg floating convention may.
#[test]
fn an_fx_convention_is_written_under_fx_and_a_resetting_leg_names_its_notional() {
    let fx = json!({"fx": {
        "pair": {"base": "EUR", "quote": "USD"},
        "spot_lag_business_days": 2,
        "base_calendar": "TARGET",
        "quote_calendar": "USNY",
        "points_scale": 10000
    }});
    let settings: ConventionSettings = serde_json::from_value(fx.clone()).unwrap();
    assert!(matches!(&settings, ConventionSettings::Fx(f) if f.points_scale == 10_000));
    assert_eq!(serde_json::to_value(&settings).unwrap(), fx);
    settings.validate().unwrap();
    let ConventionSettings::Fx(convention) = settings else {
        unreachable!()
    };
    for scale in [1, 100, 100_000_000] {
        FxConvention {
            points_scale: scale,
            ..convention.clone()
        }
        .validate()
        .unwrap();
    }
    for scale in [0, 3, 1_000_000_000] {
        assert_eq!(
            FxConvention {
                points_scale: scale,
                ..convention.clone()
            }
            .validate(),
            Err(ReferenceError::InvalidInput(
                "an FX points scale is a power of ten up to 10^8"
            )),
            "{scale}"
        );
    }
    assert!(FxConvention {
        spot_lag_business_days: 6,
        ..convention.clone()
    }
    .validate()
    .is_err());
    assert_eq!(
        FxConvention {
            pair: CurrencyPair::new(Currency::EUR, Currency::EUR),
            ..convention
        }
        .validate(),
        Err(ReferenceError::InvalidInput(
            "a currency pair names two currencies"
        ))
    );

    let leg = |rate: serde_json::Value| {
        json!({
            "rate": rate, "frequency": "Quarterly", "day_count": "Act360",
            "business_day_convention": "ModifiedFollowing", "calendar": "USNY",
            "payment_lag_business_days": 2, "end_of_month": false, "stub": "short_first",
        })
    };
    let floating =
        |index: &str| json!({"kind": "floating", "rate_index": {"id": index, "version": 1}});
    let mut resetting = leg(floating("USD.SOFR"));
    resetting["notional"] = json!("resets_to_fx_forward");
    let cross_currency = json!({"rates": {"spot_lag_business_days": 2, "legs": [leg(floating("EUR.ESTR")), resetting.clone()]}});
    let settings: ConventionSettings = serde_json::from_value(cross_currency.clone()).unwrap();
    assert_eq!(serde_json::to_value(&settings).unwrap(), cross_currency);
    settings.validate().unwrap();
    let refused = |legs: Vec<serde_json::Value>| {
        let settings: ConventionSettings =
            serde_json::from_value(json!({"rates": {"spot_lag_business_days": 2, "legs": legs}}))
                .unwrap();
        assert_eq!(
            settings.validate(),
            Err(ReferenceError::InvalidInput(
                "a resetting notional is on one leg of a two-leg floating convention"
            ))
        );
    };
    refused(vec![resetting.clone(), resetting.clone()]);
    refused(vec![leg(json!({"kind": "fixed"})), resetting.clone()]);
    refused(vec![resetting]);
}

#[test]
fn a_binding_names_a_field_and_a_positive_bounded_scale() {
    let binding = |fields: ProviderFields, scale: &str| SourceBinding {
        market_data_key: MarketDataKey::new("ois:USD.SOFR:5Y").unwrap(),
        source: SourceId::new("rates-feed").unwrap(),
        external: ExternalIdentifier::Provider {
            namespace: SourceId::new("rates-feed").unwrap(),
            value: "SOFR-OIS-5Y".into(),
        },
        fields,
        scale: ExactDecimal::parse(scale).unwrap(),
        effective: EffectiveInterval {
            from: time("2026-01-01T00:00:00Z"),
            until: None,
        },
        provenance: ReferenceProvenance {
            source: SourceId::new("fixture").unwrap(),
            evidence_reference: "fixture".into(),
        },
    };
    let mid = || ProviderFields {
        bid: None,
        ask: None,
        mid: Some(ProviderField::new("MID").unwrap()),
    };
    binding(mid(), "0.01").validate().unwrap();
    let none = ProviderFields {
        bid: None,
        ask: None,
        mid: None,
    };
    assert!(binding(none, "1").validate().is_err());
    assert!(binding(mid(), "0").validate().is_err());
    assert!(binding(mid(), "-1").validate().is_err());
    assert!(binding(mid(), "1000001").validate().is_err());
    assert!(ProviderField::new("has space").is_err());
    assert!(ProviderField::new("x".repeat(65)).is_err());
    let key = MasterKey::SourceBinding(binding(mid(), "1").observation_key());
    assert_eq!(
        key.storage_key(),
        "source_binding/ois:USD.SOFR:5Y|rates-feed"
    );
}

fn observation() -> serde_json::Value {
    json!({
        "schema_version": 2,
        "key": {"market_data_key": "ois:USD.SOFR:5Y", "source": "rates-feed"},
        "binding_version": 1,
        "session": "rates-feed/connection-A",
        "sequence": 7,
        "source_time_ms": 1_790_000_000_000_i64,
        "receive_time_ms": 1_790_000_000_001_i64,
        "quality": "live",
        "entitled": true,
        "entitlement_tags": [],
        "evidence_reference": null,
        "event": {"kind": "image", "fields": [
            {"field": "bid", "update": {"action": "set", "value": {"value": "0.03412", "unit": "decimal_rate"}}},
            {"field": "ask", "update": {"action": "set", "value": {"value": "0.03418", "unit": "decimal_rate"}}}
        ]}
    })
}

#[test]
fn an_observation_is_a_schema_two_event_naming_its_binding() {
    let event: ObservationEvent = serde_json::from_value(observation()).unwrap();
    event.validate().unwrap();
    assert_eq!(serde_json::to_value(&event).unwrap(), observation());
    let mut unbound = observation();
    unbound.as_object_mut().unwrap().remove("binding_version");
    let unbound: ObservationEvent = serde_json::from_value(unbound).unwrap();
    assert!(unbound.validate().is_err());
    let mut schema_one = observation();
    schema_one["schema_version"] = json!(1);
    let schema_one: ObservationEvent = serde_json::from_value(schema_one).unwrap();
    assert!(schema_one.validate().is_err());
    let mut bond_field = observation();
    bond_field["event"]["fields"][0]["field"] = json!("bid_price");
    assert!(serde_json::from_value::<ObservationEvent>(bond_field).is_err());
    // A bond quote cannot read as an observation, nor an observation as a bond quote.
    assert!(serde_json::from_value::<QuoteEvent>(observation()).is_err());
}

#[test]
fn a_schema_one_bond_quote_keeps_its_bytes_and_names_no_binding() {
    let line = include_str!("../../convex-ext-file/tests/fixtures/sequenced-quotes.jsonl")
        .lines()
        .next()
        .unwrap();
    let event: QuoteEvent = serde_json::from_str(line).unwrap();
    assert_eq!(event.binding_version, None);
    let original: serde_json::Value = serde_json::from_str(line).unwrap();
    assert_eq!(serde_json::to_value(&event).unwrap(), original);
    let mut bound = event.clone();
    bound.binding_version = Some(Version::new(1).unwrap());
    assert!(bound.validate().is_err());
}
