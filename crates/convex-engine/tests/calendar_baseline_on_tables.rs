//! The calendar baseline with every calendar a stored table listing the holidays its compiled
//! rules give: each value matches the compiled fixtures bit for bit.
#[path = "support/calendar_baseline.rs"]
mod baseline;

const CALENDAR_FORM: baseline::CalendarForm = baseline::CalendarForm::Table;
