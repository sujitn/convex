//! Reference resources, observables and definitions of the curve suites: a deposit curve
//! on a fictional index, and a USD multi-curve group on a SIFMA calendar. And what a built
//! group's capture holds.
#![allow(dead_code)] // Suites use different subsets of these fixtures.

use std::collections::{BTreeMap, BTreeSet};

use convex::library::LibraryInputs;
use convex::rate_calibration::RateCurveRecipe;
use convex_core::calendars::{checked::add_business_days, USGovernmentCalendar};
use convex_core::contracts::*;
use convex_core::ids::YearMonth;
use convex_core::Date;
use convex_engine::calibration_replay::{rebuild_captured_curves, CapturedCurves};
use convex_engine::curve_instances::*;
use convex_engine::market_data_sets::{SetCurves, SetCurvesError};
use convex_ports::curve_definition::*;
use convex_ports::fixing::{FixingKey, FixingRepository, PublishedFixing};
use convex_ports::market_data_keys::*;
use convex_ports::market_data_set::{
    DatedMarketDataSet, MarketDataSetImage, OverrideVersion, ResolvedObservation,
};
use convex_ports::market_override::*;
use convex_ports::quote_event::{QuoteUnit as PortsUnit, QuoteValue};
use convex_ports::reference_master::*;
use convex_ports::reference_repository::{ReferenceCommand, ReferenceCommit, ReferenceRepository};
use convex_ports::snapshot::SharedCalibration;
use serde_json::{json, Value};

pub fn time(value: &str) -> UtcTimestamp {
    UtcTimestamp::parse(value).unwrap()
}

pub fn provenance() -> ReferenceProvenance {
    ReferenceProvenance {
        source: SourceId::new("fixture").unwrap(),
        evidence_reference: "golden".into(),
    }
}

pub fn stamp(label: &str) -> InstanceStamp {
    InstanceStamp {
        label: label.into(),
        version: Version::new(7).unwrap(),
        recorded_at: time("2026-10-02T15:00:00Z"),
        source: SourceId::new("convex-curve-instances").unwrap(),
        model_id: ModelId::new("curve-definitions-v1").unwrap(),
        max_age_ms: 86_400_000,
    }
}

/// A deposit observable on a fictional index, for a spot tenor in years.
pub fn deposit(years: u32) -> ObservableDefinition {
    ObservableDefinition {
        market_data_key: MarketDataKey::new(format!("deposit:USD.FIXTURE:{years}Y")).unwrap(),
        kind: ObservableKind::Deposit {
            rate_index_id: ReferenceDataId::new("USD.FIXTURE").unwrap(),
        },
        schedule: Some(ObservableSchedule::Spot {
            tenor: convex_core::ids::Tenor::Years(years),
        }),
        convention: Some(ReferencePin {
            id: ReferenceDataId::new("USD-DEPOSIT").unwrap(),
            version: Version::new(1).unwrap(),
        }),
        qualifier: None,
        unit: PortsUnit::DecimalRate,
        sides: SuppliedSides::Mid,
        effective: effective(),
        provenance: provenance(),
    }
}

/// The deposit's one-leg convention: no spot lag, ACT/360, following on a weekends-only
/// calendar.
pub fn deposit_convention() -> MasterDefinition {
    MasterDefinition::Convention(Box::new(ConventionDefinition {
        convention_id: ReferenceDataId::new("USD-DEPOSIT").unwrap(),
        settings: ConventionSettings::Rates(RatesConvention {
            spot_lag_business_days: 0,
            legs: vec![LegConvention {
                rate: LegRate::Fixed,
                frequency: convex_core::types::Frequency::Zero,
                day_count: convex_core::daycounts::DayCountConvention::Act360,
                business_day_convention: convex_core::calendars::BusinessDayConvention::Following,
                calendar_id: ReferenceDataId::new("actual-calendar").unwrap(),
                payment_lag_business_days: 0,
                end_of_month: false,
                stub: BondStub::None,
                notional: LegNotional::Constant,
            }],
        }),
        effective: effective(),
        provenance: provenance(),
    }))
}

/// The calibrated two-deposit discount curve the calibration replay fixture captures.
pub fn deposit_curve() -> CurveDefinition {
    let node = |label: &str, years: u32| NodeDefinition {
        label: ReferenceDataId::new(label).unwrap(),
        market_data_key: deposit(years).market_data_key,
        side: ObservationSide::Mid,
        date_rule: NodeDateRule::EndDate,
        clash: None,
        convexity: None,
        declared_spread: None,
        tolerance: Some(ExactDecimal::parse("0.000000000001").unwrap()),
        required: true,
    };
    CurveDefinition {
        curve_id: CurveId::new("USD-FIXTURE").unwrap(),
        currency: convex_core::Currency::USD,
        construction: json!({
            "role": {"kind": "Discount", "collateral_currency": "USD"},
            "time_basis": "Act360", "representation": {"ZeroRates": {"compounding": "Continuous"}},
            "interpolation": "Linear", "extrapolation": "Flat", "calibration": "Piecewise",
            "fit": {"family": "rates",
                "bootstrap": {"lower_zero": -0.08, "upper_zero": 0.15, "max_iterations": 100},
                "overlap_policy": "Reject",
                "history": {"unpublished": "Forecast", "final_only": true, "on_payment": "Include"},
                "controls": controls()}}),
        form: CurveForm::Calibrated,
        origin: None,
        nodes: vec![node("deposit.1", 1), node("deposit.2", 2)],
        depends_on: vec![],
        effective: effective(),
        provenance: provenance(),
    }
}

pub fn deposit_values() -> BTreeMap<MarketDataKey, ResolvedObservation> {
    [(1, "0.02", 21), (2, "0.03", 22)]
        .into_iter()
        .map(|(years, value, revision)| {
            (
                deposit(years).market_data_key,
                ResolvedObservation {
                    source: SourceId::new("rates-feed").unwrap(),
                    unit: PortsUnit::DecimalRate,
                    bid: None,
                    ask: None,
                    mid: Some(ExactDecimal::parse(value).unwrap()),
                    quality: DataQuality::Valid,
                    source_time: time("2026-10-02T15:00:00Z"),
                    revision: Version::new(revision).unwrap(),
                },
            )
        })
        .collect()
}

/// Reference resources for a USD multi-curve group on a SIFMA calendar.
#[derive(Clone)]
pub struct Rates {
    /// Each version of each stored record.
    pub references: BTreeMap<(MasterKey, Version), MasterDefinition>,
    pub observables: BTreeMap<MarketDataKey, ObservableDefinition>,
    pub values: BTreeMap<MarketDataKey, ResolvedObservation>,
}

/// The fits' shared numerical controls.
pub fn controls() -> Value {
    json!({"jacobian_step": 1e-6, "minimum_singular_ratio": 1e-10, "svd_iterations": 1000})
}

pub fn pin(id: &str) -> ReferencePin {
    ReferencePin {
        id: ReferenceDataId::new(id).unwrap(),
        version: Version::new(1).unwrap(),
    }
}

pub fn effective() -> EffectiveInterval {
    EffectiveInterval {
        from: time("2000-01-01T00:00:00Z"),
        until: None,
    }
}

