//! Portable behavioral scenarios for the authoritative reference master.
use convex_core::contracts::*;
use convex_ports::market_data_rules::{
    FallbackExhaustion, FallbackPolicy, MarketDataRule, RuleSelector,
};
use convex_ports::market_data_set::{
    DatedMarketDataSet, DatedSetPin, MarketDataSetDefinition, ObservationSelector, SetPurpose,
};
use convex_ports::market_override::{MarketOverride, OverrideReason, OverrideTarget};
use convex_ports::quote_event::{QuoteUnit, QuoteValue};
use convex_ports::reference_data::BondReferenceData;
use convex_ports::reference_master::*;
use convex_ports::reference_repository::*;
use std::sync::Arc;

#[path = "reference_terms.rs"]
pub mod reference_terms;

#[path = "futures_conformance.rs"]
mod futures;

pub fn time(value: &str) -> UtcTimestamp {
    UtcTimestamp::parse(value).unwrap()
}
pub fn version(value: u64) -> Version {
    Version::new(value).unwrap()
}
pub fn lookup(as_of: &str, known_at: &str) -> ReferenceLookup {
    ReferenceLookup {
        as_of: time(as_of),
        known_at: time(known_at),
    }
}
pub fn bond(id: &str) -> BondReferenceData {
    let mut bond: BondReferenceData =
        serde_json::from_str(include_str!("../fixtures/reference_bond.json")).unwrap();
    bond.instrument_id = convex_core::ids::InstrumentId::new(id);
    bond
}
/// The fixture bond callable at par on 15 January 2027, 2028 and 2029, on 30 days'
/// notice, under `style`.
fn callable(id: &str, style: CallStyle) -> BondReferenceData {
    let mut bond = bond(id);
    bond.bond_type = convex_ports::reference_data::BondType::FixedCallable;
    bond.is_callable = true;
    // The fixture's face is 100.
    let par = bond.face_value;
    bond.call_schedule = ["2027-01-15", "2028-01-15", "2029-01-15"]
        .into_iter()
        .map(|date| convex_ports::reference_data::CallScheduleEntry {
            call_date: convex_core::Date::parse(date).unwrap(),
            call_price: par,
            is_make_whole: false,
        })
        .collect();
    bond.contractual_terms.as_mut().unwrap().call_terms = Some(CallTerms {
        style,
        notice_days: 30,
    });
    bond
}
/// A sovereign's bond, which a benchmark set may hold.
fn treasury(id: &str) -> BondReferenceData {
    let mut bond = bond(id);
    bond.issuer_type = convex_ports::reference_data::IssuerType::Sovereign;
    bond
}
pub fn command(
    key: &str,
    changes: Vec<ReferenceChange>,
    master_changes: Vec<MasterChange>,
) -> ReferenceCommand {
    ReferenceCommand {
        idempotency_key: RequestId::new(key).unwrap(),
        changes,
        master_changes,
    }
}
pub fn mapping(id: &str, identifier: ExternalIdentifier, target: ReferenceTarget) -> MasterChange {
    let terms = bond("TEMPLATE").contractual_terms.unwrap();
    MasterChange {
        expected_version: None,
        definition: MasterDefinition::Identifier(Box::new(IdentifierMapping {
            mapping_id: ReferenceDataId::new(id).unwrap(),
            identifier,
            target: Some(target),
            effective: terms.effective,
            provenance: terms.provenance,
        })),
    }
}
pub fn instrument(id: &str) -> ReferenceTarget {
    ReferenceTarget::Instrument {
        instrument_id: InstrumentId::new(id).unwrap(),
    }
}
pub async fn seed(repository: &Arc<dyn ReferenceRepository>, id: &str) -> ReferenceCommit {
    let bond = bond(id);
    repository
        .commit(
            &command(
                "master-seed",
                vec![ReferenceChange::Create {
                    bond: Box::new(bond.clone()),
                }],
                reference_terms::resources(&bond),
            ),
            time("2025-01-01T00:00:00Z"),
        )
        .await
        .unwrap()
}

pub async fn remap_preserves_identity_and_historical_resolution(
    repository: Arc<dyn ReferenceRepository>,
) {
    seed(&repository, "STABLE").await;
    let old_isin = ExternalIdentifier::Isin {
        value: "OLD-ISIN".into(),
    };
    let new_isin = ExternalIdentifier::Isin {
        value: "NEW-ISIN".into(),
    };
    let old_provider = ExternalIdentifier::Provider {
        namespace: SourceId::new("feed-a").unwrap(),
        value: "OLD.SYMBOL".into(),
    };
    let new_provider = ExternalIdentifier::Provider {
        namespace: SourceId::new("feed-a").unwrap(),
        value: "NEW.SYMBOL".into(),
    };
    let other = ExternalIdentifier::Provider {
        namespace: SourceId::new("feed-b").unwrap(),
        value: "ANOTHER/SYMBOL".into(),
    };
    let initial = vec![
        mapping("isin-old", old_isin.clone(), instrument("STABLE")),
        mapping("provider-old", old_provider.clone(), instrument("STABLE")),
        mapping("other-feed", other.clone(), instrument("STABLE")),
    ];
    let first = repository
        .commit(
            &command("initial-mappings", vec![], initial.clone()),
            time("2025-01-02T00:00:00Z"),
        )
        .await
        .unwrap();
    let mut remaps = vec![];
    for original in initial.into_iter().take(2) {
        let mut revised = original;
        revised.expected_version = Some(version(1));
        if let MasterDefinition::Identifier(mapping) = &mut revised.definition {
            mapping.effective.until = Some(time("2026-01-01T00:00:00Z"));
        }
        remaps.push(revised);
    }
    for (id, identifier) in [
        ("isin-new", new_isin.clone()),
        ("provider-new", new_provider.clone()),
    ] {
        let mut revised = mapping(id, identifier, instrument("STABLE"));
        if let MasterDefinition::Identifier(mapping) = &mut revised.definition {
            mapping.effective.from = time("2026-01-01T00:00:00Z");
        }
        remaps.push(revised);
    }
    let late = repository
        .commit(
            &command("late-remap", vec![], remaps),
            time("2026-02-01T00:00:00Z"),
        )
        .await
        .unwrap();
    let historic = lookup("2025-12-31T23:59:59.999999999Z", "2026-03-01T00:00:00Z");
    let before_known = lookup("2026-01-01T00:00:00Z", "2026-01-20T00:00:00Z");
    let corrected = lookup("2026-01-01T00:00:00Z", "2026-02-01T00:00:00Z");
    for old in [&old_isin, &old_provider] {
        let resolved = repository.resolve_at(old, historic).await.unwrap().unwrap();
        assert_eq!(resolved.target, instrument("STABLE"));
        assert_eq!(resolved.mapping.version, version(2));
        assert_eq!(resolved.target_version, version(1));
        assert_eq!(
            repository
                .resolve_at(old, before_known)
                .await
                .unwrap()
                .unwrap()
                .mapping
                .version,
            version(1)
        );
        assert!(repository
            .resolve_at(old, corrected)
            .await
            .unwrap()
            .is_none());
    }
    for new in [&new_isin, &new_provider] {
        assert!(repository
            .resolve_at(new, before_known)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            repository
                .resolve_at(new, corrected)
                .await
                .unwrap()
                .unwrap()
                .target,
            instrument("STABLE")
        );
    }
    assert_eq!(
        repository
            .resolve_at(&other, corrected)
            .await
            .unwrap()
            .unwrap()
            .target,
        instrument("STABLE")
    );
    for record in first.master_records {
        assert_eq!(
            repository
                .get_master_version(&record.definition.key(), record.version)
                .await
                .unwrap(),
            Some(record)
        );
    }
    assert_eq!(
        repository.get_commit(&late.idempotency_key).await.unwrap(),
        Some(late)
    );
    assert_eq!(
        repository
            .get(&convex_core::ids::InstrumentId::new("STABLE"))
            .await
            .unwrap()
            .unwrap()
            .version,
        version(1)
    );
}

pub async fn ambiguity_and_missing_terms_fail_closed(repository: Arc<dyn ReferenceRepository>) {
    seed(&repository, "FIRST").await;
    repository
        .commit(
            &command(
                "second",
                vec![ReferenceChange::Create {
                    bond: Box::new(bond("SECOND")),
                }],
                vec![],
            ),
            time("2025-01-02T00:00:00Z"),
        )
        .await
        .unwrap();
    let alias = ExternalIdentifier::Isin {
        value: "CONFLICT".into(),
    };
    repository
        .commit(
            &command(
                "conflicting-aliases",
                vec![],
                vec![
                    mapping("first-map", alias.clone(), instrument("FIRST")),
                    mapping("second-map", alias.clone(), instrument("SECOND")),
                ],
            ),
            time("2025-01-03T00:00:00Z"),
        )
        .await
        .unwrap();
    let context = lookup("2026-01-01T00:00:00Z", "2026-01-01T00:00:00Z");
    assert_eq!(
        repository.resolve_at(&alias, context).await,
        Err(ReferenceError::AmbiguousIdentifier)
    );
    for (name, mutate) in [
        ("missing-terms", 0),
        ("unknown-day-count", 1),
        ("missing-coupon", 2),
        ("unknown-calendar", 3),
        ("wrong-issuer", 4),
        ("bad-dates", 5),
    ] {
        let mut invalid = bond(name);
        match mutate {
            0 => invalid.contractual_terms = None,
            1 => invalid.day_count = "UNKNOWN".into(),
            2 => invalid.coupon_rate = None,
            3 => {
                invalid.contractual_terms.as_mut().unwrap().calendar_id =
                    ReferenceDataId::new("no-such-calendar").unwrap()
            }
            4 => invalid.issuer_id = "DIFFERENT".into(),
            _ => {
                invalid.contractual_terms.as_mut().unwrap().dated_date =
                    BusinessDate::try_from(invalid.maturity_date.unwrap()).unwrap()
            }
        }
        let request = command(
            name,
            vec![
                ReferenceChange::Create {
                    bond: Box::new(bond("VALID-PREFIX")),
                },
                ReferenceChange::Create {
                    bond: Box::new(invalid),
                },
            ],
            vec![],
        );
        assert!(matches!(
            repository.commit(&request, context.known_at).await,
            Err(ReferenceError::InvalidInput(_))
        ));
        assert!(repository
            .get(&convex_core::ids::InstrumentId::new("VALID-PREFIX"))
            .await
            .unwrap()
            .is_none());
        assert!(repository
            .get_commit(&request.idempotency_key)
            .await
            .unwrap()
            .is_none());
    }
    let mut missing_target = mapping(
        "missing-target",
        ExternalIdentifier::Cusip {
            value: "NO-TARGET".into(),
        },
        instrument("ABSENT"),
    );
    let request = command("missing-target", vec![], vec![missing_target.clone()]);
    assert!(matches!(
        repository.commit(&request, context.known_at).await,
        Err(ReferenceError::InvalidInput(_))
    ));
    if let MasterDefinition::Identifier(mapping) = &mut missing_target.definition {
        mapping.target = None;
    }
    repository
        .commit(
            &command("withdraw-uncommitted", vec![], vec![missing_target]),
            context.known_at,
        )
        .await
        .unwrap();
}

pub async fn schedule_correction_preserves_snapshot_replay(
    repository: Arc<dyn ReferenceRepository>,
) {
    let original = seed(&repository, "SCHEDULE").await;
    let before = lookup("2025-06-01T00:00:00Z", "2025-06-01T00:00:00Z");
    let pinned = repository
        .for_valuation(&convex_core::ids::InstrumentId::new("SCHEDULE"), before)
        .await
        .unwrap()
        .unwrap();
    let mut revised = bond("SCHEDULE");
    revised.first_coupon_date = Some(convex_core::Date::parse("2020-01-15").unwrap());
    revised.contractual_terms.as_mut().unwrap().stub = BondStub::ShortFirst;
    revised.contractual_terms.as_mut().unwrap().dated_date =
        BusinessDate::parse("2019-12-15").unwrap();
    revised.contractual_terms.as_mut().unwrap().redemption_value =
        ExactDecimal::parse("102.50").unwrap();
    let request = command(
        "corrected-schedule",
        vec![ReferenceChange::Update {
            bond: Box::new(revised.clone()),
            expected_version: version(1),
        }],
        vec![],
    );
    let after = repository
        .commit(&request, time("2025-07-01T00:00:00Z"))
        .await
        .unwrap();
    assert_eq!(after.records[0].version, version(2));
    assert_eq!(
        repository
            .get_at(&revised.instrument_id, before)
            .await
            .unwrap(),
        Some(original.records[0].clone())
    );
    assert_eq!(
        repository
            .for_valuation(&revised.instrument_id, before)
            .await
            .unwrap(),
        Some(pinned.clone())
    );
    assert_eq!(
        repository
            .get_at(
                &revised.instrument_id,
                ReferenceLookup {
                    known_at: time("2025-07-01T00:00:00Z"),
                    ..before
                }
            )
            .await
            .unwrap(),
        Some(after.records[0].clone())
    );
    assert_eq!(
        repository
            .get_version(&revised.instrument_id, pinned.record.version)
            .await
            .unwrap(),
        Some(original.records[0].clone())
    );
    assert_eq!(
        repository
            .commit(&request, time("2026-01-01T00:00:00Z"))
            .await
            .unwrap(),
        after
    );
    assert_eq!(
        repository
            .get_master_version(&pinned.calendar.definition.key(), pinned.calendar.version)
            .await
            .unwrap(),
        Some(pinned.calendar)
    );
    let retrograde = command(
        "bad-clock",
        vec![ReferenceChange::Update {
            bond: Box::new(revised),
            expected_version: version(2),
        }],
        vec![],
    );
    assert!(matches!(
        repository
            .commit(&retrograde, time("2025-06-01T00:00:00Z"))
            .await,
        Err(ReferenceError::InvalidInput(_))
    ));
}

pub async fn entity_resources_and_corrections_are_pinned(repository: Arc<dyn ReferenceRepository>) {
    let original = seed(&repository, "ENTITY-BOND").await;
    let old_entity = original.master_records[0].clone();
    let MasterDefinition::Entity(mut entity) = old_entity.definition.clone() else {
        panic!();
    };
    let lei = ExternalIdentifier::Lei {
        value: "FICTIONAL-LEI".into(),
    };
    repository
        .commit(
            &command(
                "lei",
                vec![],
                vec![mapping(
                    "lei-map",
                    lei.clone(),
                    ReferenceTarget::Entity {
                        entity_id: entity.entity_id.clone(),
                    },
                )],
            ),
            time("2025-01-02T00:00:00Z"),
        )
        .await
        .unwrap();
    entity.legal_name = "Corrected legal name".into();
    entity.effective.from = time("2025-06-01T00:00:00Z");
    let key = MasterKey::Entity(entity.entity_id.clone());
    repository
        .commit(
            &command(
                "entity-correction",
                vec![],
                vec![MasterChange {
                    expected_version: Some(version(1)),
                    definition: MasterDefinition::Entity(entity.clone()),
                }],
            ),
            time("2025-07-01T00:00:00Z"),
        )
        .await
        .unwrap();
    let old = lookup("2025-06-15T00:00:00Z", "2025-06-15T00:00:00Z");
    let new = ReferenceLookup {
        known_at: time("2025-07-01T00:00:00Z"),
        ..old
    };
    assert_eq!(
        repository
            .resolve_at(&lei, old)
            .await
            .unwrap()
            .unwrap()
            .target_version,
        version(1)
    );
    assert_eq!(
        repository
            .resolve_at(&lei, new)
            .await
            .unwrap()
            .unwrap()
            .target_version,
        version(2)
    );
    // Existing bond consumes its original issuer pin, not the latest legal attributes.
    assert_eq!(
        repository
            .for_valuation(&convex_core::ids::InstrumentId::new("ENTITY-BOND"), new)
            .await
            .unwrap()
            .unwrap()
            .issuer,
        old_entity
    );
    assert_eq!(
        repository
            .get_master_version(&key, version(1))
            .await
            .unwrap(),
        Some(original.master_records[0].clone())
    );
    entity.parent = Some(EntityPin {
        entity_id: entity.entity_id.clone(),
        version: version(1),
    });
    assert!(matches!(
        repository
            .commit(
                &command(
                    "self-parent",
                    vec![],
                    vec![MasterChange {
                        expected_version: Some(version(2)),
                        definition: MasterDefinition::Entity(entity)
                    }]
                ),
                new.known_at
            )
            .await,
        Err(ReferenceError::InvalidInput(_))
    ));
    let mut calendar = original.master_records[1].clone();
    let MasterDefinition::Entity(template) = original.master_records[0].definition.clone() else {
        panic!();
    };
    let mut a = template.clone();
    let mut b = template;
    a.entity_id = EntityId::new("CYCLE-A").unwrap();
    b.entity_id = EntityId::new("CYCLE-B").unwrap();
    a.parent = Some(EntityPin {
        entity_id: b.entity_id.clone(),
        version: version(1),
    });
    b.parent = Some(EntityPin {
        entity_id: a.entity_id.clone(),
        version: version(1),
    });
    let cycle = command(
        "parent-cycle",
        vec![],
        vec![
            MasterChange {
                expected_version: None,
                definition: MasterDefinition::Entity(a.clone()),
            },
            MasterChange {
                expected_version: None,
                definition: MasterDefinition::Entity(b),
            },
        ],
    );
    assert!(matches!(
        repository.commit(&cycle, new.known_at).await,
        Err(ReferenceError::InvalidInput(_))
    ));
    assert!(repository
        .get_master(&MasterKey::Entity(a.entity_id))
        .await
        .unwrap()
        .is_none());
    assert!(repository
        .get_commit(&cycle.idempotency_key)
        .await
        .unwrap()
        .is_none());

    let MasterDefinition::Calendar(unsupported) = &calendar.definition else {
        panic!();
    };
    let mut unsupported = (**unsupported).clone();
    unsupported.calendar_id = ReferenceDataId::new("future-calendar").unwrap();
    unsupported.rules = CalendarRules::Compiled {
        code: BondCalendar::Sifma,
        rule_version: ModelId::new("unimplemented-calendar-v9").unwrap(),
    };
    let mut future_bond = bond("UNSUPPORTED-CALENDAR");
    future_bond.contractual_terms.as_mut().unwrap().calendar_id = unsupported.calendar_id.clone();
    repository
        .commit(
            &command(
                "stage-future-rule",
                vec![ReferenceChange::Create {
                    bond: Box::new(future_bond.clone()),
                }],
                vec![MasterChange {
                    expected_version: None,
                    definition: MasterDefinition::Calendar(std::sync::Arc::new(unsupported)),
                }],
            ),
            new.known_at,
        )
        .await
        .unwrap();
    assert!(matches!(
        repository
            .for_valuation(&future_bond.instrument_id, new)
            .await,
        Err(ReferenceError::Unsupported(_))
    ));
    if let MasterDefinition::Calendar(cal) = &mut calendar.definition {
        std::sync::Arc::make_mut(cal).rules = CalendarRules::Compiled {
            code: BondCalendar::Target2,
            rule_version: ModelId::new(SUPPORTED_BOND_CALENDAR_RULES).unwrap(),
        };
    }
    repository
        .commit(
            &command(
                "calendar-correction",
                vec![],
                vec![MasterChange {
                    expected_version: Some(version(1)),
                    definition: calendar.definition,
                }],
            ),
            new.known_at,
        )
        .await
        .unwrap();
    // The bond reads the calendar version in force at the cutoff: the correction.
    let read = repository
        .for_valuation(&convex_core::ids::InstrumentId::new("ENTITY-BOND"), new)
        .await
        .unwrap()
        .unwrap()
        .calendar;
    assert_eq!(read.version, version(2));
    assert_ne!(read, original.master_records[1]);
}

