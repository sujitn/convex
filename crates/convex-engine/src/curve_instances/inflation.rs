//! Inflation curve instances: an index's published levels, as in force when they were read,
//! and dated zero-coupon inflation swaps. Nothing is estimated: a swap that starts on a month
//! with no level is refused by the library, which names the month.

use convex_core::contracts::{CurveId, DataQuality, InputVersion, UtcTimestamp, Version};
use convex_core::ids::{Tenor, YearMonth};
use convex_core::Date;
use convex_curves::contracts::{
    build_curve_set, CurvePoint, CurveQuery, CurveRecipe, CurveSet, CurveSource, IndexObservation,
    IndexReading as LibraryReading, PublishedIndexLevel, ZeroCouponInflationSwapHelper,
};
use convex_ports::curve_definition::CurveDefinition;
use convex_ports::inflation_reference::{
    IndexReading, InflationIndexLevel, InflationIndexMonth, InflationSwapConvention,
};
use convex_ports::market_data_keys::{ObservableDefinition, ObservableSchedule};
use convex_ports::reference_master::{MasterDefinition, MasterKey, MasterRecord};
use serde::Serialize;

use super::dates::InstrumentDates;
use super::{
    binary64, dates, drop_clashes, input_version, tolerance, CurveInstanceError, CurveInstances,
    InstanceRequest, ResolvedNode, NO_VALUE,
};
use crate::snapshot::as_of_date;

/// The published levels an inflation curve starting on `reference_date` may read under
/// `convention`, at the cutoff `as_of`, in month order: from the first month a swap can
/// start on, to the last that has ended.
pub(crate) fn level_keys(
    convention: &InflationSwapConvention,
    reference_date: Date,
    as_of: UtcTimestamp,
) -> impl Iterator<Item = MasterKey> + '_ {
    let lag_months = i64::from(convention.observation_lag_months);
    let first = YearMonth::of(reference_date).plus_months(-lag_months);
    let ended = YearMonth::of(as_of_date(as_of)).months_since(first);
    (0..ended).map(move |months| {
        MasterKey::InflationIndexLevel(InflationIndexMonth {
            index_id: convention.index_id.clone(),
            month: first.plus_months(months),
        })
    })
}

/// The reference records an inflation curve reads: its swaps' convention, and its index and
/// the index's published levels, each at the version in force.
pub(super) struct InflationReferences<'a> {
    convention: &'a InflationSwapConvention,
    index_version: Version,
    /// In month order.
    levels: Vec<(Version, &'a InflationIndexLevel)>,
    /// The latest month whose level was due by the cutoff.
    latest_due_month: YearMonth,
}