pub fn calendar(id: &str, code: BondCalendar) -> MasterDefinition {
    MasterDefinition::Calendar(std::sync::Arc::new(CalendarDefinition {
        calendar_id: ReferenceDataId::new(id).unwrap(),
        rules: CalendarRules::Compiled {
            code,
            rule_version: ModelId::new(SUPPORTED_BOND_CALENDAR_RULES).unwrap(),
        },
        coverage_from: BusinessDate::parse("1900-01-01").unwrap(),
        coverage_until: BusinessDate::parse("2100-12-31").unwrap(),
        effective: effective(),
        provenance: provenance(),
    }))
}

pub fn leg(
    rate: LegRate,
    frequency: convex_core::types::Frequency,
    day_count: convex_core::daycounts::DayCountConvention,
) -> LegConvention {
    LegConvention {
        rate,
        frequency,
        day_count,
        business_day_convention: convex_core::calendars::BusinessDayConvention::ModifiedFollowing,
        calendar_id: ReferenceDataId::new("USNY").unwrap(),
        payment_lag_business_days: 0,
        end_of_month: false,
        stub: BondStub::ShortFirst,
        notional: LegNotional::Constant,
    }
}

pub fn floating(index: &str) -> LegRate {
    LegRate::Floating {
        rate_index: pin(index),
    }
}

/// What a group reads of `records`: any version pinned, and the last of each named by id.
pub fn group_references(
    records: BTreeMap<(MasterKey, Version), MasterDefinition>,
) -> GroupReferences {
    let by_id = records.iter().map(|((key, version), definition)| {
        let record = MasterRecord {
            schema_version: SchemaVersion::V2,
            version: *version,
            recorded_at: effective().from,
            definition: definition.clone(),
        };
        (key.clone(), Some(record))
    });
    GroupReferences {
        by_id: by_id.collect(),
        pinned: records,
    }
}

impl Rates {
    pub fn new() -> Self {
        use convex_core::daycounts::DayCountConvention::*;
        use convex_core::types::Frequency::*;
        let mut references = BTreeMap::new();
        let mut put = |key: MasterKey, definition: MasterDefinition| {
            references.insert((key, Version::new(1).unwrap()), definition);
        };
        put(
            MasterKey::Calendar(ReferenceDataId::new("USNY").unwrap()),
            calendar("USNY", BondCalendar::Sifma),
        );
        for (id, kind, conventions) in [
            (
                "USD.SOFR",
                RateIndexKind::Overnight,
                FloatingConventions::default(),
            ),
            (
                "USD.TERM3M",
                RateIndexKind::Term,
                FloatingConventions {
                    fixing_offset_business_days: Some(-2),
                    projection_day_count: Some(Act360),
                    ..FloatingConventions::default()
                },
            ),
            (
                "USD.TERM6M",
                RateIndexKind::Term,
                FloatingConventions {
                    fixing_offset_business_days: Some(-2),
                    projection_day_count: Some(Act360),
                    ..FloatingConventions::default()
                },
            ),
        ] {
            put(
                MasterKey::RateIndex(ReferenceDataId::new(id).unwrap()),
                MasterDefinition::RateIndex(Box::new(RateIndexDefinition {
                    rate_index_id: ReferenceDataId::new(id).unwrap(),
                    index_id: IndexId::new(id).unwrap(),
                    currency: convex_core::Currency::USD,
                    kind,
                    fixing_source: SourceId::new("official-fixings").unwrap(),
                    calendar_id: ReferenceDataId::new("USNY").unwrap(),
                    publication_lag_business_days: 1,
                    publication_utc_seconds: 0,
                    conventions,
                    effective: effective(),
                    provenance: provenance(),
                })),
            );
        }
        for (id, legs) in [
            (
                "USD-SOFR-OIS",
                vec![
                    leg(LegRate::Fixed, Annual, Act360),
                    leg(floating("USD.SOFR"), Annual, Act360),
                ],
            ),
            ("USD-3M-DEPOSIT", vec![leg(LegRate::Fixed, Zero, Act360)]),
            ("USD-6M-DEPOSIT", vec![leg(LegRate::Fixed, Zero, Act360)]),
            (
                "USD-3M-FRA",
                vec![leg(floating("USD.TERM3M"), Zero, Act360)],
            ),
            (
                "USD-3M-IRS",
                vec![
                    leg(LegRate::Fixed, SemiAnnual, Thirty360US),
                    leg(floating("USD.TERM3M"), Quarterly, Act360),
                ],
            ),
            (
                "USD-3M6M-BASIS",
                vec![
                    leg(floating("USD.TERM3M"), Quarterly, Act360),
                    leg(floating("USD.TERM6M"), SemiAnnual, Act360),
                ],
            ),
        ] {
            put(
                MasterKey::Convention(ReferenceDataId::new(id).unwrap()),
                MasterDefinition::Convention(Box::new(ConventionDefinition {
                    convention_id: ReferenceDataId::new(id).unwrap(),
                    settings: ConventionSettings::Rates(RatesConvention {
                        spot_lag_business_days: 2,
                        legs,
                    }),
                    effective: effective(),
                    provenance: provenance(),
                })),
            );
        }
        let mut rates = Self {
            references,
            observables: BTreeMap::new(),
            values: BTreeMap::new(),
        };
        use convex_core::ids::Tenor::*;
        let sofr = || ReferenceDataId::new("USD.SOFR").unwrap();
        let term3m = || ReferenceDataId::new("USD.TERM3M").unwrap();
        let term6m = || ReferenceDataId::new("USD.TERM6M").unwrap();
        let spot = |tenor| Some(ObservableSchedule::Spot { tenor });
        for (kind, schedule, convention, unit, value) in [
            (
                ObservableKind::Ois {
                    rate_index_id: sofr(),
                },
                spot(Years(1)),
                "USD-SOFR-OIS",
                PortsUnit::DecimalRate,
                "0.034",
            ),
            (
                ObservableKind::Ois {
                    rate_index_id: sofr(),
                },
                spot(Years(2)),
                "USD-SOFR-OIS",
                PortsUnit::DecimalRate,
                "0.0345",
            ),
            (
                ObservableKind::Ois {
                    rate_index_id: sofr(),
                },
                spot(Years(5)),
                "USD-SOFR-OIS",
                PortsUnit::DecimalRate,
                "0.0355",
            ),
            (
                ObservableKind::Deposit {
                    rate_index_id: term3m(),
                },
                spot(Months(3)),
                "USD-3M-DEPOSIT",
                PortsUnit::PercentRate,
                "3.6",
            ),
            (
                ObservableKind::Fra {
                    rate_index_id: term3m(),
                },
                Some(ObservableSchedule::ForwardStart {
                    start: Months(3),
                    tenor: Months(3),
                }),
                "USD-3M-FRA",
                PortsUnit::DecimalRate,
                "0.0365",
            ),
            (
                ObservableKind::Swap {
                    rate_index_id: term3m(),
                },
                spot(Years(2)),
                "USD-3M-IRS",
                PortsUnit::DecimalRate,
                "0.037",
            ),
            (
                ObservableKind::Swap {
                    rate_index_id: term3m(),
                },
                spot(Years(5)),
                "USD-3M-IRS",
                PortsUnit::DecimalRate,
                "0.038",
            ),
            (
                ObservableKind::Deposit {
                    rate_index_id: term6m(),
                },
                spot(Months(6)),
                "USD-6M-DEPOSIT",
                PortsUnit::DecimalRate,
                "0.0375",
            ),
            (
                ObservableKind::TenorBasis {
                    rate_index_id: term3m(),
                    basis_rate_index_id: term6m(),
                },
                spot(Years(2)),
                "USD-3M6M-BASIS",
                PortsUnit::SpreadBasisPoints,
                "10",
            ),
            (
                ObservableKind::TenorBasis {
                    rate_index_id: term3m(),
                    basis_rate_index_id: term6m(),
                },
                spot(Years(5)),
                "USD-3M6M-BASIS",
                PortsUnit::SpreadBasisPoints,
                "12",
            ),
        ] {
            rates.quote(kind, schedule, Some(convention), unit, value);
        }
        rates
    }

