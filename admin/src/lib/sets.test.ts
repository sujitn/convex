import { describe, expect, it } from 'vitest'
import { observableKind, setCounts, type SetValues } from './sets'

const values: SetValues = {
  levels: {
    'BOND-001': { source: 'desk', quote: { field: 'mid_spread', market_override: { set_id: 'DESK-CLOSE', version: 1 } } },
    'UST-2Y': { source: 'feed-a', quote: { field: 'mid_price' } },
    'UST-5Y': { source: 'feed-a', quote: { field: 'mid_price' } },
  },
  observations: {
    'curve_value:D.GOV/zero_rate:t2': { source: 'rates-feed', quality: 'Valid' },
    'curve_value:D.GOV/zero_rate:t5': { source: 'backup-feed', quality: 'Stale' },
    'ois:USD.SOFR:5Y': { source: 'rates-feed', quality: 'Valid' },
  },
  missing: ['curve_value:D.GOV/zero_rate:t10', 'swap:USD.SOFR:10Y'],
  groups_not_in_force: ['USD-ALT'],
  overrides: [{ version: 1, definition: {} }],
}

describe('setCounts', () => {
  it("counts a frozen set's values by kind, quality and source", () => {
    expect(setCounts(values)).toEqual({
      levels: 3,
      overriddenLevels: 1,
      observations: 3,
      missing: 2,
      overrides: 1,
      observationsByKind: [
        { name: 'curve_value', count: 2 },
        { name: 'ois', count: 1 },
      ],
      observationsByQuality: [
        { name: 'Stale', count: 1 },
        { name: 'Valid', count: 2 },
      ],
      observationsBySource: [
        { name: 'backup-feed', count: 1 },
        { name: 'rates-feed', count: 2 },
      ],
      missingByKind: [
        { name: 'curve_value', count: 1 },
        { name: 'swap', count: 1 },
      ],
      levelsBySource: [
        { name: 'desk', count: 1 },
        { name: 'feed-a', count: 2 },
      ],
    })
  })
  it("reads an observable's kind from its key's first segment", () => {
    expect(observableKind('xccy_basis:EUR/USD:5Y')).toBe('xccy_basis')
  })
})