pub async fn master_compare_and_set_race(repository: Arc<dyn ReferenceRepository>) {
    let initial = seed(&repository, "RACE-BOND").await;
    let original = initial.master_records[0].definition.clone();
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    let mut tasks = Vec::new();
    for n in 0..16 {
        let repository = repository.clone();
        let barrier = barrier.clone();
        let mut definition = original.clone();
        if let MasterDefinition::Entity(entity) = &mut definition {
            entity.legal_name = format!("writer-{n}");
        }
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            repository
                .commit(
                    &command(
                        &format!("master-race-{n}"),
                        vec![],
                        vec![MasterChange {
                            expected_version: Some(version(1)),
                            definition,
                        }],
                    ),
                    time("2025-01-02T00:00:00Z"),
                )
                .await
        }));
    }
    let mut winners = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(r) => {
                winners += 1;
                assert_eq!(r.master_records[0].version, version(2));
            }
            Err(ReferenceError::Conflict(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(winners, 1);
    assert!(repository
        .get_master_version(&original.key(), version(3))
        .await
        .unwrap()
        .is_none());
}

fn book(id: &str, instrument: &str, until: Option<&str>) -> MasterChange {
    MasterChange {
        expected_version: None,
        definition: MasterDefinition::Book(Box::new(BookDefinition {
            book_id: ReferenceDataId::new(id).unwrap(),
            owning_system: SourceId::new("bms").unwrap(),
            name: None,
            currency: Some("USD".into()),
            description: None,
            effective: EffectiveInterval {
                from: time("2025-01-01T00:00:00Z"),
                until: until.map(time),
            },
            positions: vec![BookPosition {
                instrument_id: InstrumentId::new(instrument).unwrap(),
                quantity: ExactDecimal::parse("1000000.50").unwrap(),
                unit: QuantityUnit::Face,
                reference_version: None,
                source_identifier: None,
                sector: None,
                rating: None,
            }],
            provenance: ReferenceProvenance {
                source: SourceId::new("bms").unwrap(),
                evidence_reference: "conformance".into(),
            },
        })),
    }
}

/// Books are ordinary versioned masters: ordered cursor paging, compare-and-set,
/// exact history and a typed rejection of duplicate instruments or an oversized book.
pub async fn books_page_in_order_and_version_with_compare_and_set(
    repository: Arc<dyn ReferenceRepository>,
) {
    let at = time("2025-01-02T00:00:00Z");
    let changes = vec![
        book("B-3", "I-3", None),
        book("B-1", "I-1", None),
        book("B-2", "I-2", None),
    ];
    repository
        .commit(&command("books-seed", vec![], changes), at)
        .await
        .unwrap();
    let id = |value: &str| ReferenceDataId::new(value).unwrap();
    let first = repository.list_books(None, 2).await.unwrap();
    let keys: Vec<_> = first.iter().map(|r| r.definition.key()).collect();
    assert_eq!(
        keys,
        vec![MasterKey::Book(id("B-1")), MasterKey::Book(id("B-2"))]
    );
    let rest = repository.list_books(Some(&id("B-2")), 2).await.unwrap();
    assert_eq!(
        rest.iter().map(|r| r.definition.key()).collect::<Vec<_>>(),
        vec![MasterKey::Book(id("B-3"))]
    );
    assert!(repository.list_books(None, 0).await.is_err());

    // Replace version 1 once; the stale expectation then conflicts and history stays exact.
    let mut next = book("B-1", "I-9", None);
    next.expected_version = Some(version(1));
    repository
        .commit(&command("books-v2", vec![], vec![next.clone()]), at)
        .await
        .unwrap();
    next.definition = book("B-1", "I-8", None).definition;
    assert!(matches!(
        repository
            .commit(&command("books-v3", vec![], vec![next]), at)
            .await,
        Err(ReferenceError::Conflict(_))
    ));
    let key = MasterKey::Book(id("B-1"));
    let v1 = repository
        .get_master_version(&key, version(1))
        .await
        .unwrap()
        .unwrap();
    let MasterDefinition::Book(old) = v1.definition else {
        panic!("not a book")
    };
    assert_eq!(old.positions[0].instrument_id.as_str(), "I-1");
    assert_eq!(
        repository.get_master(&key).await.unwrap().unwrap().version,
        version(2)
    );

    // Bounds are typed: duplicates and over-capacity books never commit.
    let MasterDefinition::Book(mut duplicate) = book("B-D", "I-1", None).definition else {
        panic!("not a book")
    };
    duplicate.positions.push(duplicate.positions[0].clone());
    let invalid = |definition: Box<BookDefinition>| MasterChange {
        expected_version: None,
        definition: MasterDefinition::Book(definition),
    };
    assert!(matches!(
        repository
            .commit(&command("books-dup", vec![], vec![invalid(duplicate)]), at)
            .await,
        Err(ReferenceError::InvalidInput(_))
    ));
    assert!(repository
        .get_master(&MasterKey::Book(id("B-D")))
        .await
        .unwrap()
        .is_none());
    let MasterDefinition::Book(mut large) = book("B-L", "I-1", None).definition else {
        panic!("not a book")
    };
    let template = large.positions[0].clone();
    large.positions = (0..=MAX_BOOK_POSITIONS)
        .map(|n| BookPosition {
            instrument_id: InstrumentId::new(format!("I-{n}")).unwrap(),
            ..template.clone()
        })
        .collect();
    assert_eq!(
        repository
            .commit(&command("books-big", vec![], vec![invalid(large)]), at)
            .await
            .err(),
        Some(ReferenceError::CapacityExceeded)
    );
    assert!(repository
        .get_master(&MasterKey::Book(id("B-L")))
        .await
        .unwrap()
        .is_none());
}

/// A book version replaces every earlier one from its start: a version with a bounded end
/// retires the book from that end, a dated read after it finds no book, and a later
/// snapshot revives it.
pub async fn a_closed_book_version_retires_the_book_from_its_end(
    repository: Arc<dyn ReferenceRepository>,
) {
    // Each snapshot commits at its end if it has one, else at its start.
    let snapshots = [
        ("2025-01-01T00:00:00Z", None),
        ("2025-02-01T00:00:00Z", None),
        ("2025-02-01T00:00:00Z", Some("2025-03-01T00:00:00Z")),
        ("2025-04-01T00:00:00Z", None),
    ];
    for (n, (from, until)) in snapshots.into_iter().enumerate() {
        let mut change = book("B-R", "I-1", until);
        change.expected_version = (n > 0).then(|| version(n as u64));
        if let MasterDefinition::Book(book) = &mut change.definition {
            book.effective.from = time(from);
        }
        let key = format!("retire-v{}", n + 1);
        repository
            .commit(
                &command(&key, vec![], vec![change]),
                time(until.unwrap_or(from)),
            )
            .await
            .unwrap();
    }
    // A book is not scheduled to retire: its end is no later than the commit closing it.
    let mut scheduled = book("B-R", "I-1", Some("2025-06-01T00:00:00Z"));
    scheduled.expected_version = Some(version(4));
    if let MasterDefinition::Book(book) = &mut scheduled.definition {
        book.effective.from = time("2025-04-01T00:00:00Z");
    }
    assert!(matches!(
        repository
            .commit(
                &command("retire-scheduled", vec![], vec![scheduled]),
                time("2025-05-01T00:00:00Z"),
            )
            .await,
        Err(ReferenceError::InvalidInput(_))
    ));
    let key = MasterKey::Book(ReferenceDataId::new("B-R").unwrap());
    let at = async |as_of: &str, known_at: &str| {
        repository
            .get_master_at(&key, lookup(as_of, known_at))
            .await
            .unwrap()
            .map(|record| record.version.get())
    };
    let now = "2025-12-31T00:00:00Z";
    assert_eq!(at("2025-01-15T00:00:00Z", now).await, Some(1));
    assert_eq!(at("2025-02-15T00:00:00Z", now).await, Some(3));
    assert_eq!(at("2025-03-15T00:00:00Z", now).await, None, "retired");
    assert_eq!(at("2025-04-15T00:00:00Z", now).await, Some(4), "revived");
    // Known before the retirement, the open snapshot is still in force.
    assert_eq!(
        at("2025-03-15T00:00:00Z", "2025-02-15T00:00:00Z").await,
        Some(2)
    );
}

/// A pricing rule's or benchmark set's versions, read at instants and cutoffs around a
/// scheduled start, a scheduled end, a revival, a past interval recorded later, and the
/// current version restated after it.
pub async fn a_bounded_pricing_rule_or_benchmark_set_version_ends_it(
    repository: Arc<dyn ReferenceRepository>,
) {
    use convex_ports::level_pricing::PricingMethod;
    seed(&repository, "CORP-1").await;
    repository
        .commit(
            &command(
                "ends-treasury",
                vec![ReferenceChange::Create {
                    bond: Box::new(treasury("UST-10Y")),
                }],
                vec![],
            ),
            time("2025-01-01T00:00:00Z"),
        )
        .await
        .unwrap();
    let day = |date: &str| time(&format!("{date}T00:00:00Z"));
    // Each version's start, end and recording time.
    let versions = [
        ("2025-01-01", None, "2025-01-02"),
        ("2025-02-01", None, "2025-01-15"),
        ("2025-02-01", Some("2025-06-01"), "2025-02-15"),
        ("2025-08-01", None, "2025-07-15"),
        ("2025-01-01", Some("2025-01-15"), "2025-10-01"),
        ("2025-08-01", None, "2025-10-02"),
    ];
    // Each read's instant, cutoff and the version it finds.
    let reads = [
        ("2025-01-20", "2025-09-30", Some(1), "not yet started"),
        ("2025-03-01", "2025-09-30", Some(3), "before its end"),
        ("2025-07-01", "2025-09-30", None, "ended"),
        ("2025-07-01", "2025-02-10", Some(2), "end not known"),
        ("2025-09-01", "2025-09-30", Some(4), "revived"),
        ("2025-09-01", "2025-10-01", None, "past recorded later"),
        ("2025-09-01", "2025-12-31", Some(6), "restated"),
        ("2025-03-01", "2025-12-31", None, "restated from its start"),
        ("2025-01-10", "2025-12-31", Some(5), "corrected past"),
    ];
    for (kind, template) in [
        (
            "rule",
            pricing_rule("CORP-1", PricingMethod::Yield {}, None),
        ),
        ("set", benchmark_set("UST-ENDS", &[("10Y", "UST-10Y", 1)])),
    ] {
        let key = template.definition.key();
        for (n, (from, until, at)) in versions.into_iter().enumerate() {
            let mut change = template.clone();
            change.expected_version = (n > 0).then(|| version(n as u64));
            let effective = match &mut change.definition {
                MasterDefinition::PricingRule(rule) => &mut rule.effective,
                MasterDefinition::BenchmarkSet(set) => &mut set.effective,
                _ => unreachable!("a rule or a set"),
            };
            *effective = EffectiveInterval {
                from: day(from),
                until: until.map(day),
            };
            let idempotency_key = format!("ends-{kind}-v{}", n + 1);
            repository
                .commit(&command(&idempotency_key, vec![], vec![change]), day(at))
                .await
                .unwrap();
        }
        for (as_of, known_at, expected, case) in reads {
            let lookup = ReferenceLookup {
                as_of: day(as_of),
                known_at: day(known_at),
            };
            let found = repository
                .get_master_at(&key, lookup)
                .await
                .unwrap()
                .map(|record| record.version.get());
            assert_eq!(found, expected, "{kind}: {case}");
        }
    }
}

/// A rule version that has ended by its commit is checked only for its bond's identity,
/// so a rule can be ended after its bond is deleted. A version still in force after its
/// commit is still checked against the bond, and refused.
pub async fn a_pricing_rule_can_be_ended_after_its_bond_is_deleted(
    repository: Arc<dyn ReferenceRepository>,
) {
    use convex_ports::level_pricing::PricingMethod;
    seed(&repository, "CORP-1").await;
    let rule = |instrument: &str| pricing_rule(instrument, PricingMethod::Yield {}, None);
    repository
        .commit(
            &command("bond-gone-rule", vec![], vec![rule("CORP-1")]),
            time("2025-01-02T00:00:00Z"),
        )
        .await
        .unwrap();
    repository
        .commit(
            &command(
                "bond-gone-delete",
                vec![ReferenceChange::Delete {
                    instrument_id: convex_core::ids::InstrumentId::new("CORP-1"),
                    expected_version: version(1),
                }],
                vec![],
            ),
            time("2025-02-01T00:00:00Z"),
        )
        .await
        .unwrap();
    let ending = |instrument: &str, expected: Option<u64>, until: &str| {
        let mut change = rule(instrument);
        change.expected_version = expected.map(version);
        if let MasterDefinition::PricingRule(definition) = &mut change.definition {
            definition.effective.until = Some(time(until));
        }
        change
    };
    let at = time("2025-03-01T00:00:00Z");
    for (key, change) in [
        (
            "bond-gone-scheduled",
            ending("CORP-1", Some(1), "2025-06-01T00:00:00Z"),
        ),
        // An ended rule still names a bond that was stored.
        (
            "bond-never-stored",
            ending("NEVER-1", None, "2025-03-01T00:00:00Z"),
        ),
    ] {
        let refused = repository
            .commit(&command(key, vec![], vec![change]), at)
            .await;
        assert!(
            matches!(refused, Err(ReferenceError::InvalidInput(_))),
            "{key}: {refused:?}"
        );
    }
    let ended = ending("CORP-1", Some(1), "2025-03-01T00:00:00Z");
    let key = ended.definition.key();
    repository
        .commit(&command("bond-gone-ended", vec![], vec![ended]), at)
        .await
        .unwrap();
    let after_end = repository
        .get_master_at(&key, lookup("2025-04-01T00:00:00Z", "2025-12-31T00:00:00Z"))
        .await
        .unwrap();
    assert_eq!(after_end, None);
}

fn limits(upper: &str) -> Vec<convex_ports::limits::LimitDefinition> {
    serde_json::from_value(serde_json::json!([
        {"limit_id": "face", "measure": {"kind": "face", "instrument": "each"}, "upper": upper}
    ]))
    .unwrap()
}

fn proposal_change(
    expected: Option<Version>,
    upper: &str,
    closed: Option<convex_ports::limits::LimitProposalClosure>,
) -> MasterChange {
    let from = time("2025-01-02T00:00:00Z");
    MasterChange {
        expected_version: expected,
        definition: MasterDefinition::LimitProposal(Box::new(
            convex_ports::limits::LimitProposalDefinition {
                book_id: ReferenceDataId::new("B-L1").unwrap(),
                base_version: None,
                limits: limits(upper),
                proposed_by: "access:proposer".into(),
                effective: EffectiveInterval {
                    from,
                    until: closed.as_ref().map(|_| time("2025-01-03T00:00:00Z")),
                },
                closed,
                provenance: ReferenceProvenance {
                    source: SourceId::new("limits-api").unwrap(),
                    evidence_reference: "limits-api:conformance".into(),
                },
            },
        )),
    }
}

fn set_change(expected: Option<Version>, upper: &str) -> MasterChange {
    MasterChange {
        expected_version: expected,
        definition: MasterDefinition::LimitSet(Box::new(
            convex_ports::limits::LimitSetDefinition {
                book_id: ReferenceDataId::new("B-L1").unwrap(),
                limits: limits(upper),
                proposed_by: "access:proposer".into(),
                approved_by: "access:approver".into(),
                proposal_version: Some(version(1)),
                effective: EffectiveInterval {
                    from: time("2025-01-03T00:00:00Z"),
                    until: None,
                },
                provenance: ReferenceProvenance {
                    source: SourceId::new("limits-api").unwrap(),
                    evidence_reference: "limits-api:conformance".into(),
                },
            },
        )),
    }
}

/// An approval commits the limit set and closes its proposal in one
/// transaction, or neither; both kinds list on their own, never as books.
pub async fn limit_sets_and_proposals_commit_together_and_list_by_kind(
    repository: Arc<dyn ReferenceRepository>,
) {
    use convex_ports::limits::LimitProposalClosure;
    let approved = || {
        Some(LimitProposalClosure::Approved {
            by: "access:approver".into(),
            limit_set_version: version(1),
        })
    };
    repository
        .commit(
            &command(
                "limits-propose",
                vec![],
                vec![proposal_change(None, "5", None)],
            ),
            time("2025-01-02T00:00:00Z"),
        )
        .await
        .unwrap();
    let receipt = repository
        .commit(
            &command(
                "limits-approve",
                vec![],
                vec![
                    set_change(None, "5"),
                    proposal_change(Some(version(1)), "5", approved()),
                ],
            ),
            time("2025-01-03T00:00:00Z"),
        )
        .await
        .unwrap();
    assert_eq!(receipt.master_records.len(), 2);
    let id = || ReferenceDataId::new("B-L1").unwrap();

    // A stale proposal expectation refuses the whole approval: the set does not move.
    assert!(matches!(
        repository
            .commit(
                &command(
                    "limits-stale",
                    vec![],
                    vec![
                        set_change(Some(version(1)), "6"),
                        proposal_change(Some(version(1)), "6", approved()),
                    ],
                ),
                time("2025-01-04T00:00:00Z"),
            )
            .await,
        Err(ReferenceError::Conflict(_))
    ));
    let set = repository
        .get_master(&MasterKey::LimitSet(id()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(set.version, version(1));
    let proposal = repository
        .get_master(&MasterKey::LimitProposal(id()))
        .await
        .unwrap()
        .unwrap();
    let MasterDefinition::LimitProposal(closed) = &proposal.definition else {
        panic!("not a proposal")
    };
    assert_eq!((proposal.version, closed.is_open()), (version(2), false));

    let sets = repository
        .list_masters(MasterKind::LimitSet, None, 10)
        .await
        .unwrap();
    let proposals = repository
        .list_masters(MasterKind::LimitProposal, None, 10)
        .await
        .unwrap();
    assert_eq!(sets, vec![set]);
    assert_eq!(proposals, vec![proposal]);
    assert!(repository.list_books(None, 10).await.unwrap().is_empty());

    // A proposal ends exactly when it closes; a set holds at most 64 limits.
    let mut open_ended = proposal_change(Some(version(2)), "7", approved());
    if let MasterDefinition::LimitProposal(p) = &mut open_ended.definition {
        p.effective.until = None;
    }
    let mut oversized = set_change(Some(version(1)), "7");
    if let MasterDefinition::LimitSet(s) = &mut oversized.definition {
        s.limits = (0..65)
            .map(|i| {
                let mut limit = limits("7").remove(0);
                limit.limit_id = ReferenceDataId::new(format!("face-{i}")).unwrap();
                limit
            })
            .collect();
    }
    for (key, change) in [
        ("limits-open-ended", open_ended),
        ("limits-oversized", oversized),
    ] {
        assert!(
            matches!(
                repository
                    .commit(
                        &command(key, vec![], vec![change]),
                        time("2025-01-05T00:00:00Z")
                    )
                    .await,
                Err(ReferenceError::InvalidInput(_))
            ),
            "{key}"
        );
    }
}

fn acknowledgements_change(expected: Option<Version>, entries: usize) -> MasterChange {
    let from = time("2025-01-06T00:00:00Z");
    let acknowledgements = (0..entries)
        .map(|i| {
            let mut limit = limits("5").remove(0);
            limit.limit_id = ReferenceDataId::new(format!("face-{i}")).unwrap();
            convex_ports::limits::LimitAcknowledgement {
                limit,
                limit_set_version: version(1),
                acknowledged_by: "access:risk".into(),
                acknowledged_at: from,
                expires_at: time("2025-01-07T00:00:00Z"),
                note: "seen".into(),
                record_id: None,
            }
        })
        .collect();
    MasterChange {
        expected_version: expected,
        definition: MasterDefinition::LimitAcknowledgements(Box::new(
            convex_ports::limits::LimitAcknowledgementsDefinition {
                book_id: ReferenceDataId::new("B-L1").unwrap(),
                acknowledgements,
                change: convex_ports::limits::LimitAcknowledgementChange::Acknowledged {
                    limit_id: ReferenceDataId::new("face-0").unwrap(),
                },
                effective: EffectiveInterval { from, until: None },
                provenance: ReferenceProvenance {
                    source: SourceId::new("limits-api").unwrap(),
                    evidence_reference: "limits-api:conformance".into(),
                },
            },
        )),
    }
}

/// A book's acknowledgements are one compare-and-set record of their own kind,
/// listed on their own, holding at most 64 entries.
pub async fn limit_acknowledgements_compare_and_set_and_list_by_kind(
    repository: Arc<dyn ReferenceRepository>,
) {
    let at = time("2025-01-06T00:00:00Z");
    for (key, change) in [
        ("acks-1", acknowledgements_change(None, 1)),
        ("acks-2", acknowledgements_change(Some(version(1)), 2)),
    ] {
        repository
            .commit(&command(key, vec![], vec![change]), at)
            .await
            .unwrap();
    }
    for (key, change, refused) in [
        (
            "acks-stale",
            acknowledgements_change(Some(version(1)), 3),
            "conflict",
        ),
        (
            "acks-oversized",
            acknowledgements_change(Some(version(2)), 65),
            "invalid",
        ),
    ] {
        let result = repository
            .commit(&command(key, vec![], vec![change]), at)
            .await;
        assert!(
            match refused {
                "conflict" => matches!(result, Err(ReferenceError::Conflict(_))),
                _ => matches!(result, Err(ReferenceError::InvalidInput(_))),
            },
            "{key}: {result:?}"
        );
    }
    let key = MasterKey::LimitAcknowledgements(ReferenceDataId::new("B-L1").unwrap());
    let current = repository.get_master(&key).await.unwrap().unwrap();
    assert_eq!(current.version, version(2));
    let first = repository
        .get_master_version(&key, version(1))
        .await
        .unwrap()
        .unwrap();
    let MasterDefinition::LimitAcknowledgements(first) = &first.definition else {
        panic!("not acknowledgements")
    };
    assert_eq!(first.acknowledgements.len(), 1);
    assert_eq!(
        repository
            .list_masters(MasterKind::LimitAcknowledgements, None, 10)
            .await
            .unwrap(),
        vec![current]
    );
    assert!(repository
        .list_masters(MasterKind::LimitSet, None, 10)
        .await
        .unwrap()
        .is_empty());
}

fn benchmark_set(id: &str, securities: &[(&str, &str, u64)]) -> MasterChange {
    use convex_ports::level_pricing::{BenchmarkSecurity, BenchmarkSetDefinition};
    MasterChange {
        expected_version: None,
        definition: MasterDefinition::BenchmarkSet(Box::new(BenchmarkSetDefinition {
            benchmark_set_id: ReferenceDataId::new(id).unwrap(),
            currency: convex_core::Currency::USD,
            securities: securities
                .iter()
                .map(|(tenor, instrument, v)| BenchmarkSecurity {
                    tenor: (*tenor).into(),
                    instrument_id: InstrumentId::new(*instrument).unwrap(),
                    version: version(*v),
                })
                .collect(),
            effective: EffectiveInterval {
                from: time("2025-01-01T00:00:00Z"),
                until: None,
            },
            provenance: ReferenceProvenance {
                source: SourceId::new("desk").unwrap(),
                evidence_reference: "conformance".into(),
            },
        })),
    }
}

fn pricing_rule(
    instrument: &str,
    method: convex_ports::level_pricing::PricingMethod,
    set: Option<&str>,
) -> MasterChange {
    MasterChange {
        expected_version: None,
        definition: MasterDefinition::PricingRule(Box::new(
            convex_ports::level_pricing::PricingRuleDefinition {
                instrument_id: InstrumentId::new(instrument).unwrap(),
                method,
                benchmark_set_id: set.map(|s| ReferenceDataId::new(s).unwrap()),
                tenor_basis: Default::default(),
                width: None,
                effective: EffectiveInterval {
                    from: time("2025-01-01T00:00:00Z"),
                    until: None,
                },
                provenance: ReferenceProvenance {
                    source: SourceId::new("desk").unwrap(),
                    evidence_reference: "conformance".into(),
                },
            },
        )),
    }
}

/// Pricing rules and benchmark sets: they commit only against the bonds and sets
/// they name, a roll is one commit to the set, and each bound refuses with its type.
pub async fn pricing_rules_and_benchmark_sets_link_to_stored_bonds(
    repository: Arc<dyn ReferenceRepository>,
) {
    use convex_core::types::{WidthSchedule, MAX_SIZE_BUCKETS};
    use convex_ports::level_pricing::{PricingMethod, MAX_BENCHMARK_SECURITIES};
    use convex_ports::reference_data::BondType;
    use serde_json::json;
    seed(&repository, "CORP-1").await;
    // A zero is stored and priced, but quoted only by price.
    let mut zero = bond("ZERO-1");
    zero.bond_type = BondType::ZeroCoupon;
    zero.coupon_rate = None;
    // A government bullet in another currency than the set's.
    let mut bund = treasury("BUND-10Y");
    bund.currency = convex_core::Currency::EUR;
    let at = time("2025-01-02T00:00:00Z");
    let creates = [
        treasury("UST-10Y"),
        treasury("UST-10Y-NEW"),
        zero,
        bund,
        callable("CALL-1", CallStyle::Bermudan),
        callable("CALL-AM", CallStyle::American),
    ]
    .into_iter()
    .map(|bond| ReferenceChange::Create {
        bond: Box::new(bond),
    })
    .collect();
    repository
        .commit(&command("rules-bonds", creates, vec![]), at)
        .await
        .unwrap();
    let spread = || PricingMethod::BenchmarkSpread {
        tenor: "10Y".into(),
    };
    let refused = |key: &'static str, change: MasterChange| {
        let repository = repository.clone();
        async move {
            let outcome = repository
                .commit(&command(key, vec![], vec![change]), at)
                .await;
            assert!(
                matches!(outcome, Err(ReferenceError::InvalidInput(_))),
                "{key}: {outcome:?}"
            );
        }
    };
    // A rule names a set that exists, or one committed with it.
    refused(
        "rules-no-set",
        pricing_rule("CORP-1", spread(), Some("UST-OTR")),
    )
    .await;
    repository
        .commit(
            &command(
                "rules-seed",
                vec![],
                vec![
                    benchmark_set("UST-OTR", &[("10Y", "UST-10Y", 1)]),
                    pricing_rule("CORP-1", spread(), Some("UST-OTR")),
                ],
            ),
            at,
        )
        .await
        .unwrap();
    // A roll is one commit to the set; the rule is unchanged.
    let mut roll = benchmark_set("UST-OTR", &[("10Y", "UST-10Y-NEW", 1)]);
    roll.expected_version = Some(version(1));
    repository
        .commit(&command("rules-roll", vec![], vec![roll]), at)
        .await
        .unwrap();
    let set = repository
        .get_master(&MasterKey::BenchmarkSet(
            ReferenceDataId::new("UST-OTR").unwrap(),
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(set.version, version(2));
    let rules = repository
        .list_masters(MasterKind::PricingRule, None, 10)
        .await
        .unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(
        rules[0].definition.key(),
        MasterKey::PricingRule(InstrumentId::new("CORP-1").unwrap())
    );

    // A set holds only stored government bullets, at the versions it pins.
    refused(
        "sets-corporate",
        benchmark_set("SET-C", &[("10Y", "CORP-1", 1)]),
    )
    .await;
    refused(
        "sets-currency",
        benchmark_set("SET-U", &[("10Y", "BUND-10Y", 1)]),
    )
    .await;
    refused(
        "sets-missing",
        benchmark_set("SET-M", &[("10Y", "UST-10Y", 2)]),
    )
    .await;
    refused(
        "sets-tenors",
        benchmark_set("SET-L", &[("1Y", "UST-10Y", 1), ("12M", "UST-10Y-NEW", 1)]),
    )
    .await;
    refused(
        "sets-tenor-text",
        benchmark_set("SET-T", &[("10y", "UST-10Y", 1)]),
    )
    .await;
    refused("sets-empty", benchmark_set("SET-E", &[])).await;
    let many: Vec<_> = (0..=MAX_BENCHMARK_SECURITIES)
        .map(|n| (format!("{}M", n + 1), format!("UST-{n}")))
        .collect();
    let many: Vec<_> = many
        .iter()
        .map(|(tenor, id)| (tenor.as_str(), id.as_str(), 1))
        .collect();
    assert_eq!(
        repository
            .commit(
                &command("sets-many", vec![], vec![benchmark_set("SET-X", &many)]),
                at
            )
            .await
            .err(),
        Some(ReferenceError::InvalidInput(
            "a benchmark set holds at most 32 securities"
        ))
    );

    // A rule names a stored bond, and a level only on a fixed bullet.
    refused(
        "rules-missing-bond",
        pricing_rule("NONE", PricingMethod::Yield {}, None),
    )
    .await;
    refused(
        "rules-zero",
        pricing_rule("ZERO-1", PricingMethod::ZSpread {}, None),
    )
    .await;
    refused(
        "rules-zero-set",
        pricing_rule("ZERO-1", PricingMethod::Price {}, Some("UST-OTR")),
    )
    .await;
    refused("rules-unnamed-set", pricing_rule("UST-10Y", spread(), None)).await;

    // A callable valued on its workouts is quoted by price or by its yield to worst, never
    // by a spread or against a set; an American callable only by price.
    refused(
        "rules-callable-spread",
        pricing_rule("CALL-1", PricingMethod::ZSpread {}, None),
    )
    .await;
    refused(
        "rules-callable-set",
        pricing_rule("CALL-1", PricingMethod::Yield {}, Some("UST-OTR")),
    )
    .await;
    refused(
        "rules-american-yield",
        pricing_rule("CALL-AM", PricingMethod::Yield {}, None),
    )
    .await;
    for (key, instrument, method) in [
        ("rules-callable-yield", "CALL-1", PricingMethod::Yield {}),
        ("rules-american-price", "CALL-AM", PricingMethod::Price {}),
    ] {
        repository
            .commit(
                &command(key, vec![], vec![pricing_rule(instrument, method, None)]),
                at,
            )
            .await
            .unwrap();
    }

    // A width is in a unit the method quotes, with at most 16 buckets.
    let width = |unit: &str, buckets: usize| -> WidthSchedule {
        let buckets: Vec<_> = (1..buckets)
            .map(|n| json!({"max_face": format!("{n}000000"), "width": "1"}))
            .chain([json!({"width": "1"})])
            .collect();
        serde_json::from_value(json!({"unit": unit, "buckets": buckets})).unwrap()
    };
    let with_width = |mut change: MasterChange, schedule: WidthSchedule| {
        if let MasterDefinition::PricingRule(rule) = &mut change.definition {
            rule.width = Some(schedule);
        }
        change
    };
    let zero_price = || pricing_rule("ZERO-1", PricingMethod::Price {}, None);
    refused(
        "rules-width-unit",
        with_width(zero_price(), width("basis_points", 1)),
    )
    .await;
    assert_eq!(
        repository
            .commit(
                &command(
                    "rules-width-many",
                    vec![],
                    vec![with_width(
                        zero_price(),
                        width("thirty_seconds", MAX_SIZE_BUCKETS + 1)
                    )],
                ),
                at
            )
            .await
            .err(),
        Some(ReferenceError::InvalidInput(
            "a width schedule holds at most 16 size buckets"
        ))
    );
    // A zero is quoted two-way by price, so it takes a width in 32nds.
    repository
        .commit(
            &command(
                "rules-zero-price",
                vec![],
                vec![with_width(
                    zero_price(),
                    width("thirty_seconds", MAX_SIZE_BUCKETS),
                )],
            ),
            at,
        )
        .await
        .unwrap();
    for key in [
        "SET-C", "SET-U", "SET-M", "SET-L", "SET-T", "SET-E", "SET-X",
    ] {
        assert!(repository
            .get_master(&MasterKey::BenchmarkSet(ReferenceDataId::new(key).unwrap()))
            .await
            .unwrap()
            .is_none());
    }
}

/// A SOFR calendar, rate index and two-leg OIS convention, then a 5Y OIS observable on
/// them and its binding to one source.
fn rates_resources(effective: EffectiveInterval) -> Vec<MasterChange> {
    use convex_core::calendars::BusinessDayConvention;
    use convex_core::daycounts::DayCountConvention;
    use convex_core::types::Frequency;
    let provenance = || ReferenceProvenance {
        source: SourceId::new("fixture").unwrap(),
        evidence_reference: "fixture".into(),
    };
    let pin = |id: &str| ReferencePin {
        id: ReferenceDataId::new(id).unwrap(),
        version: version(1),
    };
    let leg = |rate: LegRate| LegConvention {
        rate,
        frequency: Frequency::Annual,
        day_count: DayCountConvention::Act360,
        business_day_convention: BusinessDayConvention::ModifiedFollowing,
        calendar_id: ReferenceDataId::new("USNY").unwrap(),
        payment_lag_business_days: 2,
        end_of_month: false,
        stub: BondStub::ShortFirst,
        notional: LegNotional::Constant,
    };
    let create = |definition: MasterDefinition| MasterChange {
        expected_version: None,
        definition,
    };
    vec![
        create(MasterDefinition::Calendar(std::sync::Arc::new(
            CalendarDefinition {
                calendar_id: ReferenceDataId::new("USNY").unwrap(),
                rules: CalendarRules::Compiled {
                    code: BondCalendar::Sifma,
                    rule_version: ModelId::new(SUPPORTED_BOND_CALENDAR_RULES).unwrap(),
                },
                coverage_from: BusinessDate::parse("1900-01-01").unwrap(),
                coverage_until: BusinessDate::parse("2100-12-31").unwrap(),
                effective,
                provenance: provenance(),
            },
        ))),
        create(MasterDefinition::RateIndex(Box::new(RateIndexDefinition {
            rate_index_id: ReferenceDataId::new("USD.SOFR").unwrap(),
            index_id: IndexId::new("USD.SOFR").unwrap(),
            currency: convex_core::Currency::USD,
            kind: RateIndexKind::Overnight,
            fixing_source: SourceId::new("official-fixings").unwrap(),
            calendar_id: ReferenceDataId::new("USNY").unwrap(),
            publication_lag_business_days: 1,
            publication_utc_seconds: 0,
            conventions: FloatingConventions::default(),
            effective,
            provenance: provenance(),
        }))),
        create(MasterDefinition::Convention(Box::new(
            ConventionDefinition {
                convention_id: ReferenceDataId::new("USD-SOFR-OIS").unwrap(),
                settings: ConventionSettings::Rates(RatesConvention {
                    spot_lag_business_days: 2,
                    legs: vec![
                        leg(LegRate::Fixed),
                        leg(LegRate::Floating {
                            rate_index: pin("USD.SOFR"),
                        }),
                    ],
                }),
                effective,
                provenance: provenance(),
            },
        ))),
        create(MasterDefinition::Observable(Box::new(ois_5y(effective)))),
        create(MasterDefinition::SourceBinding(Box::new(SourceBinding {
            market_data_key: MarketDataKey::new("ois:USD.SOFR:5Y").unwrap(),
            source: SourceId::new("rates-feed").unwrap(),
            external: ExternalIdentifier::Provider {
                namespace: SourceId::new("rates-feed").unwrap(),
                value: "SOFR-OIS-5Y".into(),
            },
            fields: ProviderFields {
                bid: Some(ProviderField::new("BID").unwrap()),
                ask: Some(ProviderField::new("ASK").unwrap()),
                mid: None,
            },
            scale: ExactDecimal::parse("0.01").unwrap(),
            effective,
            provenance: provenance(),
        }))),
    ]
}

use convex_ports::market_data_keys::*;

#[path = "inflation_resources.rs"]
mod inflation_resources;
use inflation_resources::{cpi_level, cpi_resources};

fn ois_5y(effective: EffectiveInterval) -> ObservableDefinition {
    ObservableDefinition {
        market_data_key: MarketDataKey::new("ois:USD.SOFR:5Y").unwrap(),
        kind: ObservableKind::Ois {
            rate_index_id: ReferenceDataId::new("USD.SOFR").unwrap(),
        },
        schedule: Some(ObservableSchedule::Spot {
            tenor: convex_core::ids::Tenor::Years(5),
        }),
        convention: Some(ReferencePin {
            id: ReferenceDataId::new("USD-SOFR-OIS").unwrap(),
            version: version(1),
        }),
        qualifier: None,
        unit: convex_ports::quote_event::QuoteUnit::DecimalRate,
        sides: SuppliedSides::BidAsk,
        effective,
        provenance: ReferenceProvenance {
            source: SourceId::new("fixture").unwrap(),
            evidence_reference: "fixture".into(),
        },
    }
}

/// Observables and bindings commit with the resources they name, list by kind, and end
/// from a bounded version; a missing or wrong resource refuses the whole command.
pub async fn observables_and_bindings_link_to_their_resources(
    repository: Arc<dyn ReferenceRepository>,
) {
    let at = time("2026-12-01T00:00:00Z");
    let effective = EffectiveInterval {
        from: time("2026-01-01T00:00:00Z"),
        until: None,
    };
    let refused = |key: &'static str, changes: Vec<MasterChange>| {
        let repository = repository.clone();
        async move {
            let outcome = repository.commit(&command(key, vec![], changes), at).await;
            assert!(
                matches!(outcome, Err(ReferenceError::InvalidInput(_))),
                "{key}: {outcome:?}"
            );
        }
    };
    let mut all = rates_resources(effective);
    // A binding needs its observable.
    refused("binding-alone", vec![all[4].clone()]).await;
    // An observable needs its rate index and its rates convention.
    refused("observable-alone", vec![all[3].clone()]).await;
    // A key that is not its definition's rendering.
    let mut misnamed = ois_5y(effective);
    misnamed.market_data_key = MarketDataKey::new("ois:USD.SOFR:10Y").unwrap();
    let mut changes = all[..3].to_vec();
    changes.push(MasterChange {
        expected_version: None,
        definition: MasterDefinition::Observable(Box::new(misnamed)),
    });
    refused("misnamed", changes).await;
    // A one-leg convention on a two-leg kind.
    let mut one_leg = all.clone();
    let MasterDefinition::Convention(convention) = &mut one_leg[2].definition else {
        unreachable!()
    };
    let ConventionSettings::Rates(rates) = &mut convention.settings else {
        unreachable!()
    };
    rates.legs.truncate(1);
    refused("one-leg", one_leg).await;
    // The whole set commits in one command.
    repository
        .commit(&command("rates-resources", vec![], all.clone()), at)
        .await
        .unwrap();
    let observables = repository
        .list_masters(MasterKind::Observable, None, 10)
        .await
        .unwrap();
    assert_eq!(observables.len(), 1);
    let key = MasterKey::SourceBinding(ObservationKey {
        market_data_key: MarketDataKey::new("ois:USD.SOFR:5Y").unwrap(),
        source: SourceId::new("rates-feed").unwrap(),
    });
    let in_force = lookup("2026-12-02T00:00:00Z", "2026-12-02T00:00:00Z");
    assert!(repository
        .get_master_at(&key, in_force)
        .await
        .unwrap()
        .is_some());
    // A bounded version ends the binding from its end.
    let MasterDefinition::SourceBinding(binding) = &mut all[4].definition else {
        unreachable!()
    };
    binding.effective.until = Some(time("2026-12-01T12:00:00Z"));
    let ended = MasterChange {
        expected_version: Some(version(1)),
        definition: all[4].definition.clone(),
    };
    repository
        .commit(&command("binding-ends", vec![], vec![ended]), at)
        .await
        .unwrap();
    assert!(repository
        .get_master_at(&key, in_force)
        .await
        .unwrap()
        .is_none());
}

/// €STR on a TARGET calendar, an FX convention and a cross-currency basis convention for
/// EURUSD, and on them an FX spot, a 1Y forward and a 5Y basis swap paying €STR plus the
/// spread against SOFR, whose notional resets to the FX forward. They follow the first three
/// of [`rates_resources`]: its calendar, SOFR and its OIS convention.
fn eurusd_resources(effective: EffectiveInterval) -> Vec<MasterChange> {
    use convex_core::calendars::BusinessDayConvention;
    use convex_core::daycounts::DayCountConvention;
    use convex_core::ids::{CurrencyPair, Tenor};
    use convex_core::types::Frequency;
    let provenance = || ReferenceProvenance {
        source: SourceId::new("fixture").unwrap(),
        evidence_reference: "fixture".into(),
    };
    let id = |id: &str| ReferenceDataId::new(id).unwrap();
    let pin = |text: &str| ReferencePin {
        id: id(text),
        version: version(1),
    };
    let create = |definition: MasterDefinition| MasterChange {
        expected_version: None,
        definition,
    };
    let leg = |index: &str, notional: LegNotional| LegConvention {
        rate: LegRate::Floating {
            rate_index: pin(index),
        },
        frequency: Frequency::Quarterly,
        day_count: DayCountConvention::Act360,
        business_day_convention: BusinessDayConvention::ModifiedFollowing,
        calendar_id: id("USNY"),
        payment_lag_business_days: 2,
        end_of_month: false,
        stub: BondStub::ShortFirst,
        notional,
    };
    let pair = CurrencyPair::eurusd;
    let observable = |kind: ObservableKind, schedule, convention: &str, unit| {
        let mut observable = ObservableDefinition {
            market_data_key: MarketDataKey::new("pending").unwrap(),
            kind,
            schedule,
            convention: Some(pin(convention)),
            qualifier: None,
            unit,
            sides: SuppliedSides::Mid,
            effective,
            provenance: provenance(),
        };
        observable.market_data_key =
            MarketDataKey::new(observable.canonical_key().unwrap()).unwrap();
        create(MasterDefinition::Observable(Box::new(observable)))
    };
    use convex_ports::quote_event::QuoteUnit;
    vec![
        create(MasterDefinition::Calendar(std::sync::Arc::new(
            CalendarDefinition {
                calendar_id: id("TARGET"),
                rules: CalendarRules::Compiled {
                    code: BondCalendar::Target2,
                    rule_version: ModelId::new(SUPPORTED_BOND_CALENDAR_RULES).unwrap(),
                },
                coverage_from: BusinessDate::parse("1900-01-01").unwrap(),
                coverage_until: BusinessDate::parse("2100-12-31").unwrap(),
                effective,
                provenance: provenance(),
            },
        ))),
        create(MasterDefinition::RateIndex(Box::new(RateIndexDefinition {
            rate_index_id: id("EUR.ESTR"),
            index_id: IndexId::new("EUR.ESTR").unwrap(),
            currency: convex_core::Currency::EUR,
            kind: RateIndexKind::Overnight,
            fixing_source: SourceId::new("official-fixings").unwrap(),
            calendar_id: id("TARGET"),
            publication_lag_business_days: 1,
            publication_utc_seconds: 0,
            conventions: FloatingConventions::default(),
            effective,
            provenance: provenance(),
        }))),
        create(MasterDefinition::Convention(Box::new(
            ConventionDefinition {
                convention_id: id("EURUSD-FX"),
                settings: ConventionSettings::Fx(FxConvention {
                    pair: pair(),
                    spot_lag_business_days: 2,
                    base_calendar_id: id("TARGET"),
                    quote_calendar_id: id("USNY"),
                    points_scale: 10_000,
                }),
                effective,
                provenance: provenance(),
            },
        ))),
        create(MasterDefinition::Convention(Box::new(
            ConventionDefinition {
                convention_id: id("EURUSD-XCCY"),
                settings: ConventionSettings::Rates(RatesConvention {
                    spot_lag_business_days: 2,
                    legs: vec![
                        leg("EUR.ESTR", LegNotional::Constant),
                        leg("USD.SOFR", LegNotional::ResetsToFxForward),
                    ],
                }),
                effective,
                provenance: provenance(),
            },
        ))),
        observable(
            ObservableKind::FxSpot { pair: pair() },
            None,
            "EURUSD-FX",
            QuoteUnit::ExchangeRate,
        ),
        observable(
            ObservableKind::FxSwapPoints { pair: pair() },
            Some(ObservableSchedule::Spot {
                tenor: Tenor::Years(1),
            }),
            "EURUSD-FX",
            QuoteUnit::ForwardPoints,
        ),
        observable(
            ObservableKind::CrossCurrencyBasis {
                pair: pair(),
                rate_index_id: id("EUR.ESTR"),
            },
            Some(ObservableSchedule::Spot {
                tenor: Tenor::Years(5),
            }),
            "EURUSD-XCCY",
            QuoteUnit::SpreadBasisPoints,
        ),
    ]
}

/// An FX spot or forward is dated by an FX convention of its own pair, on two stored
/// calendars. A
/// cross-currency basis swap's two floating legs pay its spread index and an index in its
/// pair's other currency, and only its convention resets a leg's notional. A wrong
/// convention refuses the whole command.
pub async fn fx_and_cross_currency_observables_link_to_their_conventions(
    repository: Arc<dyn ReferenceRepository>,
) {
    use convex_core::ids::CurrencyPair;
    let at = time("2026-12-01T00:00:00Z");
    let effective = EffectiveInterval {
        from: time("2026-01-01T00:00:00Z"),
        until: None,
    };
    let refused = |key, changes, reason| check_refused(&repository, at, key, changes, reason);
    let mut all = rates_resources(effective);
    all.truncate(3);
    all.extend(eurusd_resources(effective));
    // The FX convention, the cross-currency convention, the spot, the forward and the basis
    // swap.
    let (fx, cross_currency, spot, forward, basis) = (5, 6, 7, 8, 9);
    let pin = |text: &str| ReferencePin {
        id: ReferenceDataId::new(text).unwrap(),
        version: version(1),
    };
    let observable = |at: usize| match &all[at].definition {
        MasterDefinition::Observable(observable) => *observable.clone(),
        _ => unreachable!(),
    };
    let keyed = |mut observable: ObservableDefinition| {
        observable.market_data_key =
            MarketDataKey::new(observable.canonical_key().unwrap()).unwrap();
        MasterDefinition::Observable(Box::new(observable))
    };
    let replaced = |at: usize, definition: MasterDefinition| {
        let mut changes = all.clone();
        changes[at].definition = definition;
        changes
    };
    // An FX spot dated by a rates convention, and a basis swap by an FX convention.
    refused(
        "fx-on-rates",
        replaced(
            spot,
            keyed(ObservableDefinition {
                convention: Some(pin("USD-SOFR-OIS")),
                ..observable(spot)
            }),
        ),
        "an FX spot or forward's convention is an FX convention",
    )
    .await;
    refused(
        "basis-on-fx",
        replaced(
            basis,
            keyed(ObservableDefinition {
                convention: Some(pin("EURUSD-FX")),
                ..observable(basis)
            }),
        ),
        "an observable's convention is a rates convention",
    )
    .await;
    // A USD/JPY spot, and a USD/EUR forward, on the EUR/USD convention.
    let pair_rule = "an FX spot or forward's pair is its convention's";
    let usdjpy = ObservableDefinition {
        kind: ObservableKind::FxSpot {
            pair: CurrencyPair::usdjpy(),
        },
        ..observable(spot)
    };
    refused("fx-other-pair", replaced(spot, keyed(usdjpy)), pair_rule).await;
    let usdeur = ObservableDefinition {
        kind: ObservableKind::FxSwapPoints {
            pair: CurrencyPair::new(convex_core::Currency::USD, convex_core::Currency::EUR),
        },
        ..observable(forward)
    };
    refused(
        "fx-inverted-pair",
        replaced(forward, keyed(usdeur)),
        pair_rule,
    )
    .await;
    // An FX convention on a calendar nobody stored.
    let mut uncovered = all.clone();
    let MasterDefinition::Convention(convention) = &mut uncovered[fx].definition else {
        unreachable!()
    };
    let ConventionSettings::Fx(settings) = &mut convention.settings else {
        unreachable!()
    };
    settings.quote_calendar_id = ReferenceDataId::new("JPTO").unwrap();
    refused(
        "fx-calendar-missing",
        uncovered,
        "a calendar named by id is in force from the record's effective start",
    )
    .await;
    // Both legs paying the spread index, and legs outside the pair.
    let mut one_index = all.clone();
    let MasterDefinition::Convention(convention) = &mut one_index[cross_currency].definition else {
        unreachable!()
    };
    let ConventionSettings::Rates(rates) = &mut convention.settings else {
        unreachable!()
    };
    rates.legs[1].rate = rates.legs[0].rate.clone();
    rates.legs[1].notional = LegNotional::Constant;
    refused(
        "one-index",
        one_index,
        "one leg of a cross-currency basis swap pays its spread index",
    )
    .await;
    refused(
        "legs-outside-pair",
        replaced(
            basis,
            keyed(ObservableDefinition {
                kind: ObservableKind::CrossCurrencyBasis {
                    pair: CurrencyPair::gbpusd(),
                    rate_index_id: ReferenceDataId::new("EUR.ESTR").unwrap(),
                },
                ..observable(basis)
            }),
        ),
        "a cross-currency basis swap's legs pay an index in each of its pair's currencies",
    )
    .await;
    // Only a cross-currency basis swap resets a leg's notional.
    refused(
        "resetting-tenor-basis",
        replaced(
            basis,
            keyed(ObservableDefinition {
                kind: ObservableKind::TenorBasis {
                    rate_index_id: ReferenceDataId::new("USD.SOFR").unwrap(),
                    basis_rate_index_id: ReferenceDataId::new("EUR.ESTR").unwrap(),
                },
                ..observable(basis)
            }),
        ),
        "only a cross-currency basis swap's leg resets its notional",
    )
    .await;
    // The set commits, and so does a basis paid on the other leg's index.
    let mut changes = all.clone();
    changes.push(MasterChange {
        expected_version: None,
        definition: keyed(ObservableDefinition {
            kind: ObservableKind::CrossCurrencyBasis {
                pair: CurrencyPair::eurusd(),
                rate_index_id: ReferenceDataId::new("USD.SOFR").unwrap(),
            },
            ..observable(basis)
        }),
    });
    repository
        .commit(&command("eurusd-resources", vec![], changes), at)
        .await
        .unwrap();
    let observables = repository
        .list_masters(MasterKind::Observable, None, 10)
        .await
        .unwrap();
    assert_eq!(observables.len(), 4);
}

/// The September 2026 observable of `kind`, a SOFR future or its convexity.
fn sofr_future(kind: ObservableKind) -> ObservableDefinition {
    use convex_ports::quote_event::QuoteUnit;
    let (token, unit) = match kind {
        ObservableKind::FuturesConvexity { .. } => ("futures_convexity", QuoteUnit::DecimalRate),
        _ => ("ois_future", QuoteUnit::FuturePrice100MinusRate),
    };
    ObservableDefinition {
        market_data_key: MarketDataKey::new(format!("{token}:USD.SOFR:imm.2026-09")).unwrap(),
        kind,
        schedule: Some(ObservableSchedule::Imm {
            contract: convex_core::ids::YearMonth::new(2026, 9),
        }),
        convention: None,
        qualifier: None,
        unit,
        sides: SuppliedSides::Mid,
        effective: EffectiveInterval {
            from: time("2026-01-01T00:00:00Z"),
            until: None,
        },
        provenance: ReferenceProvenance {
            source: SourceId::new("fixture").unwrap(),
            evidence_reference: "fixture".into(),
        },
    }
}

/// The price of `futures_id`, a SOFR future.
fn sofr_price(futures_id: &str) -> ObservableKind {
    ObservableKind::OisFuture {
        rate_index_id: ReferenceDataId::new("USD.SOFR").unwrap(),
        futures_id: InstrumentId::new(futures_id).unwrap(),
    }
}

/// The convexity of `futures_id`, a SOFR future.
fn sofr_convexity(futures_id: &str) -> ObservableKind {
    ObservableKind::FuturesConvexity {
        rate_index_id: ReferenceDataId::new("USD.SOFR").unwrap(),
        futures_id: InstrumentId::new(futures_id).unwrap(),
    }
}

fn define_observable(expected: Option<u64>, definition: ObservableDefinition) -> MasterChange {
    MasterChange {
        expected_version: expected.map(version),
        definition: MasterDefinition::Observable(Box::new(definition)),
    }
}

type RateIndexChange = fn(&mut RateIndexDefinition);

/// A calendar and USD.SOFR, on the calendar the futures fixture's contracts accrue on, with
/// `change` made to the index.
fn sofr_index(change: RateIndexChange) -> Vec<MasterChange> {
    let mut resources = rates_resources(EffectiveInterval {
        from: time("2026-01-01T00:00:00Z"),
        until: None,
    });
    resources.truncate(2);
    let MasterDefinition::RateIndex(index) = &mut resources[1].definition else {
        unreachable!()
    };
    index.calendar_id = ReferenceDataId::new("CME-calendar-reference").unwrap();
    change(index);
    resources
}

/// A SOFR future's key renders its index and IMM month but not its listed contract, so a
/// later version keeps the contract; a second contract on that month takes a qualifier.
pub async fn an_observable_keeps_its_listed_contract(repository: Arc<dyn ReferenceRepository>) {
    let at = time("2026-12-01T00:00:00Z");
    repository.commit(&futures::command(), at).await.unwrap();
    let future = |futures_id: &str| sofr_future(sofr_price(futures_id));
    let mut changes = sofr_index(|_| ());
    changes.push(define_observable(None, future("CME-SR3U6")));
    repository
        .commit(&command("sofr-future", vec![], changes), at)
        .await
        .unwrap();
    let next = |futures_id: &str| define_observable(Some(1), future(futures_id));
    let outcome = repository
        .commit(
            &command("other-contract", vec![], vec![next("CME-ZNZ6")]),
            at,
        )
        .await;
    assert!(
        matches!(outcome, Err(ReferenceError::InvalidInput(_))),
        "{outcome:?}"
    );
    repository
        .commit(
            &command("same-contract", vec![], vec![next("CME-SR3U6")]),
            at,
        )
        .await
        .unwrap();
}

/// An overnight index future and its convexity commit only on a contract that settles on the
/// key's overnight index, over its month, in its currency and on its calendar, adjusting for
/// no convexity of its own; and neither they nor the contract state an end date. A curve's
/// node reads the convexity of the contract it quotes.
pub async fn an_overnight_future_fits_its_contract(repository: Arc<dyn ReferenceRepository>) {
    use convex_core::futures::{FuturesConvexityPolicy, FuturesSettlement};
    use convex_ports::futures_reference::FuturesDefinition;
    let at = time("2026-12-01T00:00:00Z");
    repository.commit(&futures::command(), at).await.unwrap();
    let refused = |key, changes, reason| check_refused(&repository, at, key, changes, reason);
    let price = || define_observable(None, sofr_future(sofr_price("CME-SR3U6")));
    let with_index = |change: MasterChange| [sofr_index(|_| ()), vec![change]].concat();

    let indices: [(&str, RateIndexChange, &'static str); 4] = [
        (
            "off-calendar",
            |sofr| sofr.calendar_id = ReferenceDataId::new("USNY").unwrap(),
            "a future's contract accrues on its index's calendar",
        ),
        (
            "other-currency",
            |sofr| sofr.currency = convex_core::Currency::EUR,
            "a future's contract is in its index's currency",
        ),
        (
            "other-index",
            |sofr| sofr.index_id = IndexId::new("USD.EFFR").unwrap(),
            "a future's contract settles on its key's index",
        ),
        (
            "term-index",
            |sofr| sofr.kind = RateIndexKind::Term,
            "an overnight index future's contract settles on an overnight rate index",
        ),
    ];
    for (key, change, reason) in indices {
        refused(key, [sofr_index(change), vec![price()]].concat(), reason).await;
    }

    let mut other_month = sofr_future(sofr_price("CME-SR3U6"));
    other_month.market_data_key = MarketDataKey::new("ois_future:USD.SOFR:imm.2026-12").unwrap();
    other_month.schedule = Some(ObservableSchedule::Imm {
        contract: convex_core::ids::YearMonth::new(2026, 12),
    });
    let ending = |kind| {
        let mut ending = sofr_future(kind);
        ending.effective.until = Some(time("2026-12-16T00:00:00Z"));
        ending
    };
    let no_end_date = "an overnight index future and its convexity have no end date";
    for (key, observable, reason) in [
        (
            "bond-future",
            sofr_future(sofr_price("CME-ZNZ6")),
            "an overnight index future's contract settles on an overnight rate index",
        ),
        (
            "no-contract",
            sofr_future(sofr_convexity("CME-SR3Z9")),
            "a future's listed contract is defined",
        ),
        (
            "other-month",
            other_month,
            "a future's contract is of its key's month",
        ),
        ("ending-price", ending(sofr_price("CME-SR3U6")), no_end_date),
        (
            "ending-convexity",
            ending(sofr_convexity("CME-SR3U6")),
            no_end_date,
        ),
    ] {
        refused(key, with_index(define_observable(None, observable)), reason).await;
    }

    // Contract `futures_id`, the fixture's changed by `change`.
    let contract = |futures_id: &str, change: fn(&mut FuturesDefinition)| {
        let fixture = futures::command().master_changes.into_iter();
        let mut future = fixture
            .filter_map(|change| match change.definition {
                MasterDefinition::Futures(future) => Some(future),
                _ => None,
            })
            .find(|future| future.contract.instrument_id.as_str() == "CME-SR3U6")
            .unwrap();
        future.contract.instrument_id = InstrumentId::new(futures_id).unwrap();
        future.contract.stamp.id = ReferenceDataId::new(futures_id).unwrap();
        change(&mut future);
        MasterChange {
            expected_version: None,
            definition: MasterDefinition::Futures(future),
        }
    };
    let ended = contract("ENDED", |future| {
        future.effective.until = Some(time("2026-12-16T00:00:00Z"));
    });
    let adjusted = contract("ADJUSTED", |future| {
        let FuturesSettlement::Rate { convexity, .. } = &mut future.contract.settlement else {
            unreachable!()
        };
        *convexity = FuturesConvexityPolicy::ZeroAssumption {
            evidence: "fixture".into(),
        };
    });
    for (key, listed, id, reason) in [
        (
            "ended-contract",
            ended,
            "ENDED",
            "a curve's futures contract has no end date",
        ),
        (
            "adjusted-contract",
            adjusted,
            "ADJUSTED",
            "a curve's future has no convexity adjustment in its contract",
        ),
    ] {
        let mut changes = with_index(define_observable(None, sofr_future(sofr_price(id))));
        changes.push(listed);
        refused(key, changes, reason).await;
    }
    // SR3 and SR1 of one month: the second key is qualified.
    let serial = |kind, key: &str| {
        let mut serial = sofr_future(kind);
        serial.market_data_key = MarketDataKey::new(key).unwrap();
        serial.qualifier = Some(ReferenceDataId::new("SR1").unwrap());
        define_observable(None, serial)
    };
    let mut keys = with_index(price());
    keys.extend([
        define_observable(None, sofr_future(sofr_convexity("CME-SR3U6"))),
        contract("CME-SR1U6", |_| ()),
        serial(
            sofr_price("CME-SR1U6"),
            "ois_future:USD.SOFR:imm.2026-09:SR1",
        ),
        serial(
            sofr_convexity("CME-SR1U6"),
            "futures_convexity:USD.SOFR:imm.2026-09:SR1",
        ),
    ]);
    repository
        .commit(&command("strip", vec![], keys), at)
        .await
        .unwrap();
    let curve = |convexity: &str| {
        let mut curve = zero_curve("D.OIS", &["ois_future:USD.SOFR:imm.2026-09"], &[]);
        curve.form = CurveForm::Calibrated;
        let node = &mut curve.nodes[0];
        node.date_rule = NodeDateRule::EndDate;
        node.tolerance = Some(ExactDecimal::parse("0.0000000001").unwrap());
        node.convexity = Some(NodeConvexity::Observed {
            market_data_key: MarketDataKey::new(convexity).unwrap(),
        });
        vec![define(None, curve)]
    };
    refused(
        "undefined-convexity",
        curve("futures_convexity:USD.SOFR:imm.2027-03"),
        "a node's key has an observable definition",
    )
    .await;
    for (key, convexity) in [
        (
            "other-contract",
            "futures_convexity:USD.SOFR:imm.2026-09:SR1",
        ),
        ("a-price", "ois_future:USD.SOFR:imm.2026-09"),
    ] {
        refused(
            key,
            curve(convexity),
            "a node's convexity is that of the contract it quotes",
        )
        .await;
    }
    let strip = curve("futures_convexity:USD.SOFR:imm.2026-09");
    repository
        .commit(&command("strip-curve", vec![], strip), at)
        .await
        .unwrap();
}

use convex_ports::curve_definition::*;

/// A curve value observable on `curve` at `years` of model time.
fn curve_value(curve: &str, measure: CurveValueMeasure, years: &str) -> MasterChange {
    let token = match measure {
        CurveValueMeasure::ZeroRate => "zero_rate",
        CurveValueMeasure::DiscountFactor => "discount_factor",
        CurveValueMeasure::SurvivalProbability => "survival_probability",
        CurveValueMeasure::ZeroSpread => "zero_spread",
    };
    MasterChange {
        expected_version: None,
        definition: MasterDefinition::Observable(Box::new(ObservableDefinition {
            market_data_key: MarketDataKey::new(format!(
                "curve_value:{curve}/{token}:t{}",
                ExactDecimal::parse(years).unwrap().decimal().normalize()
            ))
            .unwrap(),
            kind: ObservableKind::CurveValue {
                curve_id: CurveId::new(curve).unwrap(),
                measure,
            },
            schedule: Some(ObservableSchedule::ModelTime {
                years: ExactDecimal::parse(years).unwrap(),
            }),
            convention: None,
            qualifier: None,
            unit: match measure {
                CurveValueMeasure::DiscountFactor => {
                    convex_ports::quote_event::QuoteUnit::DiscountFactor
                }
                CurveValueMeasure::SurvivalProbability => {
                    convex_ports::quote_event::QuoteUnit::SurvivalProbability
                }
                _ => convex_ports::quote_event::QuoteUnit::DecimalRate,
            },
            sides: SuppliedSides::Mid,
            effective: EffectiveInterval {
                from: time("2026-01-01T00:00:00Z"),
                until: None,
            },
            provenance: ReferenceProvenance {
                source: SourceId::new("fixture").unwrap(),
                evidence_reference: "fixture".into(),
            },
        })),
    }
}

/// A zero-rate curve of supplied nodes on `keys`, depending on `depends_on`.
fn zero_curve(id: &str, keys: &[&str], depends_on: &[&str]) -> CurveDefinition {
    CurveDefinition {
        curve_id: CurveId::new(id).unwrap(),
        currency: convex_core::Currency::USD,
        construction: serde_json::json!({
            "role": {"kind": "Projection", "index_id": "USD.SOFR"},
            "time_basis": "Act365Fixed", "representation": {"ZeroRates": {"compounding": "Continuous"}},
            "interpolation": "Linear", "extrapolation": "None", "calibration": "Direct"}),
        form: CurveForm::Nodes,
        origin: None,
        nodes: keys
            .iter()
            .enumerate()
            .map(|(n, key)| NodeDefinition {
                label: ReferenceDataId::new(format!("N{n}")).unwrap(),
                market_data_key: MarketDataKey::new(*key).unwrap(),
                side: ObservationSide::Mid,
                date_rule: NodeDateRule::ModelTime,
                clash: None,
                convexity: None,
                declared_spread: None,
                tolerance: None,
                required: true,
            })
            .collect(),
        depends_on: depends_on
            .iter()
            .map(|id| CurveId::new(*id).unwrap())
            .collect(),
        effective: EffectiveInterval {
            from: time("2026-01-01T00:00:00Z"),
            until: None,
        },
        provenance: ReferenceProvenance {
            source: SourceId::new("fixture").unwrap(),
            evidence_reference: "fixture".into(),
        },
    }
}

fn define(expected: Option<u64>, definition: CurveDefinition) -> MasterChange {
    MasterChange {
        expected_version: expected.map(version),
        definition: MasterDefinition::CurveDefinition(Box::new(definition)),
    }
}

/// Curve `id`, equal to `base` as a discount curve.
fn discount_view(id: &str, base: &str) -> CurveDefinition {
    let mut view = zero_curve(id, &[], &[base]);
    view.form = CurveForm::DiscountEquivalent {
        base: CurveId::new(base).unwrap(),
    };
    view
}

/// Commit `changes` to `repository` at `at` under `key`, and check that they are refused for
/// `reason`.
async fn check_refused(
    repository: &Arc<dyn ReferenceRepository>,
    at: UtcTimestamp,
    key: &str,
    changes: Vec<MasterChange>,
    reason: &'static str,
) {
    let outcome = repository.commit(&command(key, vec![], changes), at).await;
    assert_eq!(
        outcome.map(|_| ()),
        Err(ReferenceError::InvalidInput(reason)),
        "{key}"
    );
}

fn group(id: &str, curves: &[&str]) -> MasterChange {
    linked_group(None, id, curves, &[])
}

/// Group `id` of `curves`, on the curves of the groups `depends_on`.
fn linked_group(
    expected: Option<u64>,
    id: &str,
    curves: &[&str],
    depends_on: &[&str],
) -> MasterChange {
    MasterChange {
        expected_version: expected.map(version),
        definition: MasterDefinition::CurveGroup(Box::new(CurveGroupDefinition {
            group_id: ReferenceDataId::new(id).unwrap(),
            curves: curves.iter().map(|id| CurveId::new(*id).unwrap()).collect(),
            depends_on: depends_on
                .iter()
                .map(|id| ReferenceDataId::new(*id).unwrap())
                .collect(),
            rebuild: Default::default(),
            effective: EffectiveInterval {
                from: time("2026-01-01T00:00:00Z"),
                until: None,
            },
            provenance: ReferenceProvenance {
                source: SourceId::new("fixture").unwrap(),
                evidence_reference: "fixture".into(),
            },
        })),
    }
}

/// Curve definitions commit only on keys their form reads, at dates their rules fit, and
/// on defined curves that never lead back to them; a group holds defined curves whose
/// dependencies are members.
pub async fn curve_definitions_link_to_keys_and_dependencies(
    repository: Arc<dyn ReferenceRepository>,
) {
    let at = time("2026-12-01T00:00:00Z");
    let refused = |key, changes, reason| check_refused(&repository, at, key, changes, reason);
    let effective = EffectiveInterval {
        from: time("2026-01-01T00:00:00Z"),
        until: None,
    };
    let mut keys = vec![
        curve_value("D.OIS", CurveValueMeasure::ZeroRate, "0"),
        curve_value("D.OIS", CurveValueMeasure::ZeroRate, "50"),
        curve_value("B.ACME", CurveValueMeasure::ZeroSpread, "50"),
    ];
    keys.extend(rates_resources(effective));
    repository
        .commit(&command("curve-keys", vec![], keys), at)
        .await
        .unwrap();
    let discount = || {
        zero_curve(
            "D.OIS",
            &[
                "curve_value:D.OIS/zero_rate:t0",
                "curve_value:D.OIS/zero_rate:t50",
            ],
            &[],
        )
    };
    // A node's key must be defined, of a kind the form reads, at a date its rule fits.
    refused(
        "unknown-key",
        vec![define(
            None,
            zero_curve("D.OIS", &["curve_value:D.OIS/zero_rate:t1"], &[]),
        )],
        "a node's key has an observable definition",
    )
    .await;
    refused(
        "wrong-kind",
        vec![define(None, zero_curve("D.OIS", &["ois:USD.SOFR:5Y"], &[]))],
        "a node's observable is a kind its curve's form reads",
    )
    .await;
    let mut end_date = discount();
    end_date.nodes[0].date_rule = NodeDateRule::EndDate;
    refused(
        "wrong-rule",
        vec![define(None, end_date)],
        "a node's date rule fits its observable: model time for a curve value, an end date for an instrument",
    )
    .await;
    let mut bid = discount();
    bid.nodes[0].side = ObservationSide::Bid;
    refused(
        "wrong-side",
        vec![define(None, bid)],
        "a node takes a side its observable consumes",
    )
    .await;
    let mut spread = zero_curve(
        "S.ACME",
        &["curve_value:B.ACME/zero_spread:t50"],
        &["D.OIS"],
    );
    spread.form = CurveForm::ZeroSpread {
        base: CurveId::new("D.OIS").unwrap(),
    };
    // A dependency must be defined, in this command or before it.
    refused(
        "undefined-dependency",
        vec![define(None, spread.clone())],
        "a curve depends on defined curves",
    )
    .await;
    // Two curves that depend on each other are refused in one command.
    refused(
        "cycle-in-command",
        vec![
            define(None, discount_view("D.OIS", "S.ACME")),
            define(None, spread.clone()),
        ],
        "a curve's dependencies never lead back to it",
    )
    .await;
    repository
        .commit(
            &command(
                "curves",
                vec![],
                vec![define(None, discount()), define(None, spread.clone())],
            ),
            at,
        )
        .await
        .unwrap();
    // A later version that closes a cycle through a stored definition is refused.
    refused(
        "cycle-through-stored",
        vec![define(Some(1), discount_view("D.OIS", "S.ACME"))],
        "a curve's dependencies never lead back to it",
    )
    .await;
    // A rate in another currency is refused.
    let mut euro = zero_curve("D.EUR", &["ois:USD.SOFR:5Y"], &[]);
    euro.form = CurveForm::Calibrated;
    euro.nodes[0].side = ObservationSide::Bid;
    euro.nodes[0].date_rule = NodeDateRule::EndDate;
    euro.nodes[0].tolerance = Some(ExactDecimal::parse("0.0000001").unwrap());
    let mut dollar = euro.clone();
    dollar.curve_id = CurveId::new("D.FIT").unwrap();
    euro.currency = convex_core::Currency::EUR;
    refused(
        "wrong-currency",
        vec![define(None, euro)],
        "a node's instrument is in its curve's currency",
    )
    .await;
    // A node's side is read from the observable as it stands: one a later version adds
    // is taken.
    dollar.nodes[0].side = ObservationSide::Mid;
    refused(
        "side-not-yet-consumed",
        vec![define(None, dollar.clone())],
        "a node takes a side its observable consumes",
    )
    .await;
    let mut widened = ois_5y(effective);
    widened.sides = SuppliedSides::BidAskMid;
    repository
        .commit(
            &command(
                "side-added",
                vec![],
                vec![
                    MasterChange {
                        expected_version: Some(version(1)),
                        definition: MasterDefinition::Observable(Box::new(widened)),
                    },
                    define(None, dollar),
                ],
            ),
            at,
        )
        .await
        .unwrap();
    // A group holds defined curves, and its curves depend only on members.
    refused(
        "undefined-member",
        vec![group("USD", &["D.OIS", "P.NONE"])],
        "a curve group holds defined curves",
    )
    .await;
    refused(
        "outside-dependency",
        vec![group("USD", &["S.ACME"])],
        "a group's curves depend only on its members and the curves of groups it names",
    )
    .await;
    // One capture fits every calibrated curve of a group, and holds 128 instruments.
    let calibrated = |id: &str| {
        let mut curve = zero_curve(id, &["ois:USD.SOFR:5Y"; 65], &[]);
        curve.form = CurveForm::Calibrated;
        for node in &mut curve.nodes {
            node.date_rule = NodeDateRule::EndDate;
            node.tolerance = Some(ExactDecimal::parse("0.0000001").unwrap());
        }
        define(None, curve)
    };
    refused(
        "too-many-instruments",
        vec![
            calibrated("F.ONE"),
            calibrated("F.TWO"),
            group("FITTED", &["F.ONE", "F.TWO"]),
        ],
        "a group's calibrated curves hold at most 128 nodes between them",
    )
    .await;
    repository
        .commit(
            &command("group", vec![], vec![group("USD", &["D.OIS", "S.ACME"])]),
            at,
        )
        .await
        .unwrap();
    assert_eq!(
        repository
            .list_masters(MasterKind::CurveDefinition, None, 10)
            .await
            .unwrap()
            .len(),
        3
    );
    let in_force = lookup("2026-12-02T00:00:00Z", "2026-12-02T00:00:00Z");
    let read = repository
        .get_master_at(
            &MasterKey::CurveGroup(ReferenceDataId::new("USD").unwrap()),
            in_force,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(read.definition, MasterDefinition::CurveGroup(ref g) if g.curves.len() == 2));
}

/// A group commits on other groups only where each is defined, none leads back to it, its
/// curves read each one it names and no curve of any other, and no two of them define one
/// curve. A market data set commits only with every group its groups depend on.
pub async fn curve_groups_link_to_the_groups_they_depend_on(
    repository: Arc<dyn ReferenceRepository>,
) {
    let at = time("2026-12-01T00:00:00Z");
    let refused = |key, changes, reason| check_refused(&repository, at, key, changes, reason);
    let nodes = ["curve_value:D.OIS/zero_rate:t50"];
    let mut fitted = zero_curve("D.FIT", &["ois:USD.SOFR:5Y"], &[]);
    fitted.form = CurveForm::Calibrated;
    fitted.nodes[0].side = ObservationSide::Bid;
    fitted.nodes[0].date_rule = NodeDateRule::EndDate;
    fitted.nodes[0].tolerance = Some(ExactDecimal::parse("0.0000001").unwrap());
    let mut curves = vec![curve_value("D.OIS", CurveValueMeasure::ZeroRate, "50")];
    curves.extend(rates_resources(EffectiveInterval {
        from: time("2026-01-01T00:00:00Z"),
        until: None,
    }));
    curves.extend([
        define(None, zero_curve("D.OIS", &nodes, &[])),
        define(None, zero_curve("D.GOV", &nodes, &[])),
        define(None, fitted),
        define(None, discount_view("D.CSA", "D.OIS")),
        define(None, discount_view("D.ACME", "D.CSA")),
        define(None, discount_view("D.FAR", "D.OIS")),
        define(None, discount_view("D.VIEW", "D.FIT")),
        group("OIS", &["D.OIS"]),
        group("FIT", &["D.FIT"]),
        linked_group(None, "CSA", &["D.CSA"], &["OIS"]),
    ]);
    repository
        .commit(&command("curves", vec![], curves), at)
        .await
        .unwrap();

    let once = "a curve group depends on fewer than 64 other groups, each named once";
    for (key, depends_on) in [("itself", ["ACME", "CSA"]), ("twice", ["CSA", "CSA"])] {
        let group = linked_group(None, "ACME", &["D.ACME"], &depends_on);
        refused(key, vec![group], once).await;
    }
    for (key, curve_id, depends_on, reason) in [
        (
            "undefined",
            "D.ACME",
            &["CSA", "NONE"][..],
            "a curve group depends on defined groups",
        ),
        // OIS is beneath CSA, and a group that reads it names it all the same.
        (
            "not-named",
            "D.FAR",
            &["CSA"],
            "a group's curves depend only on its members and the curves of groups it names",
        ),
        (
            "not-read",
            "D.ACME",
            &["CSA", "OIS"],
            "a curve group depends only on groups whose curves its own read",
        ),
        (
            "captured",
            "D.VIEW",
            &["FIT"],
            "a native curve depends on no curve another group's calibration capture holds",
        ),
    ] {
        let group = linked_group(None, "ABOVE", &[curve_id], depends_on);
        refused(key, vec![group], reason).await;
    }
    refused(
        "defined-twice",
        vec![linked_group(None, "ACME", &["D.ACME", "D.OIS"], &["CSA"])],
        "linked curve groups define each curve once",
    )
    .await;
    // Two that depend on each other, in one command and through a stored group.
    let cycle = "a curve group's dependencies never lead back to it";
    let looped = |id: &str| vec![linked_group(None, id, &["D.ACME"], &["CSA"])];
    let mut command_cycle = looped("LOOP");
    command_cycle.push(linked_group(Some(1), "CSA", &["D.CSA"], &["OIS", "LOOP"]));
    refused("cycle-in-command", command_cycle, cycle).await;
    repository
        .commit(&command("acme", vec![], looped("ACME")), at)
        .await
        .unwrap();
    refused(
        "cycle-through-stored",
        vec![linked_group(Some(1), "OIS", &["D.OIS"], &["ACME"])],
        cycle,
    )
    .await;

    let select = |group_ids: &[&str]| {
        let mut change = desk_close_set(None, SetPurpose::DeskClose);
        let MasterDefinition::MarketDataSet(set) = &mut change.definition else {
            unreachable!("a set's definition");
        };
        set.observations = group_ids
            .iter()
            .map(|id| {
                serde_json::from_value(serde_json::json!({"curve_group_id": id, "fallback":
                    {"sources": ["rates-feed"], "when_exhausted": "leave_missing"}}))
                .unwrap()
            })
            .collect();
        vec![change]
    };
    refused(
        "set-without-ois",
        select(&["ACME", "CSA"]),
        "a market data set selects every group its curve groups depend on",
    )
    .await;
    repository
        .commit(&command("set", vec![], select(&["ACME", "CSA", "OIS"])), at)
        .await
        .unwrap();

    // A curve changes without its groups being checked again, so CSA now reads one that no
    // group it names defines. A group on CSA is refused for that, and not for its own curves.
    let revised = define(Some(1), discount_view("D.CSA", "D.GOV"));
    repository
        .commit(&command("csa-on-gov", vec![], vec![revised]), at)
        .await
        .unwrap();
    refused(
        "beneath",
        vec![linked_group(None, "ABOVE", &["D.ACME"], &["CSA"])],
        "a curve group depends only on groups that can themselves be built",
    )
    .await;
}

/// A definition of 1,024 nodes, each on its own key, commits.
pub async fn the_largest_curve_definition_commits(repository: Arc<dyn ReferenceRepository>) {
    let at = time("2026-12-01T00:00:00Z");
    // Eighths of a year, so every node sits within the 150-year model horizon.
    let years: Vec<String> = (0..MAX_CURVE_NODES)
        .map(|n| format!("{}.{:03}", n / 8, n % 8 * 125))
        .collect();
    for (batch, chunk) in years.chunks(256).enumerate() {
        let keys = chunk
            .iter()
            .map(|years| curve_value("D.WIDE", CurveValueMeasure::ZeroRate, years))
            .collect();
        repository
            .commit(&command(&format!("wide-keys-{batch}"), vec![], keys), at)
            .await
            .unwrap();
    }
    let keys: Vec<String> = years
        .iter()
        .map(|years| {
            let years = ExactDecimal::parse(years).unwrap().decimal().normalize();
            format!("curve_value:D.WIDE/zero_rate:t{years}")
        })
        .collect();
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    repository
        .commit(
            &command(
                "wide-curve",
                vec![],
                vec![define(None, zero_curve("D.WIDE", &keys, &[]))],
            ),
            at,
        )
        .await
        .unwrap();
}

fn desk_close_set(expected: Option<u64>, purpose: SetPurpose) -> MasterChange {
    MasterChange {
        expected_version: expected.map(version),
        definition: MasterDefinition::MarketDataSet(Box::new(MarketDataSetDefinition {
            set_id: ReferenceDataId::new("DESK").unwrap(),
            purpose,
            cutoff_utc_seconds: 75_600,
            observations: Vec::new(),
            effective: EffectiveInterval {
                from: time("2026-01-01T00:00:00Z"),
                until: None,
            },
            provenance: ReferenceProvenance {
                source: SourceId::new("fixture").unwrap(),
                evidence_reference: "fixture".into(),
            },
        })),
    }
}

/// A desk mark of a bond's spread, in force from `from` until `until`.
fn mark(expected: Option<u64>, bond: &str, level: &str, from: &str, until: &str) -> MasterChange {
    MasterChange {
        expected_version: expected.map(version),
        definition: MasterDefinition::MarketOverride(Box::new(MarketOverride {
            set_id: ReferenceDataId::new("DESK").unwrap(),
            target: OverrideTarget::BondLevel {
                instrument_id: InstrumentId::new(bond).unwrap(),
            },
            value: QuoteValue {
                value: level.parse().unwrap(),
                unit: QuoteUnit::SpreadBasisPoints,
            },
            reason: OverrideReason::DeskMark,
            note: None,
            proposed_by: "trader".into(),
            approved_by: "trader".into(),
            proposal_version: None,
            effective: EffectiveInterval {
                from: time(from),
                until: Some(time(until)),
            },
            provenance: ReferenceProvenance {
                source: SourceId::new("fixture").unwrap(),
                evidence_reference: "fixture".into(),
            },
        })),
    }
}

/// An override needs its set and its bond, ends at its expiry, and stays ended when a later
/// version shortens it. Retention removes superseded marks and their receipts only.
pub async fn market_overrides_expire_and_prune(repository: Arc<dyn ReferenceRepository>) {
    let (start, end) = ("2026-12-01T09:00:00Z", "2026-12-04T21:00:00Z");
    let commit = |key: &'static str, changes: Vec<MasterChange>, at: &'static str| {
        let repository = repository.clone();
        async move {
            repository
                .commit(&command(key, vec![], changes), time(at))
                .await
        }
    };
    for (key, changes) in [
        ("no-set", vec![mark(None, "T-MARKED", "50", start, end)]),
        (
            "no-bond",
            vec![
                desk_close_set(None, SetPurpose::DeskClose),
                mark(None, "T-MARKED", "50", start, end),
            ],
        ),
        (
            "scenario",
            vec![
                desk_close_set(None, SetPurpose::Scenario),
                mark(None, "T-MARKED", "50", start, end),
            ],
        ),
    ] {
        let outcome = commit(key, changes, start).await;
        assert!(
            matches!(outcome, Err(ReferenceError::InvalidInput(_))),
            "{key}: {outcome:?}"
        );
    }
    seed(&repository, "T-MARKED").await;
    // The bond is stored now, so only the set's purpose refuses the mark.
    let control = vec![
        desk_close_set(None, SetPurpose::Control),
        mark(None, "T-MARKED", "50", start, end),
    ];
    assert_eq!(
        commit("control", control, start).await,
        Err(ReferenceError::InvalidInput(
            "the desk marks bonds' levels in its own sets"
        ))
    );
    let set = vec![desk_close_set(None, SetPurpose::DeskClose)];
    commit("the-set", set, start).await.unwrap();
    // A set keeps its purpose, so a desk's marks never become a control set's.
    let repurposed = commit(
        "repurposed",
        vec![desk_close_set(Some(1), SetPurpose::Control)],
        start,
    )
    .await;
    assert!(matches!(repurposed, Err(ReferenceError::InvalidInput(_))));

    let first = mark(None, "T-MARKED", "50", start, end);
    let key = first.definition.key();
    commit("first", vec![first], start).await.unwrap();
    let in_force = |at: &'static str| {
        let (repository, key) = (repository.clone(), key.clone());
        async move {
            repository
                .get_master_at(&key, lookup(at, "2026-12-09T00:00:00Z"))
                .await
                .unwrap()
                .is_some()
        }
    };
    assert!(in_force("2026-12-03T12:00:00Z").await);
    assert!(!in_force(end).await, "an override ends at its expiry");
    // Withdrawn on the 2nd, it stays withdrawn, though its first version ran to the 4th.
    let withdrawn = mark(Some(1), "T-MARKED", "50", start, "2026-12-02T09:00:00Z");
    commit("withdrawn", vec![withdrawn], "2026-12-02T09:00:00Z")
        .await
        .unwrap();
    assert!(!in_force("2026-12-03T12:00:00Z").await);

    // Two overrides of the same bond that the desk did not mark, the second in force.
    for (key, expected, level) in [("stale", 2, "51"), ("staler", 3, "52")] {
        let mut change = mark(Some(expected), "T-MARKED", level, start, end);
        let MasterDefinition::MarketOverride(held) = &mut change.definition else {
            unreachable!("a mark is an override");
        };
        held.reason = OverrideReason::StaleSource;
        commit(key, vec![change], "2026-12-02T10:00:00Z")
            .await
            .unwrap();
    }

    // Marks are kept for less time than other overrides, which have more to explain.
    let kept_since = |at| KeptSince {
        versions: time(at),
        receipts: time(at),
    };
    let retention = OverrideRetention {
        marks: kept_since("2026-12-03T00:00:00Z"),
        others: kept_since("2026-12-02T00:00:00Z"),
    };
    assert_eq!(
        repository.prune_overrides(retention).await.unwrap(),
        PrunedOverrides {
            versions: 2,
            receipts: 2
        }
    );
    assert_eq!(
        repository.prune_overrides(retention).await.unwrap(),
        PrunedOverrides::default()
    );
    let kept = repository.get_master(&key).await.unwrap().unwrap();
    assert_eq!(kept.version, version(4));
    for (superseded, is_kept) in [(1, false), (2, false), (3, true)] {
        let record = repository.get_master_version(&key, version(superseded));
        assert_eq!(record.await.unwrap().is_some(), is_kept, "{superseded}");
    }
    // A listing from a pruned version is refused, never started at the next one kept.
    let listed = repository.list_master_versions(&key, version(1), 10).await;
    assert_eq!(listed, Err(ReferenceError::Unavailable));
    let kept_versions = repository.list_master_versions(&key, version(3), 10);
    let kept_versions: Vec<_> = kept_versions
        .await
        .unwrap()
        .iter()
        .map(|r| r.version)
        .collect();
    assert_eq!(kept_versions, [version(3), version(4)]);
    // The marks' receipts go, and the other overrides' and the set's stay.
    for (key, is_kept) in [
        ("first", false),
        ("withdrawn", false),
        ("stale", true),
        ("the-set", true),
    ] {
        let receipt = repository.get_commit(&RequestId::new(key).unwrap()).await;
        assert_eq!(receipt.unwrap().is_some(), is_kept, "{key}");
    }
}

/// A set frozen for 1 December 2026, at 21:00 UTC.
fn frozen_set(expected: Option<u64>, set: &str, copied_from: Option<DatedSetPin>) -> MasterChange {
    MasterChange {
        expected_version: expected.map(version),
        definition: MasterDefinition::DatedMarketDataSet(Box::new(DatedMarketDataSet {
            set_id: ReferenceDataId::new(set).unwrap(),
            business_date: BusinessDate::parse("2026-12-01").unwrap(),
            image_id: SnapshotId::new(format!("sha256:{}", "0".repeat(64))).unwrap(),
            copied_from,
            frozen_by: Some("trader".into()),
            frozen_at: time("2026-12-01T21:00:00Z"),
            signed_off_by: None,
            corrects: None,
            effective: EffectiveInterval {
                from: time("2026-12-01T21:00:00Z"),
                until: None,
            },
            provenance: ReferenceProvenance {
                source: SourceId::new("fixture").unwrap(),
                evidence_reference: "fixture".into(),
            },
        })),
    }
}

/// A date's frozen set is a desk close's own values or a control set's copy of them, every
/// version stays readable, and a set selects the observations of groups that exist.
pub async fn a_set_is_frozen_by_date(repository: Arc<dyn ReferenceRepository>) {
    let at = "2026-12-01T21:00:00Z";
    let commit = |key: &'static str, changes: Vec<MasterChange>| {
        let repository = repository.clone();
        async move {
            repository
                .commit(&command(key, vec![], changes), time(at))
                .await
        }
    };
    let named = |set_id: &str, purpose| {
        let mut set = desk_close_set(None, purpose);
        let MasterDefinition::MarketDataSet(definition) = &mut set.definition else {
            unreachable!("a set's definition");
        };
        definition.set_id = ReferenceDataId::new(set_id).unwrap();
        set
    };
    let pin = |number: u64| DatedSetPin {
        set_id: ReferenceDataId::new("DESK").unwrap(),
        business_date: BusinessDate::parse("2026-12-01").unwrap(),
        version: version(number),
    };
    let sets = vec![
        desk_close_set(None, SetPurpose::DeskClose),
        named("IPV", SetPurpose::Control),
        named("SCENARIO", SetPurpose::Scenario),
    ];
    commit("sets", sets).await.unwrap();
    for (key, change) in [
        ("undefined", frozen_set(None, "NOWHERE", None)),
        ("scenario", frozen_set(None, "SCENARIO", None)),
        ("control-of-nothing", frozen_set(None, "IPV", None)),
        ("missing-original", frozen_set(None, "IPV", Some(pin(1)))),
        ("desk-copy", frozen_set(None, "DESK", Some(pin(1)))),
    ] {
        let outcome = commit(key, vec![change]).await;
        assert!(
            matches!(outcome, Err(ReferenceError::InvalidInput(_))),
            "{key}: {outcome:?}"
        );
    }
    commit("desk-close", vec![frozen_set(None, "DESK", None)])
        .await
        .unwrap();
    let control = vec![frozen_set(None, "IPV", Some(pin(1)))];
    commit("control", control).await.unwrap();
    commit("refrozen", vec![frozen_set(Some(1), "DESK", None)])
        .await
        .unwrap();
    // A sign-off signs the values already frozen, and no others.
    let signed = |expected: Option<u64>, image: &str| {
        let mut change = frozen_set(expected, "DESK", None);
        let MasterDefinition::DatedMarketDataSet(set) = &mut change.definition else {
            unreachable!("a frozen set");
        };
        set.image_id = SnapshotId::new(format!("sha256:{}", image.repeat(64))).unwrap();
        set.signed_off_by = Some("controller".into());
        vec![change]
    };
    assert_eq!(
        commit("signed-other-values", signed(Some(2), "1")).await,
        Err(ReferenceError::InvalidInput(
            "a sign-off changes nothing else about the frozen set it signs"
        ))
    );
    commit("signed", signed(Some(2), "0")).await.unwrap();
    let key = pin(1).master_key();
    assert_eq!(
        repository.get_master(&key).await.unwrap().unwrap().version,
        version(3)
    );
    let first = repository.get_master_version(&key, version(1)).await;
    assert!(first.unwrap().is_some());
    let dates = repository.list_masters(MasterKind::DatedMarketDataSet, None, 10);
    assert_eq!(dates.await.unwrap().len(), 2);

    // A book's close pins a stored version of a desk close.
    let close = |set_id: &str, version: u64| -> MasterChange {
        serde_json::from_value(serde_json::json!({
            "expected_version": null,
            "definition": {"kind": "book_close", "definition": {
                "book_id": "BOOK", "close_date": "2026-12-01", "basis": "desk_close",
                "taken_by": {"kind": "schedule"}, "book_version": 1, "currency": "USD",
                "settlement_date": "2026-12-02", "snapshot_ids": ["snapshot-1"],
                "market_data_set": {
                    "set_id": set_id, "business_date": "2026-12-01", "version": version,
                },
                "curve_versions": [],
                "positions": [{"instrument_id": "BOND", "quantity": "100", "unit": "face",
                    "value": {"status": "valued", "instrument_version": 1,
                              "clean_price_mid": "99.25", "accrued_interest": "0",
                              "risk": {"kind": "unpublished"}}}],
                "effective": {"from": at, "until": null},
                "provenance": {"source": "fixture", "evidence_reference": "fixture"},
            }},
        }))
        .unwrap()
    };
    for (key, change) in [
        ("unfrozen-pin", close("DESK", 4)),
        ("control-pin", close("IPV", 1)),
    ] {
        let outcome = commit(key, vec![change]).await;
        assert!(
            matches!(outcome, Err(ReferenceError::InvalidInput(_))),
            "{key}: {outcome:?}"
        );
    }
    commit("close", vec![close("DESK", 1)]).await.unwrap();

    let mut selecting = desk_close_set(Some(1), SetPurpose::DeskClose);
    let MasterDefinition::MarketDataSet(definition) = &mut selecting.definition else {
        unreachable!("a set's definition");
    };
    definition.observations = vec![ObservationSelector {
        curve_group_id: ReferenceDataId::new("NO-GROUP").unwrap(),
        fallback: FallbackPolicy {
            sources: vec![SourceId::new("rates-feed").unwrap()],
            when_exhausted: FallbackExhaustion::LeaveMissing,
        },
    }];
    assert_eq!(
        commit("no-group", vec![selecting]).await,
        Err(ReferenceError::InvalidInput(
            "a market data set's curve group is defined"
        ))
    );
}

/// A rule names an observable whose values arrive as observations, with an age limit of at
/// most a day; each selector has one rule, and a later version replaces it from its start.
pub async fn market_data_rules_select_observed_keys(repository: Arc<dyn ReferenceRepository>) {
    let at = time("2026-12-01T09:00:00Z");
    let rule = |expected, key: Option<&str>, max_age_ms, from: &str| MasterChange {
        expected_version: expected,
        definition: MasterDefinition::MarketDataRule(Box::new(MarketDataRule {
            selector: RuleSelector {
                market_data_key: key.map(|key| MarketDataKey::new(key).unwrap()),
                source: Some(SourceId::new("rates-feed").unwrap()),
            },
            max_age_ms,
            effective: EffectiveInterval {
                from: time(from),
                until: None,
            },
            provenance: ReferenceProvenance {
                source: SourceId::new("fixture").unwrap(),
                evidence_reference: "fixture".into(),
            },
        })),
    };
    let zero_rate = curve_value("D.OIS", CurveValueMeasure::ZeroRate, "5");
    let MasterDefinition::Observable(observed) = &zero_rate.definition else {
        unreachable!("a curve value is an observable");
    };
    let observed_key = observed.market_data_key.as_str().to_owned();
    let mut fixing = (**observed).clone();
    fixing.market_data_key = MarketDataKey::new("fixing:USD.SOFR").unwrap();
    fixing.kind = ObservableKind::Fixing {
        index_id: IndexId::new("USD.SOFR").unwrap(),
    };
    fixing.schedule = None;
    let mut resources = rates_resources(fixing.effective);
    resources.push(zero_rate.clone());
    resources.push(MasterChange {
        expected_version: None,
        definition: MasterDefinition::Observable(Box::new(fixing)),
    });
    let resources = command("rule-resources", vec![], resources);
    repository.commit(&resources, at).await.unwrap();
    let commit = |key: &'static str, change: MasterChange| {
        let repository = repository.clone();
        async move {
            let command = command(key, vec![], vec![change]);
            repository.commit(&command, at).await
        }
    };
    let from = "2026-01-01T00:00:00Z";
    for (key, change, reason) in [
        (
            "undefined",
            rule(None, Some("curve_value:D.OIS/zero_rate:t7"), 500, from),
            "a rule's observable is defined",
        ),
        (
            "fixing",
            rule(None, Some("fixing:USD.SOFR"), 500, from),
            "a rule applies to an observable whose values arrive as observations",
        ),
        (
            "too-old",
            rule(None, None, 86_400_001, from),
            "a rule's age limit is 1 to 86,400,000 milliseconds",
        ),
        (
            "no-age",
            rule(None, None, 0, from),
            "a rule's age limit is 1 to 86,400,000 milliseconds",
        ),
    ] {
        let outcome = commit(key, change).await;
        assert_eq!(outcome, Err(ReferenceError::InvalidInput(reason)), "{key}");
    }
    commit("source-rule", rule(None, None, 500, from))
        .await
        .unwrap();
    commit("key-rule", rule(None, Some(&observed_key), 250, from))
        .await
        .unwrap();
    // The selector is the rule's identity: a second rule for it is a conflict.
    let again = commit("source-rule-again", rule(None, None, 750, from)).await;
    assert!(
        matches!(again, Err(ReferenceError::Conflict(_))),
        "{again:?}"
    );
    let later = "2026-12-02T00:00:00Z";
    commit(
        "source-rule-later",
        rule(Some(version(1)), None, 750, later),
    )
    .await
    .unwrap();
    let key = MasterKey::MarketDataRule(RuleSelector {
        market_data_key: None,
        source: Some(SourceId::new("rates-feed").unwrap()),
    });
    let age_at = |as_of: &'static str| {
        let repository = repository.clone();
        let key = key.clone();
        async move {
            let lookup = lookup(as_of, "2026-12-01T09:00:00Z");
            match repository.get_master_at(&key, lookup).await.unwrap() {
                Some(MasterRecord {
                    definition: MasterDefinition::MarketDataRule(rule),
                    ..
                }) => rule.max_age_ms,
                other => panic!("{other:?}"),
            }
        }
    };
    assert_eq!(age_at("2026-12-01T12:00:00Z").await, 500);
    assert_eq!(age_at("2026-12-03T00:00:00Z").await, 750);
    let listed = repository.list_masters(MasterKind::MarketDataRule, None, 10);
    assert_eq!(listed.await.unwrap().len(), 2);
}

