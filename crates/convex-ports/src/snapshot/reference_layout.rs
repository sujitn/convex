//! How a snapshot writes its references: each bond with its calendars in full, as schemas
//! 1–5 do, or each calendar once with every bond naming its calendars by pin, as schema 6
//! does. A stored holiday table can run to thousands of dates, and many bonds read one.

use std::collections::BTreeMap;

use convex_core::contracts::{ReferenceDataId, Version};
use serde::{Deserialize, Serialize};

use crate::level_pricing::ResolvedPricingRule;
use crate::reference_master::{
    MasterDefinition, MasterRecord, ReferencePin, ResolvedBondReference, ResolvedFloating,
};
use crate::reference_repository::ReferenceRecord;
use crate::TraitError;

use super::MAX_LIVE_SNAPSHOT_INSTRUMENTS;

/// How a snapshot's references are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReferenceLayout {
    /// Each bond with its calendars in full: schemas 1–5.
    Embedded,
    /// Each calendar once, and each bond naming its calendars by pin: schema 6.
    CalendarsOnce,
}

/// Schema 6's references as written: every calendar a bond reads, once, sorted by id and
/// version, then the bonds in their order.
#[derive(Serialize)]
pub(super) struct CalendarsOnce<'a> {
    calendars: Vec<&'a MasterRecord>,
    bonds: Vec<BondNamingCalendars<'a>>,
}

/// One bond as schema 6 writes it: its fields in their order, its calendars by pin.
#[derive(Serialize)]
struct BondNamingCalendars<'a> {
    record: &'a ReferenceRecord,
    issuer: &'a MasterRecord,
    calendar: ReferencePin,
    convention: &'a MasterRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    floating: Option<FloatingNamingCalendar<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pricing_rule: Option<&'a ResolvedPricingRule>,
}

#[derive(Serialize)]
struct FloatingNamingCalendar<'a> {
    index: &'a MasterRecord,
    calendar: ReferencePin,
}

impl<'a> CalendarsOnce<'a> {
    /// `records` with each calendar once. Two records of one calendar version that differ
    /// cannot be written.
    pub(super) fn of(records: &'a [ResolvedBondReference]) -> Result<Self, TraitError> {
        let mut calendars: BTreeMap<(&'a ReferenceDataId, Version), &'a MasterRecord> =
            BTreeMap::new();
        let mut pin = |record: &'a MasterRecord| {
            let MasterDefinition::Calendar(calendar) = &record.definition else {
                return Err(TraitError::InvalidInput(
                    "a reference's calendar is a calendar",
                ));
            };
            match calendars.insert((&calendar.calendar_id, record.version), record) {
                Some(held) if held != record => Err(TraitError::Conflict(
                    "different content for one reference revision",
                )),
                _ => Ok(ReferencePin {
                    id: calendar.calendar_id.clone(),
                    version: record.version,
                }),
            }
        };
        let mut bonds = Vec::with_capacity(records.len());
        for reference in records {
            let floating = match &reference.floating {
                Some(floating) => Some(FloatingNamingCalendar {
                    index: &floating.index,
                    calendar: pin(&floating.calendar)?,
                }),
                None => None,
            };
            bonds.push(BondNamingCalendars {
                record: &reference.record,
                issuer: &reference.issuer,
                calendar: pin(&reference.calendar)?,
                convention: &reference.convention,
                floating,
                pricing_rule: reference.pricing_rule.as_ref(),
            });
        }
        Ok(Self {
            calendars: calendars.into_values().collect(),
            bonds,
        })
    }
}

/// Schema 6's references as read.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CalendarsOnceWire {
    calendars: Vec<MasterRecord>,
    bonds: Vec<BondWire>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BondWire {
    record: ReferenceRecord,
    issuer: MasterRecord,
    calendar: ReferencePin,
    convention: MasterRecord,
    #[serde(default)]
    floating: Option<FloatingWire>,
    #[serde(default)]
    pricing_rule: Option<ResolvedPricingRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FloatingWire {
    index: MasterRecord,
    calendar: ReferencePin,
}

impl CalendarsOnceWire {
    /// The bonds with their calendars in place. The calendars are listed once each, sorted
    /// by id and version, and each is one a bond names, so the records write back to the
    /// same bytes. The bonds and each calendar are within their bounds before a calendar is
    /// put in place, so no section expands past what a snapshot can hold.
    pub(super) fn into_records(self) -> Result<Vec<ResolvedBondReference>, &'static str> {
        let Self { calendars, bonds } = self;
        if bonds.len() > MAX_LIVE_SNAPSHOT_INSTRUMENTS {
            return Err("a snapshot holds at most 4,096 bonds");
        }
        let keys = calendars
            .iter()
            .map(|record| match &record.definition {
                MasterDefinition::Calendar(calendar) => {
                    calendar
                        .validate()
                        .map_err(|_| "a snapshot's calendars are within their bounds")?;
                    Ok((&calendar.calendar_id, record.version))
                }
                _ => Err("a snapshot's calendars are calendars"),
            })
            .collect::<Result<Vec<_>, _>>()?;
        if !keys.is_sorted_by(|a, b| a < b) {
            return Err("a snapshot lists each calendar once, by id and version");
        }
        let mut named = vec![false; keys.len()];
        let mut calendar = |pin: &ReferencePin| {
            let position = keys
                .binary_search(&(&pin.id, pin.version))
                .map_err(|_| "a bond names a calendar the snapshot lists")?;
            named[position] = true;
            Ok::<_, &'static str>(calendars[position].clone())
        };
        let mut records = Vec::with_capacity(bonds.len());
        for bond in bonds {
            let floating = match bond.floating {
                Some(floating) => Some(ResolvedFloating {
                    index: floating.index,
                    calendar: calendar(&floating.calendar)?,
                }),
                None => None,
            };
            records.push(ResolvedBondReference {
                record: bond.record,
                issuer: bond.issuer,
                calendar: calendar(&bond.calendar)?,
                convention: bond.convention,
                floating,
                pricing_rule: bond.pricing_rule,
            });
        }
        if named.contains(&false) {
            return Err("a snapshot lists only the calendars its bonds name");
        }
        Ok(records)
    }
}
