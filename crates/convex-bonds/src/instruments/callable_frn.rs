//! Floating-rate note with an issuer call schedule. Composes
//! [`FloatingRateNote`] with a [`CallSchedule`]; analytics live in
//! `convex-analytics::spreads::DiscountMarginCalculator`.

use convex_core::types::Date;

use crate::instruments::FloatingRateNote;
use crate::types::CallSchedule;

/// A floating-rate note with an issuer call schedule.
#[derive(Debug, Clone)]
pub struct CallableFloatingRateNote {
    base: FloatingRateNote,
    call_schedule: CallSchedule,
}

impl CallableFloatingRateNote {
    #[must_use]
    pub fn new(base: FloatingRateNote, call_schedule: CallSchedule) -> Self {
        Self {
            base,
            call_schedule,
        }
    }

    #[must_use]
    pub fn base_frn(&self) -> &FloatingRateNote {
        &self.base
    }

    /// Checked lossless floating/exercise economics. No joint floating-option
    /// model is inferred from the schedule or a discount-margin workout.
    pub fn contract_terms(
        &self,
        coupon: crate::contracts::BondCoupon,
    ) -> Result<crate::contracts::BondTerms, crate::contracts::BondContractError> {
        let mut terms = self.base.contract_terms(coupon)?;
        terms.exercise =
            crate::contracts::call_terms(&self.call_schedule, terms.schedule.end_date)?;
        terms.clone().build()?;
        Ok(terms)
    }

    /// The call dates after `settlement` and before redemption that a margin is taken to: the
    /// first day of each call period and, if the note is callable on any day, the coupon dates
    /// in it and its last day, unless the next day is in another. A make-whole call is not one,
    /// as its price is not fixed ahead.
    #[must_use]
    pub fn all_workout_dates(&self, settlement: Date) -> Vec<Date> {
        self.base.schedule().map_or_else(
            |_| Vec::new(),
            |schedule| {
                self.call_schedule.workout_dates(
                    settlement,
                    self.base.maturity_date(),
                    // The note's cash flows are paid on unadjusted dates.
                    schedule.unadjusted_dates(),
                )
            },
        )
    }

    #[must_use]
    pub fn call_price_on(&self, date: Date) -> Option<f64> {
        self.call_schedule.call_price_on(date)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CallEntry, CallSchedule, CallType};
    use convex_core::types::Frequency;
    use convex_curves::multicurve::RateIndex;

    fn date(y: i32, m: u32, d: u32) -> Date {
        Date::from_ymd(y, m, d).unwrap()
    }

    fn build_frn() -> FloatingRateNote {
        FloatingRateNote::builder()
            .index(RateIndex::Sofr)
            .spread_bps(125)
            .maturity(date(2030, 1, 15))
            .issue_date(date(2025, 1, 15))
            .frequency(Frequency::Quarterly)
            .day_count(convex_core::daycounts::DayCountConvention::Act360)
            .build()
            .unwrap()
    }

    #[test]
    fn workout_dates_bermudan_after_settlement() {
        let frn = build_frn();
        let schedule = CallSchedule::new(CallType::Bermudan)
            .with_entry(CallEntry::new(date(2027, 1, 15), 100.0))
            .with_entry(CallEntry::new(date(2028, 1, 15), 100.0));
        let cb = CallableFloatingRateNote::new(frn, schedule);

        let dates = cb.all_workout_dates(date(2026, 1, 15));
        assert_eq!(dates, vec![date(2027, 1, 15), date(2028, 1, 15)]);

        let dates = cb.all_workout_dates(date(2027, 7, 15));
        assert_eq!(dates, vec![date(2028, 1, 15)]);
    }