/// A shift is set only on a curve supplied as zero rates or spreads, and can still be ended
/// once its curve is supplied otherwise.
pub async fn only_a_curve_of_zero_rates_is_shifted(repository: Arc<dyn ReferenceRepository>) {
    let shift = |expected, until| {
        let mut change = mark(expected, "T-MARKED", "5", "2026-12-01T09:00:00Z", until);
        let MasterDefinition::MarketOverride(held) = &mut change.definition else {
            unreachable!("a mark is an override");
        };
        held.reason = OverrideReason::StaleSource;
        held.target = OverrideTarget::CurveShift {
            curve_id: CurveId::new("D.OIS").unwrap(),
        };
        change
    };
    let supplied_as = |expected, measure: &str| {
        let keys = ["0", "50"].map(|years| format!("curve_value:D.OIS/{measure}:t{years}"));
        define(expected, zero_curve("D.OIS", &[&keys[0], &keys[1]], &[]))
    };
    let at = time("2026-12-01T09:00:00Z");
    let mut resources = vec![desk_close_set(None, SetPurpose::DeskClose)];
    for measure in [
        CurveValueMeasure::ZeroRate,
        CurveValueMeasure::DiscountFactor,
    ] {
        resources.extend(["0", "50"].map(|years| curve_value("D.OIS", measure, years)));
    }
    let resources = command("shift-resources", vec![], resources);
    repository.commit(&resources, at).await.unwrap();

    let (sooner, later) = ("2026-12-02T21:00:00Z", "2026-12-04T21:00:00Z");
    for (key, change, is_accepted) in [
        ("factors", supplied_as(None, "discount_factor"), true),
        ("shifted-factors", shift(None, later), false),
        ("rates", supplied_as(Some(1), "zero_rate"), true),
        ("shifted-rates", shift(None, sooner), true),
        (
            "factors-again",
            supplied_as(Some(2), "discount_factor"),
            true,
        ),
        ("extended", shift(Some(1), later), false),
        ("ended", shift(Some(1), "2026-12-01T10:00:00Z"), true),
    ] {
        let command = command(key, vec![], vec![change]);
        match repository.commit(&command, at).await {
            Ok(_) => assert!(is_accepted, "{key}"),
            Err(refusal) => {
                let reason = "a shifted curve is supplied as zero rates or zero spreads";
                assert_eq!(refusal, ReferenceError::InvalidInput(reason), "{key}");
                assert!(!is_accepted, "{key}");
            }
        }
    }
}

