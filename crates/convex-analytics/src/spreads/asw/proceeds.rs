//! Proceeds asset swap spread calculator.

use convex_bonds::traits::Bond;
use convex_core::types::{Date, Price, Spread};
use convex_curves::RateCurveDyn;

use crate::error::AnalyticsResult;
use crate::spreads::asw::AssetSwapPackage;

/// Proceeds (market) asset swap spread calculator.
#[derive(Clone)]
pub struct ProceedsAssetSwap<'a> {
    swap_curve: &'a dyn RateCurveDyn,
}

impl<'a> ProceedsAssetSwap<'a> {
    /// Creates a new proceeds asset swap calculator.
    #[must_use]
    pub fn new(swap_curve: &'a dyn RateCurveDyn) -> Self {
        Self { swap_curve }
    }

    /// The proceeds asset swap spread of `bond` at `clean_price`, to 0.0001 bp: its par
    /// asset swap spread times the face still to be repaid over the dirty price.
    ///
    /// # Errors
    ///
    /// When the dirty price is not positive, settlement is before issue or not before
    /// maturity, or the curve or the bond's cash cannot be read.
    pub fn calculate<B: Bond + ?Sized>(
        &self,
        bond: &B,
        clean_price: Price,
        settlement: Date,
    ) -> AnalyticsResult<Spread> {
        AssetSwapPackage::new(bond, self.swap_curve, settlement)?.proceeds_spread(clean_price)
    }

    /// The clean price at which [`calculate`](Self::calculate) gives `asw_spread`.
    ///
    /// # Errors
    ///
    /// As [`calculate`](Self::calculate), and for a spread so negative that no positive
    /// price gives it.
    pub fn implied_price<B: Bond + ?Sized>(
        &self,
        bond: &B,
        asw_spread: Spread,
        settlement: Date,
    ) -> AnalyticsResult<Price> {
        AssetSwapPackage::new(bond, self.swap_curve, settlement)?
            .price_from_proceeds_spread(asw_spread)
    }
}
