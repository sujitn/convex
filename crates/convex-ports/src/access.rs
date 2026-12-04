//! Who may act: the closed set of roles an access policy grants, and the kind of identity
//! that holds them. A stored approval policy names both, so they are contracts here and
//! not the server's alone.
#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

/// Identity classification assigned by the operator, never inferred from a username.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityKind {
    /// Interactive identity.
    Human,
    /// Workload identity.
    Service,
}

/// Closed role set. A role never grants a resource wildcard implicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Read data/results within grants.
    Reader,
    /// Calculate and submit/cancel scoped jobs.
    Analyst,
    /// Edit reference/curve data.
    ReferenceWriter,
    /// Edit scoped portfolios.
    BookWriter,
    /// Inspect configuration and operations, and stage, activate and roll back configuration.
    Operator,
    /// Propose, approve and withdraw changes to scoped books' limits. Reading
    /// limits and their status needs `Reader` or `Analyst`, as other book reads do.
    RiskManager,
    /// Quote or pass clients' requests for quote on scoped books, mark the desk's
    /// levels, override its market data, and take a desk close of a scoped book.
    Trader,
    /// Override the market data of control sets, which verify the desk's prices
    /// independently: one identity never holds this role and `Trader`.
    Controller,
    /// Send clients' requests for quote and their outcomes: a venue's adapter or its
    /// simulator, never a person quoting.
    RfqSource,
}

impl Role {
    /// Every role; a grant holds each at most once.
    pub const ALL: [Self; 9] = [
        Self::Reader,
        Self::Analyst,
        Self::ReferenceWriter,
        Self::BookWriter,
        Self::Operator,
        Self::RiskManager,
        Self::Trader,
        Self::Controller,
        Self::RfqSource,
    ];

    /// Whether the role proposes and approves overrides of market data.
    #[must_use]
    pub fn overrides_market_data(self) -> bool {
        matches!(self, Self::Trader | Self::Controller)
    }

    /// Whether one identity may hold all of `roles`: price verification is independent of
    /// the desk, so none is both a trader and a controller.
    #[must_use]
    pub fn duties_are_segregated(roles: &[Self]) -> bool {
        !(roles.contains(&Self::Trader) && roles.contains(&Self::Controller))
    }
}
