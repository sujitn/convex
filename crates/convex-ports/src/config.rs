//! Configuration value types (engine / node / sharding).

use serde::{Deserialize, Serialize};
use std::time::Duration;

// =============================================================================
// UPDATE FREQUENCY
// =============================================================================

/// When work reruns: on each change of what it reads, at most once per interval, on a fixed
/// interval, only when asked, once a day, or on a cron schedule. Times are UTC.
///
/// A variant with no fields is written with braces so that, like the others, it refuses an
/// unknown field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum UpdateFrequency {
    /// On each change of what it reads.
    Immediate {},

    /// On a change, at most once per interval.
    Throttled {
        /// The least time between two runs, 1 to 86,400,000 milliseconds.
        interval_ms: u64,
    },

    /// On a fixed interval, whatever changed.
    Interval {
        /// The time between two runs, 1 to 86,400,000 milliseconds.
        interval_ms: u64,
    },

    /// Only when asked.
    OnDemand {},

    /// Once a day.
    EndOfDay {
        /// The time of day, in seconds after midnight UTC.
        utc_seconds: u32,
    },

    /// On a cron schedule in UTC, with a seconds field, of at most 256 characters.
    Scheduled {
        /// The schedule, parsed when it is read.
        cron: Box<cron::Schedule>,
    },
}

impl Default for UpdateFrequency {
    fn default() -> Self {
        Self::Immediate {}
    }
}

impl UpdateFrequency {
    /// The longest interval: one day.
    pub const MAX_INTERVAL_MS: u64 = 86_400_000;

    /// Validate the bounds a type does not hold: an interval of 1 millisecond to a day, a
    /// time of day, and a schedule of at most 256 characters.
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Throttled { interval_ms } | Self::Interval { interval_ms }
                if *interval_ms == 0 || *interval_ms > Self::MAX_INTERVAL_MS =>
            {
                Err("an update interval is 1 to 86,400,000 milliseconds")
            }
            Self::EndOfDay { utc_seconds } if *utc_seconds >= 86_400 => {
                Err("an end-of-day update is at a time of day")
            }
            Self::Scheduled { cron } if cron.source().len() > 256 => {
                Err("an update schedule has at most 256 characters")
            }
            _ => Ok(()),
        }
    }
}

// =============================================================================
// NODE CONFIG
// =============================================================================

/// Configuration for a calculation node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeConfig {
    /// Update frequency
    pub frequency: UpdateFrequency,

    /// Priority (higher = calculated first within same batch)
    pub priority: i32,

    /// Whether to publish output
    pub publish: bool,

    /// Staleness threshold (mark stale if no update within this duration)
    pub stale_threshold: Option<Duration>,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            frequency: UpdateFrequency::Immediate {},
            priority: 0,
            publish: true,
            stale_threshold: None,
        }
    }
}

// =============================================================================
// SHARDING CONFIG
// =============================================================================

/// Sharding strategy.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub enum ShardingStrategy {
    /// Hash-based sharding
    #[default]
    HashBased,
    /// Shard by currency
    ByCurrency,
    /// Shard by pricing model
    ByPricingModel,
    /// Custom mapping from file
    Custom {
        /// Path to mapping file
        mapping_file: String,
    },
}

/// Sharding configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShardingConfig {
    /// Enable sharding
    pub enabled: bool,
    /// Number of shards
    pub num_shards: u32,
    /// Sharding strategy
    pub strategy: ShardingStrategy,
}

impl Default for ShardingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            num_shards: 1,
            strategy: ShardingStrategy::default(),
        }
    }
}

// =============================================================================
// ENGINE CONFIG
// =============================================================================

/// Pricing engine configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineConfig {
    /// Engine name/identifier
    pub name: String,

    /// Sharding configuration
    pub sharding: ShardingConfig,

    /// Default node config for bonds
    pub default_bond_config: NodeConfig,

    /// Default node config for curves
    pub default_curve_config: NodeConfig,

    /// Default node config for ETFs
    pub default_etf_config: NodeConfig,

    /// Enable metrics collection
    pub metrics_enabled: bool,

    /// Metrics prefix
    pub metrics_prefix: String,

    /// Max concurrent calculations
    pub max_concurrent_calcs: usize,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            name: "convex-engine".to_string(),
            sharding: ShardingConfig::default(),
            default_bond_config: NodeConfig::default(),
            default_curve_config: NodeConfig::default(),
            default_etf_config: NodeConfig {
                frequency: UpdateFrequency::Interval {
                    interval_ms: 15_000,
                },
                priority: 200,
                publish: true,
                stale_threshold: Some(Duration::from_secs(30)),
            },
            metrics_enabled: true,
            metrics_prefix: "convex".to_string(),
            max_concurrent_calcs: 4,
        }
    }
}
