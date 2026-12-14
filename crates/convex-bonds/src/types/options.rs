//! Embedded option schedules for callable and puttable bonds.
//!
//! Provides structures for representing call and put schedules with various
//! exercise styles and pricing conventions.

use convex_core::Date;
use serde::{Deserialize, Serialize};

/// Type of call provision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CallType {
    /// American-style: callable on any date within period
    American,
    /// European-style: callable only on specific dates
    European,
    /// Bermudan-style: callable on specific dates within period
    Bermudan,
    /// Make-whole call: callable at the remaining payments' value at a Treasury rate plus a
    /// spread, until the first entry starts. From then it is a par call, on any day of an
    /// entry's period at the entry's price
    MakeWhole,
    /// Par call: callable at par on or after a specific date
    ParCall,
    /// Mandatory call: issuer must call on specific trigger
    Mandatory,
}

impl CallType {
    /// Returns true if the issuer can call on any day of an entry's period, rather than only on
    /// the day it starts.
    #[must_use]
    pub fn is_continuous(&self) -> bool {
        matches!(
            self,
            CallType::American | CallType::MakeWhole | CallType::ParCall
        )
    }

    /// Returns true if this call type requires a model (not just discounting).
    #[must_use]
    pub fn requires_model(&self) -> bool {
        matches!(
            self,
            CallType::American | CallType::Bermudan | CallType::European
        )
    }
}

/// Type of put provision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PutType {
    /// American-style: puttable on any date within period
    American,
    /// European-style: puttable only on specific dates
    European,
    /// Bermudan-style: puttable on specific dates within period
    Bermudan,
    /// Change of control put: triggered by ownership change
    ChangeOfControl,
    /// Death put (survivor's option): triggered by holder's death
    DeathPut,
}

impl PutType {
    /// Returns true if this is a continuous exercise style.
    #[must_use]
    pub fn is_continuous(&self) -> bool {
        matches!(self, PutType::American)
    }

    /// Returns true if the holder can put only after an event, so not on any date known ahead.
    #[must_use]
    pub fn is_triggered(&self) -> bool {
        matches!(self, PutType::ChangeOfControl | PutType::DeathPut)
    }

    /// Returns true if this put type requires a model.
    #[must_use]
    pub fn requires_model(&self) -> bool {
        !self.is_triggered()
    }
}

/// A single entry in a call schedule.
///
/// Represents when an issuer can call the bond and at what price.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallEntry {
    /// First date on which this call price applies
    pub start_date: Date,
    /// Last date for this call price (None = until next entry or maturity)
    pub end_date: Option<Date>,
    /// Call price as percentage of par (e.g., 102.0 = 102%)
    pub call_price: f64,
    /// Notice period in days (if applicable)
    pub notice_days: Option<u32>,
}

impl CallEntry {
    /// Creates a new call entry.
    #[must_use]
    pub fn new(start_date: Date, call_price: f64) -> Self {
        Self {
            start_date,
            end_date: None,
            call_price,
            notice_days: None,
        }
    }

    /// Sets the end date for this call period.
    #[must_use]
    pub fn with_end_date(mut self, end_date: Date) -> Self {
        self.end_date = Some(end_date);
        self
    }

    /// Sets the notice period in days.
    #[must_use]
    pub fn with_notice_days(mut self, days: u32) -> Self {
        self.notice_days = Some(days);
        self
    }

    /// Returns true if this call entry is active on the given date.
    #[must_use]
    pub fn is_active_on(&self, date: Date) -> bool {
        date >= self.start_date && self.end_date.is_none_or(|end| date <= end)
    }

    /// Returns the call price as a decimal (e.g., 1.02 for 102%).
    #[must_use]
    pub fn price_decimal(&self) -> f64 {
        self.call_price / 100.0
    }
}

/// A single entry in a put schedule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PutEntry {
    /// First date on which this put price applies
    pub start_date: Date,
    /// Last date for this put price (None = until next entry or maturity)
    pub end_date: Option<Date>,
    /// Put price as percentage of par (e.g., 100.0 = par)
    pub put_price: f64,
    /// Notice period in days (if applicable)
    pub notice_days: Option<u32>,
}

impl PutEntry {
    /// Creates a new put entry.
    #[must_use]
    pub fn new(start_date: Date, put_price: f64) -> Self {
        Self {
            start_date,
            end_date: None,
            put_price,
            notice_days: None,
        }
    }

    /// Sets the end date for this put period.
    #[must_use]
    pub fn with_end_date(mut self, end_date: Date) -> Self {
        self.end_date = Some(end_date);
        self
    }

