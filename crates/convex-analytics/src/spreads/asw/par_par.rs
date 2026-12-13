//! Par asset swap spread calculator.

use convex_bonds::traits::Bond;
use convex_core::types::{Date, Price, Spread};
use convex_curves::RateCurveDyn;

use crate::error::AnalyticsResult;
use crate::spreads::asw::AssetSwapPackage;

/// Par asset swap spread calculator.
#[derive(Clone)]
pub struct ParParAssetSwap<'a> {
    swap_curve: &'a dyn RateCurveDyn,
}

impl<'a> ParParAssetSwap<'a> {
    /// Creates a new par asset swap calculator.
    #[must_use]
    pub fn new(swap_curve: &'a dyn RateCurveDyn) -> Self {
        Self { swap_curve }
    }

    /// The par asset swap spread of `bond` at `clean_price`, to 0.0001 bp: the value of the
    /// bond's cash on the swap curve less its dirty price, over the floating leg's annuity.
    ///
    /// # Errors
    ///
    /// When settlement is before issue or not before maturity, or the curve or the bond's
    /// cash cannot be read.
    pub fn calculate<B: Bond + ?Sized>(
        &self,
        bond: &B,
        clean_price: Price,
        settlement: Date,
    ) -> AnalyticsResult<Spread> {
        AssetSwapPackage::new(bond, self.swap_curve, settlement)?.par_spread(clean_price)
    }

    /// The clean price at which [`calculate`](Self::calculate) gives `asw_spread`.
    ///
    /// # Errors
    ///
    /// As [`calculate`](Self::calculate).
    pub fn implied_price<B: Bond + ?Sized>(
        &self,
        bond: &B,
        asw_spread: Spread,
        settlement: Date,
    ) -> AnalyticsResult<Price> {
        AssetSwapPackage::new(bond, self.swap_curve, settlement)?.price_from_par_spread(asw_spread)
    }
}