    #[test]
    fn workout_dates_american_window_open_at_settlement() {
        // Window opens 2026-01-15, runs through 2030-01-15 maturity.
        // Settlement 2027-04-01 sits inside the open window — every coupon
        // date after settlement and before maturity should be emitted.
        let frn = build_frn();
        let entry = CallEntry::new(date(2026, 1, 15), 100.0).with_end_date(date(2030, 1, 15));
        let schedule = CallSchedule::new(CallType::American).with_entry(entry);
        let cb = CallableFloatingRateNote::new(frn, schedule);

        let dates = cb.all_workout_dates(date(2027, 4, 1));
        assert_eq!(dates.first().copied(), Some(date(2027, 4, 15)));
        assert_eq!(dates.last().copied(), Some(date(2029, 10, 15)));
        assert!(dates.iter().all(|d| *d > date(2027, 4, 1)));
    }

    #[test]
    fn american_window_starting_inside_protection_clamps_to_protection_end() {
        // Window opens 2026-01-15 but the bond is protected until 2027-01-15, the first day
        // it can be called.
        let frn = build_frn();
        let entry = CallEntry::new(date(2026, 1, 15), 100.0).with_end_date(date(2030, 1, 15));
        let schedule = CallSchedule::new(CallType::American)
            .with_entry(entry)
            .with_protection(date(2027, 1, 15));
        let cb = CallableFloatingRateNote::new(frn, schedule);

        let dates = cb.all_workout_dates(date(2025, 6, 15));
        assert_eq!(dates[..2], [date(2027, 1, 15), date(2027, 4, 15)]);
    }

    #[test]
    fn bermudan_entry_inside_protection_is_suppressed() {
        let frn = build_frn();
        let schedule = CallSchedule::new(CallType::Bermudan)
            .with_entry(CallEntry::new(date(2026, 6, 15), 100.0))
            .with_entry(CallEntry::new(date(2027, 6, 15), 100.0))
            .with_protection(date(2027, 1, 15));
        let cb = CallableFloatingRateNote::new(frn, schedule);

        let dates = cb.all_workout_dates(date(2025, 6, 15));
        assert_eq!(dates, vec![date(2027, 6, 15)]);
    }

    /// The note pays on unadjusted dates, the last two a Saturday, 31 October 2026, and a
    /// Sunday, 31 January 2027.
    #[test]
    fn a_call_just_before_a_weekend_maturity_is_a_workout() {
        let frn = FloatingRateNote::builder()
            .index(RateIndex::Sofr)
            .maturity(date(2027, 1, 31))
            .issue_date(date(2026, 1, 31))
            .frequency(Frequency::Quarterly)
            .day_count(convex_core::daycounts::DayCountConvention::Act360)
            .build()
            .unwrap();
        let friday = date(2027, 1, 29);
        assert_eq!(frn.schedule().unwrap().dates().last(), Some(&friday));
        let workout_dates = |call_type, call_start| {
            let calls = CallSchedule::new(call_type).with_entry(CallEntry::new(call_start, 98.0));
            CallableFloatingRateNote::new(frn.clone(), calls).all_workout_dates(date(2026, 6, 2))
        };
        assert_eq!(workout_dates(CallType::European, friday), vec![friday]);
        assert_eq!(
            workout_dates(CallType::American, date(2026, 7, 31)),
            vec![date(2026, 7, 31), date(2026, 10, 31)]
        );
    }

    #[test]
    fn call_price_lookup() {
        let frn = build_frn();
        let schedule = CallSchedule::new(CallType::Bermudan)
            .with_entry(CallEntry::new(date(2027, 1, 15), 101.0))
            .with_entry(CallEntry::new(date(2028, 1, 15), 100.0));
        let cb = CallableFloatingRateNote::new(frn, schedule);
        assert_eq!(cb.call_price_on(date(2027, 1, 15)), Some(101.0));
        assert_eq!(cb.call_price_on(date(2028, 1, 15)), Some(100.0));
        // A Bermudan call is exercised only on the day an entry starts.
        assert_eq!(cb.call_price_on(date(2027, 6, 15)), None);
        // Before the first call date, the bond is not callable.
        assert_eq!(cb.call_price_on(date(2026, 12, 31)), None);
    }
}