    /// Sets the notice period in days.
    #[must_use]
    pub fn with_notice_days(mut self, days: u32) -> Self {
        self.notice_days = Some(days);
        self
    }

    /// Returns true if this put entry is active on the given date.
    #[must_use]
    pub fn is_active_on(&self, date: Date) -> bool {
        date >= self.start_date && self.end_date.is_none_or(|end| date <= end)
    }

    /// Returns the put price as a decimal.
    #[must_use]
    pub fn price_decimal(&self) -> f64 {
        self.put_price / 100.0
    }
}

trait ScheduleEntry {
    fn start_date(&self) -> Date;
    fn is_active_on(&self, date: Date) -> bool;
}

impl ScheduleEntry for CallEntry {
    fn start_date(&self) -> Date {
        self.start_date
    }

    fn is_active_on(&self, date: Date) -> bool {
        CallEntry::is_active_on(self, date)
    }
}

impl ScheduleEntry for PutEntry {
    fn start_date(&self) -> Date {
        self.start_date
    }

    fn is_active_on(&self, date: Date) -> bool {
        PutEntry::is_active_on(self, date)
    }
}

/// The entry that can be exercised on the given date: the last one started, while it is active. A
/// continuous style can be on any day of an entry's period, and the others only the day it starts.
fn entry_on<E: ScheduleEntry>(entries: &[E], is_continuous: bool, date: Date) -> Option<&E> {
    entries
        .iter()
        .filter(|e| e.start_date() <= date)
        .max_by_key(|e| e.start_date())
        .filter(|e| e.is_active_on(date) && (is_continuous || e.start_date() == date))
}

/// Call schedule for a callable bond.
///
/// Contains the type of call provision and the schedule of call dates/prices.
///
/// # Example
///
/// ```
/// use convex_bonds::types::{CallSchedule, CallType, CallEntry};
/// use convex_core::Date;
///
/// let schedule = CallSchedule::new(CallType::American)
///     .with_entry(CallEntry::new(Date::from_ymd(2025, 1, 15).unwrap(), 102.0))
///     .with_entry(CallEntry::new(Date::from_ymd(2026, 1, 15).unwrap(), 101.0))
///     .with_entry(CallEntry::new(Date::from_ymd(2027, 1, 15).unwrap(), 100.0));
///
/// assert!(schedule.is_callable_on(Date::from_ymd(2025, 6, 15).unwrap()));
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallSchedule {
    /// Type of call provision
    pub call_type: CallType,
    /// Schedule entries (should be sorted by `start_date`)
    pub entries: Vec<CallEntry>,
    /// Protection period end date (bond cannot be called before this)
    pub protection_end: Option<Date>,
    /// Make-whole spread in basis points. With it the bond can also be called before the first
    /// entry starts, at a make-whole price
    pub make_whole_spread: Option<f64>,
}

impl CallSchedule {
    /// Creates a new call schedule with the given type.
    #[must_use]
    pub fn new(call_type: CallType) -> Self {
        Self {
            call_type,
            entries: Vec::new(),
            protection_end: None,
            make_whole_spread: None,
        }
    }

    /// Creates a make-whole call schedule with the given spread. Its entries are the par call that
    /// follows; with none the make-whole call runs to maturity.
    #[must_use]
    pub fn make_whole(spread_bps: f64) -> Self {
        Self {
            call_type: CallType::MakeWhole,
            entries: Vec::new(),
            protection_end: None,
            make_whole_spread: Some(spread_bps),
        }
    }

    /// Adds a call entry to the schedule.
    #[must_use]
    pub fn with_entry(mut self, entry: CallEntry) -> Self {
        self.entries.push(entry);
        self
    }

    /// Sets the protection period end date.
    #[must_use]
    pub fn with_protection(mut self, protection_end: Date) -> Self {
        self.protection_end = Some(protection_end);
        self
    }

    /// Sets the make-whole spread.
    #[must_use]
    pub fn with_make_whole_spread(mut self, spread_bps: f64) -> Self {
        self.make_whole_spread = Some(spread_bps);
        self
    }

    fn entry_on(&self, date: Date) -> Option<&CallEntry> {
        if self.protection_end.is_some_and(|end| date < end) {
            return None;
        }
        entry_on(&self.entries, self.call_type.is_continuous(), date)
    }

    /// Returns true if the issuer can call the bond on the given date at a scheduled price, so
    /// not if it can only be called at a make-whole price.
    #[must_use]
    pub fn is_callable_on(&self, date: Date) -> bool {
        self.entry_on(date).is_some()
    }