    /// What a group reads of these: [`group_references`].
    pub fn group_references(&self) -> GroupReferences {
        group_references(self.references.clone())
    }

    /// Define an observable and its day's mid, and return its key. An explicit-dated key
    /// is in force until its end date.
    pub fn quote(
        &mut self,
        kind: ObservableKind,
        schedule: Option<ObservableSchedule>,
        convention: Option<&str>,
        unit: PortsUnit,
        value: &str,
    ) -> MarketDataKey {
        let until = match &schedule {
            Some(ObservableSchedule::Explicit { end, .. }) => {
                Some(time(&format!("{}T00:00:00Z", String::from(*end))))
            }
            _ => None,
        };
        self.define(
            ObservableDefinition {
                market_data_key: MarketDataKey::new("pending").unwrap(),
                kind,
                schedule,
                convention: convention.map(pin),
                qualifier: None,
                unit,
                sides: SuppliedSides::Mid,
                effective: EffectiveInterval {
                    until,
                    ..effective()
                },
                provenance: provenance(),
            },
            value,
        )
    }

    /// Define `observable` under the key it renders, with its day's mid, and return the key.
    fn define(&mut self, mut observable: ObservableDefinition, value: &str) -> MarketDataKey {
        let key = MarketDataKey::new(observable.canonical_key().unwrap()).unwrap();
        observable.market_data_key = key.clone();
        observable.validate().unwrap();
        self.values.insert(
            key.clone(),
            ResolvedObservation {
                source: SourceId::new("rates-feed").unwrap(),
                unit: observable.unit,
                bid: None,
                ask: None,
                mid: Some(ExactDecimal::parse(value).unwrap()),
                quality: DataQuality::Valid,
                source_time: time("2026-10-07T12:00:00Z"),
                revision: Version::new(1).unwrap(),
            },
        );
        self.observables.insert(key.clone(), observable);
        key
    }

    /// Define a SOFR future: its contract, the day's price and convexity, and the node that
    /// reads them.
    pub fn sofr_future(&mut self, future: &SofrFuture<'_>) -> NodeDefinition {
        let id = InstrumentId::new(future.id()).unwrap();
        let definition = serde_json::from_value(future.definition()).unwrap();
        self.references.insert(
            (MasterKey::Futures(id.clone()), Version::FIRST),
            MasterDefinition::Futures(Box::new(definition)),
        );
        let rate_index_id = ReferenceDataId::new("USD.SOFR").unwrap();
        let start = BusinessDate::parse(future.start).unwrap().date();
        let mut define = |kind, unit, value| {
            let observable = ObservableDefinition {
                market_data_key: MarketDataKey::new("pending").unwrap(),
                kind,
                schedule: Some(ObservableSchedule::Imm {
                    contract: YearMonth::new(start.year(), start.month()),
                }),
                convention: None,
                // A key names an index and a month, which SR1 shares with SR3.
                qualifier: (future.product != "SR3")
                    .then(|| ReferenceDataId::new(future.product).unwrap()),
                unit,
                sides: SuppliedSides::Mid,
                effective: effective(),
                provenance: provenance(),
            };
            self.define(observable, value)
        };
        let price = define(
            ObservableKind::OisFuture {
                rate_index_id: rate_index_id.clone(),
                futures_id: id.clone(),
            },
            PortsUnit::FuturePrice100MinusRate,
            future.price,
        );
        let convexity = define(
            ObservableKind::FuturesConvexity {
                rate_index_id,
                futures_id: id,
            },
            PortsUnit::DecimalRate,
            future.convexity,
        );
        NodeDefinition {
            convexity: Some(NodeConvexity::Observed {
                market_data_key: convexity,
            }),
            ..calibrated_node(price.as_str(), &future.label())
        }
    }

    /// Change one stored rates convention.
    pub fn change(&mut self, id: &str, change: impl FnOnce(&mut RatesConvention)) {
        let key = MasterKey::Convention(ReferenceDataId::new(id).unwrap());
        let first = Version::new(1).unwrap();
        let Some(MasterDefinition::Convention(convention)) = self.references.get_mut(&(key, first))
        else {
            panic!("no convention {id}");
        };
        let ConventionSettings::Rates(settings) = &mut convention.settings else {
            panic!("{id} is a bond convention");
        };
        change(settings);
    }

    /// Store convention `id`'s settings again as convention `copy_id`.
    pub fn copy_convention(&mut self, id: &str, copy_id: &str) {
        let first = Version::new(1).unwrap();
        let key = MasterKey::Convention(ReferenceDataId::new(id).unwrap());
        let Some(MasterDefinition::Convention(convention)) = self.references.get(&(key, first))
        else {
            panic!("no convention {id}");
        };
        let mut copy = convention.clone();
        copy.convention_id = ReferenceDataId::new(copy_id).unwrap();
        self.references.insert(
            (MasterKey::Convention(copy.convention_id.clone()), first),
            MasterDefinition::Convention(copy),
        );
    }

    /// Publish the 3M and 6M term rates on the day they are observed, at `utc_seconds` after
    /// midnight UTC.
    pub fn publish_term_rates_same_day(&mut self, utc_seconds: u32) {
        for definition in self.references.values_mut() {
            if let MasterDefinition::RateIndex(index) = definition {
                if index.kind == RateIndexKind::Term {
                    index.publication_lag_business_days = 0;
                    index.publication_utc_seconds = utc_seconds;
                }
            }
        }
    }

    /// Rate index `id`, version 1, to change.
    pub fn rate_index_mut(&mut self, id: &str) -> &mut RateIndexDefinition {
        let key = MasterKey::RateIndex(ReferenceDataId::new(id).unwrap());
        let Some(MasterDefinition::RateIndex(index)) =
            self.references.get_mut(&(key, Version::FIRST))
        else {
            panic!("no rate index {id}");
        };
        index
    }

    /// A second version of rate index `id`: the first with `change` made to it.
    pub fn second_rate_index(
        &mut self,
        id: &str,
        change: impl FnOnce(&mut RateIndexDefinition),
    ) -> MasterChange {
        let mut index = self.rate_index_mut(id).clone();
        change(&mut index);
        second_version(MasterDefinition::RateIndex(Box::new(index)))
    }