impl<'a> InflationReferences<'a> {
    /// What the inflation curve `definition` reads, with a value at each of `nodes`.
    pub(super) fn read(
        definition: &CurveDefinition,
        nodes: &[ResolvedNode<'_>],
        request: InstanceRequest<'a>,
    ) -> Result<Self, CurveInstanceError> {
        // Its nodes share one convention, so the first's is every one's.
        let first = nodes.first().ok_or(CurveInstanceError::Invalid(NO_VALUE))?;
        let convention = dates::inflation_swap_convention(first.observable, request)?;
        let index_key = MasterKey::InflationIndex(convention.index_id.clone());
        let Some(MasterRecord {
            version: index_version,
            definition: MasterDefinition::InflationIndex(index),
            ..
        }) = request.in_force(&index_key)
        else {
            return Err(CurveInstanceError::Invalid(
                "an inflation curve's index is in force when it is built",
            ));
        };
        if index.currency != definition.currency {
            return Err(CurveInstanceError::Invalid(
                "an inflation index is in its curve's currency",
            ));
        }
        let mut levels = Vec::new();
        for key in level_keys(convention, request.reference_date, request.as_of) {
            let Some(MasterRecord {
                version,
                definition: MasterDefinition::InflationIndexLevel(level),
                ..
            }) = request.in_force(&key)
            else {
                continue;
            };
            if level.effective.from > request.as_of {
                return Err(CurveInstanceError::Invalid(
                    "a build reads no value later than its instant",
                ));
            }
            if level.base_period != index.base_period {
                return Err(CurveInstanceError::MixedBasePeriods {
                    index_id: level.index_id.clone(),
                    month: level.month,
                    base_period: level.base_period.clone(),
                    index_base_period: index.base_period.clone(),
                });
            }
            levels.push((*version, level.as_ref()));
        }
        Ok(Self {
            convention,
            index_version: *index_version,
            levels,
            latest_due_month: index.latest_due_month(as_of_date(request.as_of)),
        })
    }

    /// When the latest of the levels was published, and their quality; none where there are
    /// no levels. They are indicative where the latest one due is not held, since the
    /// projection then starts from an earlier month than it should. A month never published
    /// lowers nothing once a later one is.
    pub(super) fn latest(&self) -> Option<(UtcTimestamp, DataQuality)> {
        let last_month = self.levels.last()?.1.month;
        let published_at = self
            .levels
            .iter()
            .map(|(_, level)| level.effective.from)
            .max()?;
        let quality = if last_month < self.latest_due_month {
            DataQuality::Indicative
        } else {
            DataQuality::Valid
        };
        Some((published_at, quality))
    }

    /// The index and each level, at the version read.
    pub(super) fn input_versions(&self) -> Result<Vec<InputVersion>, CurveInstanceError> {
        let index_id = self.convention.index_id.as_str();
        let index = input_version("inflation_index", index_id, self.index_version);
        let levels = self.levels.iter().map(|(version, level)| {
            input_version(
                "inflation_index_level",
                &level.index_month().input_id(),
                *version,
            )
        });
        std::iter::once(index).chain(levels).collect()
    }

    /// The library source of the levels and `nodes`' swaps under the curve's
    /// `seasonal_factors`, from those of `nodes` the clash policies keep, once each sits at its
    /// swap's maturity.
    pub(super) fn source(
        &self,
        seasonal_factors: Option<[f64; 12]>,
        nodes: &mut [ResolvedNode<'_>],
        request: InstanceRequest<'_>,
    ) -> Result<CurveSource, CurveInstanceError> {
        let calendar = dates::resolved_calendar(&self.convention.calendar_id, request)?;
        let spot = dates::spot_on(
            request.reference_date,
            self.convention.spot_lag_business_days,
            &calendar,
        )?;
        let mut swaps = Vec::with_capacity(nodes.len());
        for node in nodes.iter_mut() {
            let dates = inflation_swap_dates(node.observable, spot)?;
            node.pillar = Some(CurvePoint::Date(dates.end));
            swaps.push(ZeroCouponInflationSwapHelper {
                id: node.node.label.as_str().to_owned(),
                start_date: dates.start,
                maturity_date: dates.end,
                quote: node.quote()?,
                tolerance: tolerance(node.node)?,
            });
        }
        drop_clashes(nodes);
        let swaps = nodes.iter().zip(swaps);
        let kept = swaps.filter_map(|(node, swap)| node.is_kept.then_some(swap));
        let published_levels = self
            .levels
            .iter()
            .map(|(_, level)| {
                Ok(PublishedIndexLevel {
                    month: level.month,
                    level: binary64(level.level)?,
                })
            })
            .collect::<Result<_, CurveInstanceError>>()?;
        let source = CurveSource::ZeroCouponInflationSwaps {
            observation: IndexObservation {
                lag_months: self.convention.observation_lag_months,
                reading: match self.convention.index_reading {
                    IndexReading::Monthly => LibraryReading::Monthly,
                    IndexReading::Interpolated => LibraryReading::Interpolated,
                },
            },
            published_levels,
            seasonal_factors,
            swaps: kept.collect(),
        };
        Ok(source)
    }
}

/// An inflation swap's start and maturity: for a tenor, `spot` and the same day whole months
/// later, or that month's last where it has no such day; otherwise the observable's own
/// dates. A maturity is not moved off a weekend.
fn inflation_swap_dates(
    observable: &ObservableDefinition,
    spot: Date,
) -> Result<InstrumentDates, CurveInstanceError> {
    let (start, end) = match &observable.schedule {
        Some(ObservableSchedule::Spot {
            tenor: Tenor::Months(months),
        }) => (spot, spot.add_months(*months as i32)),
        Some(ObservableSchedule::Spot {
            tenor: Tenor::Years(years),
        }) => (spot, spot.add_years(*years as i32)),
        Some(ObservableSchedule::Explicit { start, end }) => (start.date(), Ok(end.date())),
        _ => {
            return Err(CurveInstanceError::Invalid(
                "an inflation swap has a tenor in months or years, or explicit dates",
            ))
        }
    };
    Ok(InstrumentDates {
        start,
        end: end.map_err(dates::calendar_error)?,
    })
}

/// Whether an inflation curve holds a month's level as published, or projects it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexLevelStatus {
    /// Published by the curve's cutoff.
    Published,
    /// From the trend the curve's swaps fix, times the month's seasonal factor.
    Projected,
}

/// One month of an inflation curve.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct MonthlyIndexLevel {
    /// The month.
    pub month: YearMonth,
    /// The index's level, on the base period of the curve's published levels.
    pub level: f64,
    /// Whether it is published or projected.
    pub status: IndexLevelStatus,
}