    /// Returns the scheduled price the bond is called at on the given date, if it is callable
    /// then.
    #[must_use]
    pub fn call_price_on(&self, date: Date) -> Option<f64> {
        self.entry_on(date).map(|e| e.call_price)
    }

    /// The first day the bond is callable under each entry. Entries started before call
    /// protection ends share the day it ends.
    pub fn call_period_starts(&self) -> impl Iterator<Item = Date> + '_ {
        self.entries
            .iter()
            .map(|e| {
                self.protection_end
                    .map_or(e.start_date, |end| end.max(e.start_date))
            })
            .filter(|date| self.is_callable_on(*date))
    }

    /// The call dates after `settlement` and before the bond is redeemed that a yield or margin
    /// is taken to: the first day of each call period and, standing in for the other days of a
    /// continuous style, the `coupon_dates` in it and its last day, unless the next day is in
    /// another.
    pub(crate) fn workout_dates(
        &self,
        settlement: Date,
        redemption: Date,
        coupon_dates: &[Date],
    ) -> Vec<Date> {
        let last_days = self
            .entries
            .iter()
            .filter_map(|e| e.end_date)
            .filter(|end| !self.is_callable_on(end.add_days(1)));
        let mut dates: Vec<Date> = self
            .call_period_starts()
            .chain(coupon_dates.iter().copied())
            .chain(last_days)
            .filter(|date| *date > settlement && *date < redemption && self.is_callable_on(*date))
            .collect();
        dates.sort();
        dates.dedup();
        dates
    }

    /// Returns the first date the bond is callable at a scheduled price.
    #[must_use]
    pub fn first_call_date(&self) -> Option<Date> {
        self.call_period_starts().min()
    }

    /// Returns the price on the first call date.
    #[must_use]
    pub fn first_call_price(&self) -> Option<f64> {
        self.call_price_on(self.first_call_date()?)
    }

    /// Sorts entries by start date.
    pub fn sort_entries(&mut self) {
        self.entries.sort_by_key(|e| e.start_date);
    }
}

/// Put schedule for a puttable bond.
///
/// Contains the type of put provision and the schedule of put dates/prices.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PutSchedule {
    /// Type of put provision
    pub put_type: PutType,
    /// Schedule entries (should be sorted by `start_date`)
    pub entries: Vec<PutEntry>,
}

impl PutSchedule {
    /// Creates a new put schedule with the given type.
    #[must_use]
    pub fn new(put_type: PutType) -> Self {
        Self {
            put_type,
            entries: Vec::new(),
        }
    }

    /// Adds a put entry to the schedule.
    #[must_use]
    pub fn with_entry(mut self, entry: PutEntry) -> Self {
        self.entries.push(entry);
        self
    }

    fn entry_on(&self, date: Date) -> Option<&PutEntry> {
        if self.put_type.is_triggered() {
            return None;
        }
        entry_on(&self.entries, self.put_type.is_continuous(), date)
    }

    /// Returns true if the holder can put the bond on the given date, so not if that needs an
    /// event.
    #[must_use]
    pub fn is_puttable_on(&self, date: Date) -> bool {
        self.entry_on(date).is_some()
    }

    /// Returns the price the bond is put at on the given date, if it is puttable then.
    #[must_use]
    pub fn put_price_on(&self, date: Date) -> Option<f64> {
        self.entry_on(date).map(|e| e.put_price)
    }