    /// Store [`Self::second_rate_index`].
    pub fn revise_rate_index(&mut self, id: &str, change: fn(&mut RateIndexDefinition)) {
        let second = self.second_rate_index(id, change).definition;
        self.references
            .insert((second.key(), Version::new(2).unwrap()), second);
    }

    /// Calendar `id`, version 1, to change.
    pub fn calendar_mut(&mut self, id: &str) -> &mut CalendarDefinition {
        let key = MasterKey::Calendar(ReferenceDataId::new(id).unwrap());
        let Some(MasterDefinition::Calendar(calendar)) =
            self.references.get_mut(&(key, Version::FIRST))
        else {
            panic!("no calendar {id}");
        };
        std::sync::Arc::make_mut(calendar)
    }
}

/// A listed SOFR future, with the price and convexity a curve reads of it.
#[derive(Clone, Copy)]
pub struct SofrFuture<'a> {
    /// `SR3`, which compounds, or `SR1`, which averages.
    pub product: &'a str,
    pub start: &'a str,
    pub end: &'a str,
    pub price: &'a str,
    pub convexity: &'a str,
}

impl SofrFuture<'_> {
    /// Its node's label: its product and the month its window starts in.
    pub fn label(&self) -> String {
        format!("{}-{}", self.product, &self.start[..7])
    }

    /// Its contract's ID.
    pub fn id(&self) -> String {
        format!("CME-{}", self.label())
    }

    /// Its contract's stored definition.
    pub fn definition(&self) -> Value {
        let Self { start, end, .. } = self;
        let id = self.id();
        let first = BusinessDate::parse(start).unwrap().date();
        let last_trade = BusinessDate::parse(end).unwrap().date().add_days(-1);
        let (averaging, currency_per_point) = match self.product {
            "SR3" => ("compounded", "2500"),
            _ => ("arithmetic", "4167"),
        };
        let provenance = provenance();
        json!({
            "contract": {
                "instrument_id": id,
                "stamp": {
                    "id": id, "version": 1, "source": provenance.source,
                    "source_at": "2026-01-02T00:00:00Z", "available_at": "2026-01-02T00:00:00Z",
                    "valid_until": "2040-01-01T00:00:00Z", "quality": "synthetic",
                    "evidence": provenance.evidence_reference,
                },
                "exchange": "CME", "product_code": self.product, "contract_code": id,
                "contract_month": {"year": first.year(), "month": first.month()},
                "currency": "USD", "listed_from": "2026-01-02",
                "last_trade": last_trade.to_string(), "expiry": end,
                "currency_per_price_point": currency_per_point,
                "ticks": [{"from": "2026-01-02", "until": null, "increment": "0.0025"}],
                "daily_settlement": {
                    "calendar": pin("USNY"), "time_zone": "America/Chicago",
                    "cash_decimal_places": 2,
                },
                "settlement": {
                    "kind": "rate", "final_settlement": end,
                    "accrual": {
                        "kind": "overnight", "index": "USD.SOFR", "start": start, "end": end,
                        "calendar": pin("USNY"), "averaging": averaging, "day_count": "Act360",
                    },
                    "convexity": {"kind": "not_admitted"},
                },
            },
            "effective": effective(),
            "provenance": provenance,
        })
    }
}

/// An instrument a SOFR curve is fitted to, as a reference script states it.
#[derive(serde::Deserialize)]
#[serde(untagged)]
pub enum SofrInstrument {
    Future {
        /// `SR3` or `SR1`.
        #[serde(rename = "contract")]
        product: String,
        start: String,
        end: String,
        price: String,
        convexity: String,
    },
    Swap {
        /// From spot.
        #[serde(rename = "swap")]
        tenor: String,
        rate: String,
    },
}

impl SofrInstrument {
    /// Its node, held closely enough to compare with a script's zero rate, with the
    /// instrument defined and quoted in `rates`.
    pub fn node(&self, rates: &mut Rates) -> NodeDefinition {
        let (mut node, tolerance) = match self {
            Self::Future {
                product,
                start,
                end,
                price,
                convexity,
            } => {
                let future = SofrFuture {
                    product,
                    start,
                    end,
                    price,
                    convexity,
                };
                (rates.sofr_future(&future), "0.0000000001")
            }
            Self::Swap { tenor, rate } => (ois(rates, tenor, rate), "0.000000000001"),
        };
        node.tolerance = Some(ExactDecimal::parse(tolerance).unwrap());
        node
    }
}

/// The node of the SOFR swap of `tenor` from spot, quoted at `rate`.
pub fn ois(rates: &mut Rates, tenor: &str, rate: &str) -> NodeDefinition {
    let kind = ObservableKind::Ois {
        rate_index_id: ReferenceDataId::new("USD.SOFR").unwrap(),
    };
    let schedule = ObservableSchedule::Spot {
        tenor: convex_core::ids::Tenor::parse(tenor).unwrap(),
    };
    let key = rates.quote(
        kind,
        Some(schedule),
        Some("USD-SOFR-OIS"),
        PortsUnit::DecimalRate,
        rate,
    );
    calibrated_node(key.as_str(), tenor)
}

pub fn calibrated_node(key: &str, label: &str) -> NodeDefinition {
    NodeDefinition {
        label: ReferenceDataId::new(label).unwrap(),
        market_data_key: MarketDataKey::new(key).unwrap(),
        side: ObservationSide::Mid,
        date_rule: NodeDateRule::EndDate,
        clash: None,
        convexity: None,
        declared_spread: None,
        tolerance: Some(ExactDecimal::parse("0.0000001").unwrap()),
        required: true,
    }
}

pub fn rate_fit() -> Value {
    let resets: Vec<Value> = [("USD.TERM3M", 3), ("USD.TERM6M", 6)]
        .into_iter()
        .map(|(index, months)| {
            json!({"rate_index_id": index, "tenor_months": months,
                "rate_period": "ResetInterval", "reset_adjustment": "ModifiedFollowing",
                "fixing_adjustment": "Unadjusted", "index_end_of_month": false,
                "index_end_adjustment": "Unadjusted"})
        })
        .collect();
    json!({"family": "rates",
        "bootstrap": {"lower_zero": -0.08, "upper_zero": 0.15, "max_iterations": 100},
        "overlap_policy": "Reject",
        "swaps": {"notional": "1000000", "side": "PayFixed", "rounding": "Unrounded",
            "negative_coupons": "Allow",
            "collateral_agreement": {"id": "CSA-USD", "version": 1},
            "term_resets": resets},
        "history": {"unpublished": "Forecast", "final_only": true, "on_payment": "Include"},
        "controls": controls()})
}

