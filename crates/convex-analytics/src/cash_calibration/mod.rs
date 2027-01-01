//! Pure original cash helpers, government/issuer/repo fits and dated bond carry.
//! Exact immutable supplied inputs only; no providers, clock, storage or runtime.

#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod build;
mod fit;
mod hedge;
mod icma;
mod inputs;
mod pricing;
mod repo;
mod reprice;

pub use build::build_cash_curve_set;
pub use hedge::{
    cash_basis_hedge_risk, CashBasisHedgeError, CashBasisHedgeResult, CashBasisHedgeRisk,
};
pub(crate) use icma::preflight_icma_helpers;
pub(crate) use inputs::serialize_cash_terms;
pub use inputs::*;
pub(crate) use pricing::prepare_cash_contract;
pub use pricing::{convert_cash_quote, price_basis_bond};
pub use repo::*;
pub use reprice::{reprice_cash_helpers, CashHelperRepricing};

use convex_bonds::contracts::BondContractError;
use convex_core::{cashflows::CashflowError, Date};
use convex_curves::contracts::*;

/// Maximum original helpers/parameters in one atomic build.
pub const MAX_CASH_HELPERS: usize = convex_math::optimization::MAX_FIT_DIMENSION;
/// Maximum actual helper valuations across roots, global trials and repricing.
pub const MAX_CASH_EVALUATIONS: usize = 16_384;
/// Total explicitly declared contextual ICMA cash visits across an atomic
/// helper request/build. Quote-risk rebuilds each retain this original ceiling.
pub const MAX_ICMA_HELPER_CASH_EVALUATIONS: u64 = 67_108_864;

/// Checked economic, exact dependency or measured numerical failure.
#[derive(Debug, thiserror::Error)]
pub enum CashCalibrationError {
    /// Original curve contract failure; no partial curve set is returned.
    #[error(transparent)]
    Curve(#[from] CurveContractError),
    /// Original full bond schedule/entitlement/optional failure.
    #[error(transparent)]
    Bond(#[from] BondContractError),
    /// Original bounded date/settlement/profile failure.
    #[error(transparent)]
    Cashflow(#[from] CashflowError),
    /// Original recovery integration failure.
    #[error(transparent)]
    Credit(#[from] convex_credit::CdsError),
    /// A root solve that did not converge.
    #[error(transparent)]
    Root(convex_math::MathError),
    /// No curve parameter in the sequential fit's bracket gives an instrument its quote.
    #[error("no curve parameter from {lower} to {upper} gives its quote")]
    NoRoot {
        /// The bracket's lower parameter.
        lower: f64,
        /// Its upper parameter.
        upper: f64,
        /// The instrument's quote on the curve at the lower parameter, less its own.
        low_residual: f64,
        /// The same at the upper parameter.
        high_residual: f64,
    },
    /// Same-owner contextual quotation failure, preserving closed inverse,
    /// identification, mixed-sign, source and native residual diagnostics.
    #[error(transparent)]
    Icma(Box<crate::workflow::WorkflowError>),
    /// Actual global convergence/rank diagnostics, retaining its economic error.
    #[error(transparent)]
    Global(Box<convex_math::optimization::FitFailure<CashCalibrationError>>),
    /// The instrument a sequential fit stopped at, which may not be the one misquoted: each is
    /// fitted after those with earlier pillars.
    #[error("curve {curve_id} cannot be fitted to {helper_id}: {source}")]
    Helper {
        /// The curve.
        curve_id: String,
        /// The instrument.
        helper_id: String,
        /// Why.
        source: Box<CashCalibrationError>,
    },
}
impl From<convex_math::MathError> for CashCalibrationError {
    fn from(error: convex_math::MathError) -> Self {
        match error {
            convex_math::MathError::InvalidBracket { a, b, fa, fb } => Self::NoRoot {
                lower: a,
                upper: b,
                low_residual: fa,
                high_residual: fb,
            },
            error => Self::Root(error),
        }
    }
}
impl From<crate::workflow::WorkflowError> for CashCalibrationError {
    fn from(error: crate::workflow::WorkflowError) -> Self {
        Self::Icma(Box::new(error))
    }
}
/// Fallible pure output; caller's last-good inputs remain untouched.
pub type CashCalibrationResult<T> = Result<T, CashCalibrationError>;

fn invalid(field: &str, reason: impl Into<String>) -> CashCalibrationError {
    CurveContractError::InvalidInput {
        field: field.into(),
        reason: reason.into(),
    }
    .into()
}
fn label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.trim() == value
        && !value.chars().any(char::is_control)
}
fn finite(v: f64, field: &str) -> CashCalibrationResult<f64> {
    if v.is_finite() {
        Ok(v)
    } else {
        Err(invalid(field, "nonfinite model arithmetic"))
    }
}