    /// The first day the bond is puttable under each entry.
    pub fn put_period_starts(&self) -> impl Iterator<Item = Date> + '_ {
        self.entries
            .iter()
            .map(|e| e.start_date)
            .filter(|date| self.is_puttable_on(*date))
    }

    /// Returns the first date the bond is puttable.
    #[must_use]
    pub fn first_put_date(&self) -> Option<Date> {
        self.put_period_starts().min()
    }

    /// Returns the price on the first put date.
    #[must_use]
    pub fn first_put_price(&self) -> Option<f64> {
        self.put_price_on(self.first_put_date()?)
    }

    /// Sorts entries by start date.
    pub fn sort_entries(&mut self) {
        self.entries.sort_by_key(|e| e.start_date);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(y: i32, m: u32, d: u32) -> Date {
        Date::from_ymd(y, m, d).unwrap()
    }

    #[test]
    fn test_call_type() {
        assert!(CallType::American.is_continuous());
        assert!(!CallType::European.is_continuous());
        assert!(CallType::American.requires_model());
        assert!(!CallType::Mandatory.requires_model());
    }

    #[test]
    fn test_put_type() {
        assert!(PutType::American.is_continuous());
        assert!(!PutType::European.is_continuous());
        assert!(PutType::Bermudan.requires_model());
    }

    #[test]
    fn test_call_entry() {
        let entry = CallEntry::new(date(2025, 1, 15), 102.0)
            .with_end_date(date(2025, 12, 31))
            .with_notice_days(30);

        assert!(entry.is_active_on(date(2025, 6, 15)));
        assert!(!entry.is_active_on(date(2024, 6, 15)));
        assert!(!entry.is_active_on(date(2026, 1, 15)));
        assert!((entry.price_decimal() - 1.02).abs() < 1e-10);
    }

    #[test]
    fn test_call_schedule() {
        let schedule = CallSchedule::new(CallType::American)
            .with_protection(date(2024, 1, 15))
            .with_entry(CallEntry::new(date(2023, 1, 15), 103.0))
            .with_entry(CallEntry::new(date(2024, 1, 15), 102.0))
            .with_entry(CallEntry::new(date(2025, 1, 15), 101.0));

        // Before protection period
        assert!(!schedule.is_callable_on(date(2023, 6, 15)));

        // After protection period
        assert!(schedule.is_callable_on(date(2024, 6, 15)));
        assert_eq!(schedule.call_price_on(date(2024, 6, 15)), Some(102.0));

        // After step-down
        assert_eq!(schedule.call_price_on(date(2025, 6, 15)), Some(101.0));

        // First call date should be protection end date
        assert_eq!(schedule.first_call_date(), Some(date(2024, 1, 15)));
    }

    #[test]
    fn a_call_entry_ends_when_the_next_one_starts() {
        let schedule = CallSchedule::new(CallType::American)
            .with_entry(CallEntry::new(date(2027, 1, 15), 101.0).with_end_date(date(2028, 1, 14)))
            .with_entry(CallEntry::new(date(2025, 1, 15), 102.0));
        assert_eq!(schedule.call_price_on(date(2026, 6, 15)), Some(102.0));
        assert_eq!(schedule.call_price_on(date(2027, 6, 15)), Some(101.0));
        assert_eq!(schedule.call_price_on(date(2029, 1, 15)), None);
        assert!(!schedule.is_callable_on(date(2029, 1, 15)));
    }

    #[test]
    fn test_make_whole_call() {
        let schedule = CallSchedule::make_whole(25.0)
            .with_protection(date(2024, 1, 15))
            .with_entry(CallEntry::new(date(2024, 1, 15), 100.0));

        assert_eq!(schedule.call_type, CallType::MakeWhole);
        assert_eq!(schedule.make_whole_spread, Some(25.0));
    }

    #[test]
    fn test_put_schedule() {
        let schedule = PutSchedule::new(PutType::European)
            .with_entry(PutEntry::new(date(2025, 1, 15), 100.0))
            .with_entry(PutEntry::new(date(2026, 1, 15), 100.0));

        assert!(schedule.is_puttable_on(date(2025, 1, 15)));
        assert_eq!(schedule.put_price_on(date(2025, 1, 15)), Some(100.0));
        assert_eq!(schedule.first_put_date(), Some(date(2025, 1, 15)));
    }

    #[test]
    fn a_put_style_says_which_days_of_an_entrys_period_it_is_open_on() {
        let puts = |put_type| {
            PutSchedule::new(put_type)
                .with_entry(PutEntry::new(date(2027, 1, 15), 99.0).with_end_date(date(2028, 1, 14)))
                .with_entry(PutEntry::new(date(2025, 1, 15), 98.0))
        };
        let days = [
            date(2025, 1, 14),
            date(2025, 1, 15),
            date(2026, 6, 15),
            date(2027, 1, 15),
            date(2027, 6, 15),
            date(2029, 1, 15),
        ];
        let prices = |put_type| days.map(|day| puts(put_type).put_price_on(day));
        assert_eq!(
            prices(PutType::American),
            [None, Some(98.0), Some(98.0), Some(99.0), Some(99.0), None]
        );
        for once_an_entry in [PutType::European, PutType::Bermudan] {
            assert_eq!(
                prices(once_an_entry),
                [None, Some(98.0), None, Some(99.0), None, None]
            );
        }
        for put_type in [PutType::American, PutType::European] {
            assert_eq!(puts(put_type).first_put_date(), Some(days[1]));
            assert_eq!(puts(put_type).first_put_price(), Some(98.0));
        }
        for triggered in [PutType::ChangeOfControl, PutType::DeathPut] {
            assert_eq!(prices(triggered), [None; 6]);
            assert_eq!(puts(triggered).first_put_date(), None);
        }
    }
}