pub fn rate_curve(
    id: &str,
    role: Value,
    form: CurveForm,
    fit: Option<Value>,
    nodes: Vec<NodeDefinition>,
    depends_on: &[&str],
) -> CurveDefinition {
    let mut construction = json!({"role": role, "time_basis": "Act365Fixed",
        "representation": {"ZeroRates": {"compounding": "Continuous"}},
        "interpolation": "Linear", "extrapolation": "Flat",
        "calibration": if fit.is_some() { "Piecewise" } else { "Direct" }});
    if let Some(fit) = fit {
        construction["fit"] = fit;
        construction["fra_settlement"] = json!("AtStart");
    }
    CurveDefinition {
        curve_id: CurveId::new(id).unwrap(),
        currency: convex_core::Currency::USD,
        construction,
        form,
        origin: None,
        nodes,
        depends_on: depends_on
            .iter()
            .map(|id| CurveId::new(*id).unwrap())
            .collect(),
        effective: effective(),
        provenance: provenance(),
    }
}

pub fn usd_group() -> Vec<CurveDefinition> {
    vec![
        rate_curve(
            "D.OIS",
            json!({"kind": "Discount", "collateral_currency": "USD"}),
            CurveForm::Calibrated,
            Some(rate_fit()),
            vec![
                calibrated_node("ois:USD.SOFR:1Y", "1Y"),
                calibrated_node("ois:USD.SOFR:2Y", "2Y"),
                calibrated_node("ois:USD.SOFR:5Y", "5Y"),
            ],
            &[],
        ),
        rate_curve(
            "P.SOFR",
            json!({"kind": "Projection", "index_id": "USD.SOFR"}),
            CurveForm::OvernightProjection {
                discount: CurveId::new("D.OIS").unwrap(),
            },
            None,
            vec![],
            &["D.OIS"],
        ),
        rate_curve(
            "P.3M",
            json!({"kind": "Projection", "index_id": "USD.TERM3M"}),
            CurveForm::Calibrated,
            Some(rate_fit()),
            vec![
                calibrated_node("deposit:USD.TERM3M:3M", "3M"),
                calibrated_node("fra:USD.TERM3M:3M3M", "3Mx6M"),
                calibrated_node("swap:USD.TERM3M:2Y", "2Y"),
                calibrated_node("swap:USD.TERM3M:5Y", "5Y"),
            ],
            &["D.OIS"],
        ),
        rate_curve(
            "P.6M",
            json!({"kind": "Projection", "index_id": "USD.TERM6M"}),
            CurveForm::Calibrated,
            Some(rate_fit()),
            vec![
                calibrated_node("deposit:USD.TERM6M:6M", "6M"),
                calibrated_node("tenor_basis:USD.TERM3M/USD.TERM6M:2Y", "2Y"),
                calibrated_node("tenor_basis:USD.TERM3M/USD.TERM6M:5Y", "5Y"),
            ],
            &["D.OIS", "P.3M"],
        ),
    ]
}

/// A one-group request over the multi-curve resources.
pub fn build_group(
    rates: &Rates,
    definitions: Vec<CurveDefinition>,
) -> Result<CurveInstances, CurveInstanceError> {
    build_group_on(rates, definitions, "2026-10-07")
}

/// [`build_group`] with its curves starting on `reference_date`, built at noon UTC that day
/// from values observed no later.
pub fn build_group_on(
    rates: &Rates,
    definitions: Vec<CurveDefinition>,
    reference_date: &str,
) -> Result<CurveInstances, CurveInstanceError> {
    let noon = format!("{reference_date}T12:00:00Z");
    build_group_at(rates, definitions, &noon, &[]).map(|built| built.instances)
}

/// [`build_group`] at the instant `at`, on its date, from values observed no later and the
/// fixings `held`.
pub fn build_group_at(
    rates: &Rates,
    definitions: Vec<CurveDefinition>,
    at: &str,
    held: &[PublishedFixing],
) -> Result<CurveBuild, CurveInstanceError> {
    let build = GroupBuild {
        group_id: None,
        label: "1",
        at,
        held,
    };
    build.on(rates, definitions, &CurveInstances::default())
}

/// How one group is built: under which ID, if any, labelling its curves how, at which
/// instant, and with which fixings held.
#[derive(Clone, Copy)]
pub struct GroupBuild<'a> {
    pub group_id: Option<&'a str>,
    pub label: &'a str,
    pub at: &'a str,
    pub held: &'a [PublishedFixing],
}

impl GroupBuild<'_> {
    /// Build `definitions` on the curves of `upstream`, which other groups built.
    pub fn on(
        self,
        rates: &Rates,
        definitions: Vec<CurveDefinition>,
        upstream: &CurveInstances,
    ) -> Result<CurveBuild, CurveInstanceError> {
        let group = self.group_id.map(|id| CurveGroupDefinition {
            group_id: ReferenceDataId::new(id).unwrap(),
            curves: definitions
                .iter()
                .map(|definition| definition.curve_id.clone())
                .collect(),
            depends_on: vec![],
            rebuild: Default::default(),
            effective: effective(),
            provenance: provenance(),
        });
        let definitions: Vec<DefinitionVersion> = definitions
            .into_iter()
            .map(|definition| DefinitionVersion {
                version: Version::new(1).unwrap(),
                definition,
            })
            .collect();
        let at = time(self.at);
        let mut values = rates.values.clone();
        for observation in values.values_mut() {
            observation.source_time = observation.source_time.min(at);
        }
        let observations = ResolvedObservations {
            origin: ObservationOrigin::Supplied,
            values,
        };
        let stamp = InstanceStamp {
            recorded_at: at,
            ..stamp(self.label)
        };
        let captured = CapturedCurves::rebuild(&upstream.recipes, &upstream.calibrations, at, at)
            .unwrap_or_else(|error| panic!("the upstream curves replay: {error:?}"));
        let built = prepare_curve_instances(InstanceRequest {
            group: group.as_ref().map(|group| (group, Version::FIRST)),
            definitions: &definitions,
            observables: &rates.observables,
            observations: &observations,
            overrides: &BTreeMap::new(),
            references: &rates.group_references(),
            upstream: &captured,
            reference_date: Date::from(at.datetime().date_naive()),
            as_of: at,
            stamp: &stamp,
        })?
        .build(self.held)?;
        // Whatever builds, a snapshot rebuilds.
        let linked = joined(&[upstream, &built.instances]);
        rebuild_captured_curves(&linked.recipes, &linked.calibrations, at, at)
            .unwrap_or_else(|error| panic!("a build replays: {error:?}"));
        Ok(built)
    }
}

/// The curves of several builds together.
pub fn joined(builds: &[&CurveInstances]) -> CurveInstances {
    CurveInstances {
        recipes: builds.iter().flat_map(|b| b.recipes.clone()).collect(),
        calibrations: builds.iter().flat_map(|b| b.calibrations.clone()).collect(),
    }
}

/// The first revision of `index_id`'s fixing observed on `date`, at `rate`, published and
/// recorded at `published_at`.
pub fn fixing(index_id: &str, date: &str, rate: &str, published_at: &str) -> PublishedFixing {
    PublishedFixing {
        schema_version: 1,
        key: FixingKey {
            index_id: IndexId::new(index_id).unwrap(),
            observation_date: BusinessDate::parse(date).unwrap(),
            source: SourceId::new("official-fixings").unwrap(),
        },
        version: Version::FIRST,
        rate: DecimalRate::new(ExactDecimal::parse(rate).unwrap()),
        published_at: time(published_at),
        recorded_at: time(published_at),
        is_preliminary: false,
        entitled: true,
        evidence_reference: "fixture".into(),
    }
}