/// An index's level and an inflation swap's convention name an index held, a swap is on its
/// convention's index, and a curve of them is in the index's currency. A month's level is
/// read from its publication, and a corrected one once it is known.
pub async fn inflation_records_link_to_their_index(repository: Arc<dyn ReferenceRepository>) {
    let at = time("2026-12-01T00:00:00Z");
    let mut rates = rates_resources(EffectiveInterval {
        from: time("2025-01-01T00:00:00Z"),
        until: None,
    });
    rates.truncate(3);
    let rates = command("calendar-and-ois", vec![], rates);
    repository.commit(&rates, at).await.unwrap();

    let mut all = cpi_resources("rates-feed", "interpolated");
    let place = |kind: &str| {
        let of_kind = |change: &serde_json::Value| change["definition"]["kind"] == kind;
        all.iter().position(of_kind).unwrap()
    };
    let (index, convention) = (place("inflation_index"), place("convention"));
    let (swap, curve) = (place("observable"), place("curve_definition"));
    let (october, september) = (all.len(), all.len() + 1);
    all.push(cpi_level(2026, 10, "330.250", "2026-11-13T13:30:00Z"));
    all.push(cpi_level(2026, 9, "330.000", "2026-10-14T12:30:00Z"));
    let all: Vec<MasterChange> = all
        .into_iter()
        .map(|change| serde_json::from_value(change).unwrap())
        .collect();
    for (key, change) in [("convention-alone", convention), ("level-alone", october)] {
        let error = refusal(&repository, key, vec![], vec![all[change].clone()], at).await;
        let reason = "missing pinned reference resource";
        assert_eq!(error, ReferenceError::InvalidInput(reason), "{key}");
    }
    let replaced = |place: usize, change: &dyn Fn(&mut serde_json::Value)| {
        let mut changes = all.clone();
        let mut definition = serde_json::to_value(&changes[place].definition).unwrap();
        change(&mut definition["definition"]);
        changes[place].definition = serde_json::from_value(definition).unwrap();
        changes
    };
    let rpi = replaced(index, &|index| index["index_id"] = "UK.RPI".into())[index].clone();
    let swap_on_rpi = replaced(swap, &|swap| {
        swap["market_data_key"] = "inflation_zc:UK.RPI:5Y".into();
        swap["kind"]["index_id"] = "UK.RPI".into();
    });
    for (key, changes, reason) in [
        (
            "swap-on-rates",
            replaced(swap, &|swap| {
                swap["convention"]["id"] = "USD-SOFR-OIS".into();
            }),
            "an inflation swap's convention is an inflation swap convention",
        ),
        (
            "swap-on-an-undefined-index",
            swap_on_rpi.clone(),
            "missing pinned reference resource",
        ),
        (
            "swap-on-another-index",
            [vec![rpi], swap_on_rpi].concat(),
            "an inflation swap's index is its convention's",
        ),
        (
            "swap-in-days",
            replaced(swap, &|swap| {
                swap["market_data_key"] = "inflation_zc:US.CPI:90D".into();
                swap["schedule"]["tenor"] = serde_json::json!({"Days": 90});
            }),
            "an inflation swap's tenor is in months or years",
        ),
        (
            "curve-in-euros",
            replaced(curve, &|curve| curve["currency"] = "EUR".into()),
            "a node's instrument is in its curve's currency",
        ),
    ] {
        let error = refusal(&repository, key, vec![], changes, at).await;
        assert_eq!(error, ReferenceError::InvalidInput(reason), "{key}");
    }

    repository
        .commit(&command("cpi", vec![], all.clone()), at)
        .await
        .unwrap();
    let kind = MasterKind::InflationIndexLevel;
    let listed = repository.list_masters(kind, None, 10).await.unwrap();
    let keys: Vec<_> = listed
        .iter()
        .map(|record| record.definition.key())
        .collect();
    assert_eq!(
        keys,
        [
            all[september].definition.key(),
            all[october].definition.key()
        ]
    );

    let level_key = all[october].definition.key();
    let read = |as_of: &'static str, known_at: &'static str| {
        let (repository, key) = (repository.clone(), level_key.clone());
        async move {
            let held = repository
                .get_master_at(&key, lookup(as_of, known_at))
                .await
                .unwrap();
            held.map(|record| record.version.get())
        }
    };
    let (before, after) = ("2026-11-13T13:29:59Z", "2026-11-13T13:30:00Z");
    assert_eq!(read(before, "2026-12-02T00:00:00Z").await, None);
    assert_eq!(read(after, "2026-12-02T00:00:00Z").await, Some(1));
    // A mistyped level is corrected from the same publication.
    let mut corrected = replaced(october, &|level| level["level"] = "330.260".into());
    let mut corrected = corrected.swap_remove(october);
    corrected.expected_version = Some(version(1));
    let correction = command("cpi-correction", vec![], vec![corrected]);
    let corrected_at = time("2026-12-03T00:00:00Z");
    repository.commit(&correction, corrected_at).await.unwrap();
    assert_eq!(read(after, "2026-12-02T00:00:00Z").await, Some(1));
    assert_eq!(read(after, "2026-12-04T00:00:00Z").await, Some(2));

    // A rebasing is a new version of the index, read from its start.
    let mut rebased = replaced(index, &|index| {
        index["base_period"] = "2025=100".into();
        index["effective"]["from"] = "2027-02-01T00:00:00Z".into();
    });
    let mut rebased = rebased.swap_remove(index);
    rebased.expected_version = Some(version(1));
    let rebasing = command("cpi-rebased", vec![], vec![rebased]);
    repository.commit(&rebasing, corrected_at).await.unwrap();
    for (as_of, base_period) in [
        ("2027-01-31T00:00:00Z", "1982-84=100"),
        ("2027-02-01T00:00:00Z", "2025=100"),
    ] {
        let held = repository
            .get_master_at(&all[index].definition.key(), lookup(as_of, as_of))
            .await
            .unwrap()
            .unwrap();
        let MasterDefinition::InflationIndex(held) = held.definition else {
            unreachable!()
        };
        assert_eq!(held.base_period, base_period);
    }
}

