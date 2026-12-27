import type { MasterRecord } from '@convex/api-client'

type Json = Record<string, unknown>

/** A market data set definition's ID. */
export function setIdOf(record: MasterRecord): string {
  return String(record.definition.definition.set_id)
}

/** One frozen set's values, as `GET /api/v1/market/sets` returns them. */
export interface SetValues {
  levels: Record<string, { source?: string; quote: { field: string; market_override?: Json } }>
  observations: Record<string, { source: string; quality: string }>
  missing: string[]
  groups_not_in_force: string[]
  overrides: { version: number; definition: Json }[]
}

/** How many values share one name. */
export interface Tally {
  name: string
  count: number
}

/** Counts of one frozen set's values. */
export interface SetCounts {
  levels: number
  /** Levels an override gives. */
  overriddenLevels: number
  observations: number
  /** Selected keys with no value. */
  missing: number
  overrides: number
  observationsByKind: Tally[]
  observationsByQuality: Tally[]
  observationsBySource: Tally[]
  missingByKind: Tally[]
  levelsBySource: Tally[]
}

/**
 * An observable's kind token, such as `ois`, `xccy_basis` or `curve_value`: its key's first
 * segment. A key is its definition's canonical rendering, `kind:subject[:schedule][:qualifier]`,
 * and a commit refuses any other, so each kind has one token; a few are shorter than the
 * kind's own name, as `xccy_basis` is for `cross_currency_basis`.
 */
export function observableKind(marketDataKey: string): string {
  return marketDataKey.split(':', 1)[0] ?? marketDataKey
}

/** Counts of `values`, each tally in name order by code unit, as the MCP server's set summary orders it. */
export function setCounts(values: SetValues): SetCounts {
  const levels = Object.values(values.levels)
  const observations = Object.values(values.observations)
  return {
    levels: levels.length,
    overriddenLevels: levels.filter((level) => level.quote.market_override !== undefined).length,
    observations: observations.length,
    missing: values.missing.length,
    overrides: values.overrides.length,
    observationsByKind: tally(Object.keys(values.observations).map(observableKind)),
    observationsByQuality: tally(observations.map((observation) => observation.quality)),
    observationsBySource: tally(observations.map((observation) => observation.source)),
    missingByKind: tally(values.missing.map(observableKind)),
    levelsBySource: tally(levels.map((level) => level.source ?? 'override')),
  }
}

function tally(names: string[]): Tally[] {
  const counts = new Map<string, number>()
  for (const name of names) counts.set(name, (counts.get(name) ?? 0) + 1)
  return [...counts]
    .map(([name, count]) => ({ name, count }))
    .sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))
}

/**
 * What `GET /api/v1/market/sets/curves` returns for a group and those beneath it: native recipes, and the
 * capture of each calibrated group by its ID (`graph_id`).
 */
export interface SetCurvesReply {
  recipes: { curve_id: string; quality: string; recipe: { source: Json } }[]
  calibrations: {
    graph_id: string
    curves: { curve_id: string; version: number }[]
    /** The curves of other groups it was fitted on; left out where there are none. */
    upstream_curves?: { curve_id: string }[]
    quality: string
    expected: unknown
  }[]
}
