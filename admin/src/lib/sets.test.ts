import { describe, expect, it } from 'vitest'
import { observableKind, setCounts, type SetValues } from './sets'
import fixture from './fixtures/market-data-set-counts.json'

/** The fixture's counts, named as `setCounts` names them. */
function camelCased(counts: Record<string, unknown>): Record<string, unknown> {
  return Object.fromEntries(
    Object.entries(counts).map(([name, count]) => [name.replace(/_(\w)/g, (_, letter: string) => letter.toUpperCase()), count]),
  )
}

describe('setCounts', () => {
  // The MCP server's set summary counts the same fixture, so the two count alike.
  it("counts a frozen set's values by kind, quality and source, each tally in code-unit order", () => {
    expect(setCounts(fixture.values as SetValues)).toEqual(camelCased(fixture.counts))
  })
  it("reads an observable's kind from its key's first segment", () => {
    expect(observableKind('xccy_basis:EUR/USD:5Y')).toBe('xccy_basis')
  })
})