/// The commit's refusal reason, or a panic naming `key` when it committed.
async fn refusal(
    repository: &Arc<dyn ReferenceRepository>,
    key: &str,
    changes: Vec<ReferenceChange>,
    master_changes: Vec<MasterChange>,
    at: UtcTimestamp,
) -> ReferenceError {
    match repository
        .commit(&command(key, changes, master_changes), at)
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("{key} committed"),
    }
}

/// A calendar is revised, never ended, and a revision covers what it replaces; a new rate
/// index or rates leg names its calendar by id, in force from its own start; a bond reads a
/// compiled calendar.
pub async fn calendars_are_revised_open_ended_and_named_by_id(
    repository: Arc<dyn ReferenceRepository>,
) {
    let at = time("2026-12-01T00:00:00Z");
    let effective = EffectiveInterval {
        from: time("2026-01-01T00:00:00Z"),
        until: None,
    };
    let all = rates_resources(effective);
    let calendar = |change: &MasterChange| match &change.definition {
        MasterDefinition::Calendar(calendar) => calendar.as_ref().clone(),
        other => panic!("not a calendar: {other:?}"),
    };
    let with_calendar = |definition: CalendarDefinition, expected: Option<u64>| MasterChange {
        expected_version: expected.map(version),
        definition: MasterDefinition::Calendar(std::sync::Arc::new(definition)),
    };
    // A calendar version that ends.
    let mut ending = calendar(&all[0]);
    ending.effective.until = Some(time("2027-01-01T00:00:00Z"));
    assert_eq!(
        refusal(
            &repository,
            "calendar-ends",
            vec![],
            vec![with_calendar(ending, None)],
            at
        )
        .await,
        ReferenceError::InvalidInput(
            "a calendar version is open-ended: a calendar is revised, never ended"
        )
    );
    // An index that starts before its calendar does.
    let mut late = all[..2].to_vec();
    let mut later = calendar(&late[0]);
    later.effective.from = time("2026-06-01T00:00:00Z");
    late[0] = with_calendar(later, None);
    assert_eq!(
        refusal(&repository, "calendar-late", vec![], late, at).await,
        ReferenceError::InvalidInput(
            "a calendar named by id is in force from the record's effective start"
        )
    );
    // Calendar, index and convention in one command.
    repository
        .commit(&command("rates-calendars", vec![], all[..3].to_vec()), at)
        .await
        .unwrap();
    // A revision may not narrow coverage, directly or through a proposal.
    let mut narrower = calendar(&all[0]);
    narrower.coverage_until = BusinessDate::parse("2099-12-31").unwrap();
    let narrows = ReferenceError::InvalidInput(
        "a calendar revision covers every date the version it replaces covers",
    );
    assert_eq!(
        refusal(
            &repository,
            "calendar-narrows",
            vec![],
            vec![with_calendar(narrower.clone(), Some(1))],
            at
        )
        .await,
        narrows
    );
    let proposal = MasterChange {
        expected_version: None,
        definition: MasterDefinition::Proposal(Box::new(
            convex_ports::approval::ProposalDefinition {
                base_version: Some(version(1)),
                change: Box::new(MasterDefinition::Calendar(std::sync::Arc::new(narrower))),
                proposed_by: "writer-a".into(),
                closed: None,
                effective,
                provenance: proposal_provenance(),
            },
        )),
    };
    assert_eq!(
        refusal(&repository, "proposal-narrows", vec![], vec![proposal], at).await,
        narrows
    );
    let mut wider = calendar(&all[0]);
    wider.coverage_from = BusinessDate::parse("1850-01-01").unwrap();
    repository
        .commit(
            &command(
                "calendar-widens",
                vec![],
                vec![with_calendar(wider, Some(1))],
            ),
            at,
        )
        .await
        .unwrap();
    // A bond naming a stored holiday table reads it.
    let mut table_bond = bond("TABLE-BOND");
    let mut resources = reference_terms::resources(&table_bond);
    let terms = table_bond.contractual_terms.as_mut().unwrap();
    terms.calendar_id = ReferenceDataId::new("holiday-table").unwrap();
    let mut table = calendar(&resources[1]);
    table.calendar_id = terms.calendar_id.clone();
    table.rules = CalendarRules::Holidays {
        weekend_days: vec![Weekday::Saturday, Weekday::Sunday],
        holidays: vec![],
    };
    resources[1] = with_calendar(table.clone(), None);
    let recorded_at = time("2025-01-01T00:00:00Z");
    repository
        .commit(
            &command(
                "bond-table",
                vec![ReferenceChange::Create {
                    bond: Box::new(table_bond.clone()),
                }],
                resources,
            ),
            recorded_at,
        )
        .await
        .unwrap();
    let read = repository
        .for_valuation(
            &table_bond.instrument_id,
            ReferenceLookup {
                as_of: recorded_at,
                known_at: recorded_at,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        read.calendar.definition,
        MasterDefinition::Calendar(std::sync::Arc::new(table))
    );
}

/// One resource's versions list in order from any version, a page at a time, bounded as a
/// kind's listing is.
pub async fn a_resources_versions_list_in_order_from_any_version(
    repository: Arc<dyn ReferenceRepository>,
) {
    let at = time("2026-12-01T00:00:00Z");
    let all = rates_resources(EffectiveInterval {
        from: time("2026-01-01T00:00:00Z"),
        until: None,
    });
    repository
        .commit(&command("versions-first", vec![], all[..3].to_vec()), at)
        .await
        .unwrap();
    let MasterDefinition::Calendar(first) = &all[0].definition else {
        panic!("not a calendar: {:?}", all[0].definition);
    };
    let key = all[0].definition.key();
    // Each revision covers more dates, as a calendar revision must.
    for (expected, coverage_from) in [(1, "1850-01-01"), (2, "1849-01-01")] {
        let mut wider = first.as_ref().clone();
        wider.coverage_from = BusinessDate::parse(coverage_from).unwrap();
        let change = MasterChange {
            expected_version: Some(version(expected)),
            definition: MasterDefinition::Calendar(Arc::new(wider)),
        };
        let key = format!("versions-{expected}");
        repository
            .commit(&command(&key, vec![], vec![change]), at)
            .await
            .unwrap();
    }
    let listed =
        |from: u64, limit: usize| repository.list_master_versions(&key, version(from), limit);
    let versions = |page: &[MasterRecord]| page.iter().map(|r| r.version.get()).collect::<Vec<_>>();
    let all_versions = listed(1, 10).await.unwrap();
    assert_eq!(versions(&all_versions), [1, 2, 3]);
    for record in all_versions {
        let exact = repository.get_master_version(&key, record.version).await;
        assert_eq!(exact.unwrap(), Some(record));
    }
    assert_eq!(versions(&listed(2, 1).await.unwrap()), [2]);
    assert!(listed(4, 10).await.unwrap().is_empty());
    let unknown = MasterKey::Calendar(ReferenceDataId::new("no-such-calendar").unwrap());
    let unknown_versions = repository.list_master_versions(&unknown, version(1), 10);
    assert!(unknown_versions.await.unwrap().is_empty());
    for limit in [0, MAX_REFERENCE_PAGE + 1] {
        assert_eq!(
            listed(1, limit).await,
            Err(ReferenceError::InvalidInput("invalid master page size"))
        );
    }
}

fn proposal_provenance() -> ReferenceProvenance {
    ReferenceProvenance {
        source: SourceId::new("fixture").unwrap(),
        evidence_reference: "calendar-proposal".into(),
    }
}

/// A floating rate note on `rate_index_id`, version 1.
fn frn(id: &str, rate_index_id: &str) -> BondReferenceData {
    reference_terms::floating_note(bond(id), rate_index_id)
}

/// A SOFR index on `calendar_id` from `bond`'s effective start.
fn sofr_on(bond: &BondReferenceData, rate_index_id: &str, calendar_id: &str) -> MasterChange {
    MasterChange {
        expected_version: None,
        definition: MasterDefinition::RateIndex(Box::new(reference_terms::sofr_index(
            bond,
            rate_index_id,
            ReferenceDataId::new(calendar_id).unwrap(),
        ))),
    }
}

/// A floating rate note's index reads its calendar at the cutoff, as the bond reads its
/// own: an index on the bond's calendar reads the version the bond reads.
pub async fn a_floating_note_reads_its_index_calendar_at_the_cutoff(
    repository: Arc<dyn ReferenceRepository>,
) {
    let on_own = frn("FRN-OWN", "usd-sofr");
    let on_other = frn("FRN-OTHER", "usd-sofr-fixing");
    let own_id = on_own
        .contractual_terms
        .as_ref()
        .unwrap()
        .calendar_id
        .clone();
    let mut masters = reference_terms::resources(&on_own);
    let MasterDefinition::Calendar(own) = masters[1].definition.clone() else {
        panic!("no calendar");
    };
    let mut fixing = own.as_ref().clone();
    fixing.calendar_id = ReferenceDataId::new("fixing-calendar").unwrap();
    masters.push(MasterChange {
        expected_version: None,
        definition: MasterDefinition::Calendar(std::sync::Arc::new(fixing.clone())),
    });
    masters.push(sofr_on(&on_own, "usd-sofr", own_id.as_str()));
    masters.push(sofr_on(&on_other, "usd-sofr-fixing", "fixing-calendar"));
    repository
        .commit(
            &command(
                "floating-notes",
                [on_own.clone(), on_other.clone()]
                    .into_iter()
                    .map(|bond| ReferenceChange::Create {
                        bond: Box::new(bond),
                    })
                    .collect(),
                masters,
            ),
            time("2025-01-01T00:00:00Z"),
        )
        .await
        .unwrap();
    // Both calendars are revised.
    let revision = |calendar: &CalendarDefinition, expected: u64, from: UtcTimestamp| {
        let mut calendar = calendar.clone();
        calendar.coverage_from = BusinessDate::parse("1850-01-01").unwrap();
        calendar.effective.from = from;
        MasterChange {
            expected_version: Some(version(expected)),
            definition: MasterDefinition::Calendar(std::sync::Arc::new(calendar)),
        }
    };
    let revise = |key: &'static str, recorded_at: &'static str, changes: Vec<MasterChange>| {
        let repository = repository.clone();
        async move {
            repository
                .commit(&command(key, vec![], changes), time(recorded_at))
                .await
                .unwrap();
        }
    };
    let start = own.effective.from;
    let both = vec![revision(&own, 1, start), revision(&fixing, 1, start)];
    revise("calendars-revised", "2025-06-01T00:00:00Z", both).await;
    let read = |bond: &BondReferenceData, as_of: &str, known_at: &str| {
        let (repository, id) = (repository.clone(), bond.instrument_id.clone());
        let at = lookup(as_of, known_at);
        async move {
            let floating = repository.for_valuation(&id, at).await.unwrap().unwrap();
            let index = floating.floating.unwrap().calendar;
            if index.definition.key() == floating.calendar.definition.key() {
                assert_eq!(index, floating.calendar, "one calendar, one version");
            }
            index.version
        }
    };
    let now = "2026-10-02T15:00:00Z";
    assert_eq!(read(&on_own, now, now).await, version(2));
    assert_eq!(read(&on_other, now, now).await, version(2));
    // A version recorded after the cutoff is not read.
    let earlier = "2025-03-01T00:00:00Z";
    assert_eq!(read(&on_other, now, earlier).await, version(1));
    // A later-effective revision leaves earlier instants on the version before it.
    let later = revision(&fixing, 2, time("2026-06-01T00:00:00Z"));
    revise("later-revision", "2025-07-01T00:00:00Z", vec![later]).await;
    let spring = "2026-03-01T00:00:00Z";
    assert_eq!(read(&on_other, spring, spring).await, version(2));
    assert_eq!(read(&on_other, now, now).await, version(3));
    // A backdated correction replaces both from its own start.
    let backdated = revision(&fixing, 3, time("2026-01-01T00:00:00Z"));
    revise(
        "backdated-correction",
        "2025-08-01T00:00:00Z",
        vec![backdated],
    )
    .await;
    let winter = "2025-12-01T00:00:00Z";
    assert_eq!(read(&on_other, winter, winter).await, version(2));
    assert_eq!(read(&on_other, spring, spring).await, version(4));
    assert_eq!(read(&on_other, now, now).await, version(4));
}