/// An inflation curve's levels, in month order.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InflationCurveLevels {
    /// The curve.
    pub curve_id: CurveId,
    /// Its index.
    pub index_id: String,
    /// The curve's reference date.
    pub reference_date: Date,
    /// When the latest value it reads was observed or published.
    pub source_time: UtcTimestamp,
    /// The worst quality among the values it reads.
    pub quality: DataQuality,
    /// Each published month, then each month to the last a swap fixes. A month without a
    /// published level before the last that has one is left out.
    pub levels: Vec<MonthlyIndexLevel>,
}

impl CurveInstances {
    /// The levels of inflation curve `curve_id`; none where the build wrote no such curve.
    pub fn inflation_curve_levels(
        &self,
        curve_id: &CurveId,
    ) -> Result<Option<InflationCurveLevels>, CurveInstanceError> {
        let Some(record) = self
            .recipes
            .iter()
            .find(|record| record.curve_id == *curve_id)
        else {
            return Ok(None);
        };
        let recipe: CurveRecipe = serde_json::from_value(record.recipe.clone())?;
        let (
            convex_curves::contracts::CurveRole::Inflation { index_id },
            CurveSource::ZeroCouponInflationSwaps {
                published_levels, ..
            },
        ) = (&recipe.role, &recipe.source)
        else {
            return Ok(None);
        };
        // An inflation curve reads no other curve, so it builds alone.
        let built = build_curve_set(std::slice::from_ref(&recipe), &CurveSet::new())?;
        let curve = built.curves.get(&recipe.key)?;
        let diagnostics = curve
            .inflation_diagnostics()
            .ok_or(CurveInstanceError::Invalid(
                "an inflation curve is by month",
            ))?;
        let last_published = diagnostics.last_published_month;
        let last_month = diagnostics
            .nodes
            .last()
            .map_or(last_published, |node| node.month);
        let published = published_levels
            .iter()
            .map(|published| (published.month, IndexLevelStatus::Published));
        let projected = (1..=last_month.months_since(last_published)).map(|months| {
            (
                last_published.plus_months(months),
                IndexLevelStatus::Projected,
            )
        });
        let levels = published
            .chain(projected)
            .map(|(month, status)| {
                let level = curve.query(&CurveQuery::IndexLevel { month })?.value;
                Ok(MonthlyIndexLevel {
                    month,
                    level,
                    status,
                })
            })
            .collect::<Result<Vec<_>, CurveInstanceError>>()?;
        Ok(Some(InflationCurveLevels {
            curve_id: curve_id.clone(),
            index_id: index_id.clone(),
            reference_date: recipe.reference_date,
            source_time: record.source_time,
            quality: record.quality,
            levels,
        }))
    }
}
