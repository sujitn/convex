import { describe, expect, it } from 'vitest'
import { readExact } from '@convex/api-client'
import { definitionChanges } from './diff'

describe('definitionChanges', () => {
  it('compares numbers by their written text', () => {
    const [before, after] = [readExact('{"rate": 1.0, "same": 0.037}'), readExact('{"rate": 1, "same": 0.037}')]
    const changes = definitionChanges(before, after)
    expect(changes.map(({ path, change }) => ({ path, change }))).toEqual([{ path: 'rate', change: 'changed' }])
  })
  it('diffs a calendar table as dates added and removed', () => {
    const before = readExact('{"holidays": ["2026-01-01", "2026-07-03", "2026-12-25"], "coverage_until": "2026-12-31"}')
    const after = readExact('{"holidays": ["2026-01-01", "2026-07-06", "2026-12-25"], "coverage_until": "2027-12-31"}')
    expect(definitionChanges(before, after)).toEqual([
      { path: 'coverage_until', change: 'changed', before: '2026-12-31', after: '2027-12-31' },
      { path: 'holidays', change: 'removed', before: '2026-07-03' },
      { path: 'holidays', change: 'added', after: '2026-07-06' },
    ])
  })
  it('reports texts only reordered as changed whole, and other arrays by index', () => {
    const reordered = definitionChanges({ curves: ['A', 'B'] }, { curves: ['B', 'A'] })
    expect(reordered).toEqual([{ path: 'curves', change: 'changed', before: ['A', 'B'], after: ['B', 'A'] }])
    const preferred = definitionChanges({ sources: ['feed-a', 'feed-b'] }, { sources: ['feed-b', 'feed-a', 'feed-c'] })
    expect(preferred).toEqual([
      { path: 'sources', change: 'changed', before: ['feed-a', 'feed-b'], after: ['feed-b', 'feed-a', 'feed-c'] },
    ])
    const nodes = definitionChanges({ nodes: [{ label: '2Y' }] }, { nodes: [{ label: '3Y' }, { label: '5Y' }] })
    expect(nodes).toEqual([
      { path: 'nodes[0].label', change: 'changed', before: '2Y', after: '3Y' },
      { path: 'nodes[1]', change: 'added', after: { label: '5Y' } },
    ])
  })
  it('compares members holding line breaks as members, and a field named as a prototype member as a field', () => {
    const broken = definitionChanges({ inputs: ['a', 'a\na'] }, { inputs: ['a\na', 'a'] })
    expect(broken).toEqual([{ path: 'inputs', change: 'changed', before: ['a', 'a\na'], after: ['a\na', 'a'] }])
    expect(definitionChanges({}, { constructor: 1 })).toEqual([{ path: 'constructor', change: 'added', after: 1 }])
    expect(definitionChanges({ toString: 1 }, {})).toEqual([{ path: 'toString', change: 'removed', before: 1 }])
  })
  it('reports fields added and removed, and nothing for equal versions', () => {
    expect(definitionChanges({ a: 1, b: null }, { a: 1, c: true })).toEqual([
      { path: 'b', change: 'removed', before: null },
      { path: 'c', change: 'added', after: true },
    ])
    const text = '{"nodes": [{"spread": 0.010}], "holidays": []}'
    expect(definitionChanges(readExact(text), readExact(text))).toEqual([])
  })
})