/// `definitions`, each fit under `policy` for a rate whose fixing is not held.
pub fn with_unpublished_policy(
    mut definitions: Vec<CurveDefinition>,
    policy: &str,
) -> Vec<CurveDefinition> {
    for definition in &mut definitions {
        if let Some(fit) = definition.construction.get_mut("fit") {
            fit["history"]["unpublished"] = policy.into();
        }
    }
    definitions
}

/// `definition` as its record's second version.
pub fn second_version(definition: MasterDefinition) -> MasterChange {
    MasterChange {
        expected_version: Some(Version::FIRST),
        definition,
    }
}

/// Commit `changes` at `at`, under idempotency key `key`.
pub async fn commit_masters(
    reference: &dyn ReferenceRepository,
    key: &str,
    changes: Vec<MasterChange>,
    at: &str,
) -> ReferenceCommit {
    let command = ReferenceCommand {
        idempotency_key: RequestId::new(key).unwrap(),
        changes: Vec::new(),
        master_changes: changes,
    };
    reference.commit(&command, time(at)).await.unwrap()
}

/// A curve group's ID, its curves and the groups it depends on.
pub type GroupOfCurves = (&'static str, Vec<CurveDefinition>, &'static [&'static str]);

/// [`linked_first_versions`] of `definitions` as the one group `USD`.
pub fn first_versions(rates: &Rates, definitions: Vec<CurveDefinition>) -> Vec<MasterChange> {
    linked_first_versions(rates, vec![("USD", definitions, &[])])
}

/// The `kind` of record `definition` holds, in force as every fixture is.
fn defined(kind: &str, mut definition: Value) -> MasterDefinition {
    definition["effective"] = json!(effective());
    definition["provenance"] = json!(provenance());
    serde_json::from_value(json!({"kind": kind, "definition": definition})).unwrap()
}

/// Curve group `group_id` of `curves` on the groups `depends_on`.
pub fn curve_group(group_id: &str, curves: &[&str], depends_on: &[&str]) -> MasterDefinition {
    let group = json!({"group_id": group_id, "curves": curves, "depends_on": depends_on,
        "rebuild": {"kind": "immediate"}});
    defined("curve_group", group)
}

/// Live set `DESK` reading the groups `group_ids` from `rates-feed`.
pub fn desk_set(group_ids: &[&str]) -> MasterDefinition {
    let fallback = json!({"sources": ["rates-feed"], "when_exhausted": "leave_missing"});
    let selected = (group_ids.iter())
        .map(|id| json!({"curve_group_id": id, "fallback": fallback}))
        .collect::<Vec<_>>();
    let set = json!({"set_id": "DESK", "purpose": "live", "cutoff_utc_seconds": 0,
        "observations": selected});
    defined("market_data_set", set)
}

/// Each of `rates`' resources and observables, `groups` with their curves, and Live set
/// `DESK` reading them from `rates-feed`, as first versions.
pub fn linked_first_versions(rates: &Rates, groups: Vec<GroupOfCurves>) -> Vec<MasterChange> {
    let mut definitions = Vec::new();
    let mut group_records = Vec::new();
    let mut group_ids = Vec::new();
    for (group_id, curves, depends_on) in groups {
        let curve_ids: Vec<_> = curves.iter().map(|d| d.curve_id.as_str()).collect();
        group_records.push(curve_group(group_id, &curve_ids, depends_on));
        group_ids.push(group_id);
        definitions.extend(curves);
    }
    let observables = rates.observables.values().cloned().map(Box::new);
    let definitions = definitions.into_iter().map(Box::new);
    (rates.references.values().cloned())
        .chain(observables.map(MasterDefinition::Observable))
        .chain(definitions.map(MasterDefinition::CurveDefinition))
        .chain(group_records)
        .chain([desk_set(&group_ids)])
        .map(|definition| MasterChange {
            expected_version: None,
            definition,
        })
        .collect()
}

/// The desk's override of `target`, from the morning of 7 October 2026 until `until`.
pub fn in_force(
    target: OverrideTarget,
    value: &str,
    unit: PortsUnit,
) -> (OverrideTarget, OverrideVersion) {
    let definition = MarketOverride {
        set_id: ReferenceDataId::new("DESK").unwrap(),
        target: target.clone(),
        value: QuoteValue {
            value: value.parse().unwrap(),
            unit,
        },
        reason: OverrideReason::SourceError,
        note: None,
        proposed_by: "trader-a".into(),
        approved_by: "trader-b".into(),
        proposal_version: Some(Version::new(1).unwrap()),
        effective: EffectiveInterval {
            from: time("2026-10-07T09:00:00Z"),
            until: Some(time("2026-10-07T21:00:00Z")),
        },
        provenance: provenance(),
    };
    definition.validate().unwrap();
    let version = Version::new(4).unwrap();
    (
        target,
        OverrideVersion {
            version,
            definition,
        },
    )
}

/// Group `USD` of `definitions`, built from a set frozen at `frozen_at` on `rates` as at
/// `as_of`, with `overrides` in force, reading what it observes from `fixings`.
pub async fn build_frozen(
    rates: &Rates,
    definitions: Vec<CurveDefinition>,
    (as_of, frozen_at): (&str, &str),
    overrides: Vec<OverrideVersion>,
    fixings: Option<&dyn FixingRepository>,
) -> Result<CurveBuild, SetCurvesError> {
    let reference = convex_ext_file::MemoryReferenceRepository::default();
    let changes = first_versions(rates, definitions);
    commit_masters(&reference, "usd", changes, "2026-10-01T00:00:00Z").await;
    let (set, mut image) = frozen_desk_set(rates, as_of, frozen_at);
    image.overrides = overrides;
    let group_id = ReferenceDataId::new("USD").unwrap();
    let curves = SetCurves::read(&reference, &set, Version::FIRST, image, &group_id).await?;
    curves.build(fixings).await
}

/// Set `DESK` frozen at `frozen_at` with `rates`' values as at `as_of`, and those values.
pub fn frozen_desk_set(
    rates: &Rates,
    as_of: &str,
    frozen_at: &str,
) -> (DatedMarketDataSet, MarketDataSetImage) {
    let set = DatedMarketDataSet {
        set_id: ReferenceDataId::new("DESK").unwrap(),
        business_date: BusinessDate::parse(&as_of[..10]).unwrap(),
        image_id: serde_json::from_value(json!("0".repeat(64))).unwrap(),
        copied_from: None,
        frozen_by: None,
        frozen_at: time(frozen_at),
        signed_off_by: None,
        corrects: None,
        effective: serde_json::from_value(json!({"from": as_of, "until": null})).unwrap(),
        provenance: provenance(),
    };
    let image = MarketDataSetImage {
        levels: BTreeMap::new(),
        observations: rates.values.clone(),
        missing: BTreeSet::new(),
        groups_not_in_force: BTreeSet::new(),
        overrides: Vec::new(),
    };
    (set, image)
}

/// The 3M projection as a native curve of its deposit and its FRA.
pub fn money_market_curve() -> CurveDefinition {
    let mut curve = usd_group().remove(2);
    curve.form = CurveForm::MoneyMarket;
    curve.depends_on.clear();
    curve.nodes.truncate(2);
    curve.construction.as_object_mut().unwrap().remove("fit");
    curve.construction["representation"] = "DiscountFactors".into();
    curve.construction["interpolation"] = "LogLinear".into();
    curve.construction["extrapolation"] = "None".into();
    curve
}

/// €STR's index, its TARGET calendar and OIS convention, and its OIS quotes at 2% at
/// `years`.
pub fn with_estr(rates: &mut Rates, years: &[u32]) {
    use convex_core::daycounts::DayCountConvention::Act360;
    use convex_core::types::Frequency::Annual;
    let mut put = |key: MasterKey, definition: MasterDefinition| {
        rates
            .references
            .insert((key, Version::new(1).unwrap()), definition);
    };
    put(
        MasterKey::Calendar(ReferenceDataId::new("TARGET").unwrap()),
        calendar("TARGET", BondCalendar::Target2),
    );
    put(
        MasterKey::RateIndex(ReferenceDataId::new("EUR.ESTR").unwrap()),
        MasterDefinition::RateIndex(Box::new(RateIndexDefinition {
            rate_index_id: ReferenceDataId::new("EUR.ESTR").unwrap(),
            index_id: IndexId::new("EUR.ESTR").unwrap(),
            currency: convex_core::Currency::EUR,
            kind: RateIndexKind::Overnight,
            fixing_source: SourceId::new("official-fixings").unwrap(),
            calendar_id: ReferenceDataId::new("TARGET").unwrap(),
            publication_lag_business_days: 1,
            publication_utc_seconds: 7 * 3_600,
            conventions: FloatingConventions::default(),
            effective: effective(),
            provenance: provenance(),
        })),
    );
    let on_target = |mut leg: LegConvention| {
        leg.calendar_id = ReferenceDataId::new("TARGET").unwrap();
        leg
    };
    put(
        MasterKey::Convention(ReferenceDataId::new("EUR-ESTR-OIS").unwrap()),
        MasterDefinition::Convention(Box::new(ConventionDefinition {
            convention_id: ReferenceDataId::new("EUR-ESTR-OIS").unwrap(),
            settings: ConventionSettings::Rates(RatesConvention {
                spot_lag_business_days: 2,
                legs: vec![
                    on_target(leg(LegRate::Fixed, Annual, Act360)),
                    on_target(leg(floating("EUR.ESTR"), Annual, Act360)),
                ],
            }),
            effective: effective(),
            provenance: provenance(),
        })),
    );
    for &year in years {
        rates.quote(
            ObservableKind::Ois {
                rate_index_id: ReferenceDataId::new("EUR.ESTR").unwrap(),
            },
            Some(ObservableSchedule::Spot {
                tenor: convex_core::ids::Tenor::Years(year),
            }),
            Some("EUR-ESTR-OIS"),
            PortsUnit::DecimalRate,
            "0.02",
        );
    }
}

/// A SOFR discount curve and its projection, and a €STR discount curve and its
/// projection, each fitted to OIS at `years`.
pub fn sofr_and_estr_group(years: &[u32]) -> Vec<CurveDefinition> {
    let mut group = usd_group();
    group.truncate(2);
    group[0].nodes = years
        .iter()
        .map(|y| calibrated_node(&format!("ois:USD.SOFR:{y}Y"), &format!("{y}Y")))
        .collect();
    let mut discount = rate_curve(
        "D.ESTR",
        json!({"kind": "Discount", "collateral_currency": "EUR"}),
        CurveForm::Calibrated,
        Some(rate_fit()),
        years
            .iter()
            .map(|y| calibrated_node(&format!("ois:EUR.ESTR:{y}Y"), &format!("{y}Y")))
            .collect(),
        &[],
    );
    discount.currency = convex_core::Currency::EUR;
    let mut projection = rate_curve(
        "P.ESTR",
        json!({"kind": "Projection", "index_id": "EUR.ESTR"}),
        CurveForm::OvernightProjection {
            discount: CurveId::new("D.ESTR").unwrap(),
        },
        None,
        vec![],
        &["D.ESTR"],
    );
    projection.currency = convex_core::Currency::EUR;
    group.extend([discount, projection]);
    group
}

/// The EURUSD resources and quotes, beside SOFR's and €STR's (at 1, 2 and 5 years):
/// - an FX convention on TARGET and USNY, in points per 10,000, and a spot of 1.10;
/// - FX forwards at 6M and 1Y of 70 and 140 points;
/// - a €STR/SOFR basis swap convention, quarterly ACT/360 on USNY with a two-day payment
///   lag, paying €STR plus the spread against SOFR, whose notional resets to the FX
///   forward, and its spreads at 2Y and 5Y of -10 and -12 basis points.
pub fn with_eurusd(rates: &mut Rates) {
    use convex_core::daycounts::DayCountConvention::Act360;
    use convex_core::ids::{CurrencyPair, Tenor};
    use convex_core::types::Frequency::Quarterly;
    with_estr(rates, &[1, 2, 5]);
    let resetting = |mut leg: LegConvention| {
        leg.notional = LegNotional::ResetsToFxForward;
        leg
    };
    let lagged = |mut leg: LegConvention| {
        leg.payment_lag_business_days = 2;
        leg
    };
    for (id, settings) in [
        (
            "EURUSD-FX",
            ConventionSettings::Fx(FxConvention {
                pair: CurrencyPair::eurusd(),
                spot_lag_business_days: 2,
                base_calendar_id: ReferenceDataId::new("TARGET").unwrap(),
                quote_calendar_id: ReferenceDataId::new("USNY").unwrap(),
                points_scale: 10_000,
            }),
        ),
        (
            "EURUSD-XCCY",
            ConventionSettings::Rates(RatesConvention {
                spot_lag_business_days: 2,
                legs: vec![
                    lagged(leg(floating("EUR.ESTR"), Quarterly, Act360)),
                    lagged(resetting(leg(floating("USD.SOFR"), Quarterly, Act360))),
                ],
            }),
        ),
    ] {
        rates.references.insert(
            (
                MasterKey::Convention(ReferenceDataId::new(id).unwrap()),
                Version::new(1).unwrap(),
            ),
            MasterDefinition::Convention(Box::new(ConventionDefinition {
                convention_id: ReferenceDataId::new(id).unwrap(),
                settings,
                effective: effective(),
                provenance: provenance(),
            })),
        );
    }
    let pair = CurrencyPair::eurusd;
    let spot = |tenor| Some(ObservableSchedule::Spot { tenor });
    rates.quote(
        ObservableKind::FxSpot { pair: pair() },
        None,
        Some("EURUSD-FX"),
        PortsUnit::ExchangeRate,
        "1.10",
    );
    for (tenor, points) in [(Tenor::Months(6), "70"), (Tenor::Years(1), "140")] {
        rates.quote(
            ObservableKind::FxSwapPoints { pair: pair() },
            spot(tenor),
            Some("EURUSD-FX"),
            PortsUnit::ForwardPoints,
            points,
        );
    }
    for (years, spread) in [(2, "-10"), (5, "-12")] {
        rates.quote(
            ObservableKind::CrossCurrencyBasis {
                pair: pair(),
                rate_index_id: ReferenceDataId::new("EUR.ESTR").unwrap(),
            },
            spot(Tenor::Years(years)),
            Some("EURUSD-XCCY"),
            PortsUnit::SpreadBasisPoints,
            spread,
        );
    }
}

/// The FX spot node: it sits at its settlement, with no tolerance.
pub fn spot_node(key: &str) -> NodeDefinition {
    NodeDefinition {
        tolerance: None,
        ..calibrated_node(key, "SPOT")
    }
}

/// `D.EURUSD`, the EUR discount curve under USD collateral, fitted to [`with_eurusd`]'s
/// spot, forwards and basis swaps. It reads the USD OIS discount curve and both overnight
/// projections.
pub fn eur_under_usd() -> CurveDefinition {
    let mut curve = rate_curve(
        "D.EURUSD",
        json!({"kind": "Discount", "collateral_currency": "USD"}),
        CurveForm::Calibrated,
        Some(rate_fit()),
        vec![
            spot_node("fx_spot:EURUSD"),
            calibrated_node("fx_points:EURUSD:6M", "6M"),
            calibrated_node("fx_points:EURUSD:1Y", "1Y"),
            calibrated_node("xccy_basis:EURUSD/EUR.ESTR:2Y", "2Y"),
            calibrated_node("xccy_basis:EURUSD/EUR.ESTR:5Y", "5Y"),
        ],
        &["D.OIS", "P.SOFR", "P.ESTR"],
    );
    curve.currency = convex_core::Currency::EUR;
    curve
}

/// The USD and €STR OIS curves with their projections, at 1, 2 and 5 years, and
/// [`eur_under_usd`].
pub fn eurusd_group() -> Vec<CurveDefinition> {
    let mut group = sofr_and_estr_group(&[1, 2, 5]);
    group.push(eur_under_usd());
    group
}

/// The curves of [`eurusd_group`] as three groups: `USD`, `EUR`, and `EURUSD` on both.
pub fn eurusd_groups() -> [GroupOfCurves; 3] {
    let mut usd = eurusd_group();
    let mut eur = usd.split_off(2);
    let under_usd = eur.split_off(2);
    [
        ("USD", usd, &[]),
        ("EUR", eur, &[]),
        ("EURUSD", under_usd, &["USD", "EUR"]),
    ]
}

/// The one capture a calibrated group's build holds.
pub fn only_capture(built: &CurveInstances) -> &SharedCalibration {
    let [capture] = built.calibrations.as_slice() else {
        panic!("a calibrated group is captured once");
    };
    capture
}

/// The quality of a build's one capture.
pub fn quality(built: &CurveBuild) -> DataQuality {
    only_capture(&built.instances).quality
}

/// Each input of `kind` a build's one capture names, and its version.
pub fn named_inputs(built: &CurveInstances, kind: &str) -> Vec<(String, u64)> {
    let inputs = only_capture(built).input_versions.iter();
    inputs
        .filter(|input| input.kind.as_str() == kind)
        .map(|input| (input.id.to_string(), input.version.get()))
        .collect()
}

/// The library inputs a group's capture holds.
pub fn captured_inputs(built: &CurveInstances) -> LibraryInputs {
    serde_json::from_value(only_capture(built).inputs.clone()).unwrap()
}

/// The captured recipe of `curve_id`.
pub fn captured_recipe(built: &CurveInstances, curve_id: &str) -> RateCurveRecipe {
    captured_inputs(built)
        .calibration
        .expect("a capture holds its calibration")
        .rates
        .into_iter()
        .map(|input| input.recipe)
        .find(|recipe| recipe.curve.key.id == curve_id)
        .unwrap_or_else(|| panic!("no recipe of {curve_id}"))
}

/// The fit of `curve_id` in the capture's diagnostics.
pub fn fitted(built: &CurveInstances, curve_id: &str) -> Value {
    only_capture(built).expected["calibrations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|fit| fit["curve"]["diagnostics"]["curve"]["id"] == curve_id)
        .unwrap_or_else(|| panic!("no fit of {curve_id}"))
        .clone()
}

/// The fitted zero rates of `curve_id`: at the reference date, then at each pillar.
pub fn zero_rates(built: &CurveInstances, curve_id: &str) -> Vec<f64> {
    fitted(built, curve_id)["curve"]["interpolation_grid"]["values"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_f64().unwrap())
        .collect()
}

/// SOFR published at noon UTC the next business day.
pub fn rates_with_noon_sofr() -> Rates {
    let mut rates = Rates::new();
    rates.rate_index_mut("USD.SOFR").publication_utc_seconds = 12 * 3_600;
    rates
}

/// SOFR observed on `date`, published when it is due.
pub fn sofr_fixing(date: &str, rate: &str) -> PublishedFixing {
    sofr_fixing_at(date, rate, "12:00:00")
}

/// SOFR observed on `date`, published the next business day at `publication` UTC.
pub fn sofr_fixing_at(date: &str, rate: &str, publication: &str) -> PublishedFixing {
    let observed = Date::parse(date).unwrap();
    let published = add_business_days(observed, 1, &USGovernmentCalendar::new()).unwrap();
    fixing(
        "USD.SOFR",
        date,
        rate,
        &format!("{published}T{publication}Z"),
    )
}

/// The SOFR discount curve on `nodes`, with its zero-basis projection, waiting for a late rate
/// under `ForecastUntilHeld`.
pub fn sofr_group(nodes: Vec<NodeDefinition>) -> Vec<CurveDefinition> {
    let mut group = usd_group();
    group.truncate(2);
    group[0].nodes = nodes;
    with_unpublished_policy(group, "ForecastUntilHeld")
}

/// The IMM dates SR3 reference quarters start on, from September 2026: each ends where the next
/// starts.
pub const SR3_QUARTER_STARTS: [&str; 10] = [
    "2026-09-16",
    "2026-12-16",
    "2027-03-17",
    "2027-06-16",
    "2027-09-15",
    "2027-12-15",
    "2028-03-15",
    "2028-06-21",
    "2028-09-20",
    "2028-12-20",
];

/// The nodes of the first `count` SR3 contracts, each at 96.38 with 0.1 bp of convexity.
pub fn sr3_nodes(rates: &mut Rates, count: usize) -> Vec<NodeDefinition> {
    let windows = SR3_QUARTER_STARTS.windows(2).take(count);
    windows
        .map(|window| {
            rates.sofr_future(&SofrFuture {
                product: "SR3",
                start: window[0],
                end: window[1],
                price: "96.38",
                convexity: "0.00001",
            })
        })
        .collect()
}

/// SOFR at 3.6% on each business day from `from` to `to`.
pub fn daily_sofr_fixings(from: &str, to: &str) -> Vec<PublishedFixing> {
    let calendar = USGovernmentCalendar::new();
    let to = Date::parse(to).unwrap();
    let mut day = Date::parse(from).unwrap();
    let mut fixings = Vec::new();
    while day <= to {
        fixings.push(sofr_fixing(&day.to_string(), "0.036"));
        day = add_business_days(day, 1, &calendar).unwrap();
    }
    fixings
}
