//! Error types for bond operations.

use thiserror::Error;

/// A specialized Result type for bond operations.
pub type BondResult<T> = Result<T, BondError>;

/// Errors that can occur during identifier validation.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum IdentifierError {
    /// Invalid length for identifier.
    #[error("Invalid {id_type} length: expected {expected}, got {actual}")]
    InvalidLength {
        /// Type of identifier (CUSIP, ISIN, etc.).
        id_type: &'static str,
        /// Expected length.
        expected: usize,
        /// Actual length.
        actual: usize,
    },

    /// Invalid check digit.
    #[error("Invalid {id_type} check digit for '{value}'")]
    InvalidCheckDigit {
        /// Type of identifier.
        id_type: &'static str,
        /// The invalid value.
        value: String,
    },

    /// Invalid character in identifier.
    #[error("Invalid character '{ch}' at position {position} in {id_type}")]
    InvalidCharacter {
        /// Type of identifier.
        id_type: &'static str,
        /// The invalid character.
        ch: char,
        /// Position in the string.
        position: usize,
    },

    /// Invalid format.
    #[error("Invalid {id_type} format: {reason}")]
    InvalidFormat {
        /// Type of identifier.
        id_type: &'static str,
        /// Reason for invalidity.
        reason: String,
    },
}

/// Errors that can occur during bond operations.
#[derive(Error, Debug, Clone)]
pub enum BondError {
    /// Invalid bond specification.
    #[error("Invalid bond specification: {reason}")]
    InvalidSpec {
        /// Description of what's invalid.
        reason: String,
    },

    /// Missing required field.
    #[error("Missing required field: {field}")]
    MissingField {
        /// The missing field name.
        field: String,
    },

    /// Pricing calculation failed.
    #[error("Pricing failed: {reason}")]
    PricingFailed {
        /// Description of the failure.
        reason: String,
    },

    /// No yield can produce the supplied target from the complete cash.
    #[error("No yield matches the supplied dated cash and target")]
    YieldNoRoot,

    /// Constant cash price cannot identify a unique yield.
    #[error("Yield is not uniquely identified by constant dated cash")]
    YieldNonUnique,

    /// The selected branch has no matching yield; another branch may have one.
    #[error("No yield matches the target on the selected branch")]
    YieldBranchNoRoot,

    /// Branch monotonicity, existence or requested precision is unresolved.
    #[error("Yield branch selection is unresolved: {reason}")]
    YieldSelectionUnresolved {
        /// Original branch/precision condition that prevented acceptance.
        reason: String,
    },

    /// Yield calculation failed to converge.
    #[error("Yield calculation failed to converge after {iterations} iterations")]
    YieldConvergenceFailed {
        /// Number of iterations attempted.
        iterations: u32,
    },

    /// Invalid price.
    #[error("Invalid price: {reason}")]
    InvalidPrice {
        /// Description of what's invalid.
        reason: String,
    },

    /// Settlement date is on or after maturity.
    #[error("settlement {settlement} must be before maturity {maturity}")]
    SettlementAfterMaturity {
        /// Settlement date.
        settlement: String,
        /// Maturity date.
        maturity: String,
    },

    /// Invalid schedule configuration.
    #[error("Invalid schedule: {message}")]
    InvalidSchedule {
        /// Description of the schedule error.
        message: String,
    },

    /// Wrapped core error (lets `?` flow through functions that touch dates or
    /// cash flows).
    #[error("Core error: {0}")]
    CoreError(#[from] convex_core::ConvexError),
}

impl BondError {
    /// Creates an invalid specification error.
    #[must_use]
    pub fn invalid_spec(reason: impl Into<String>) -> Self {
        Self::InvalidSpec {
            reason: reason.into(),
        }
    }

    /// Creates a missing field error.
    #[must_use]
    pub fn missing_field(field: impl Into<String>) -> Self {
        Self::MissingField {
            field: field.into(),
        }
    }

    /// Creates a pricing failed error.
    #[must_use]
    pub fn pricing_failed(reason: impl Into<String>) -> Self {
        Self::PricingFailed {
            reason: reason.into(),
        }
    }
}
