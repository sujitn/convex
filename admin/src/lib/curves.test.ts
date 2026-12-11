import { describe, expect, it } from 'vitest'
import { curveNodes, pillarLabel } from './curves'

describe('curveNodes', () => {
  it("reads a direct recipe's nodes, and none from a calibrated one", () => {
    const node = { pillar: { Tenor: 2 }, quote: { unit: 'DecimalRate', value: 0.039 } }
    expect(curveNodes({ recipe: { source: { Nodes: [node] } } })).toEqual([node])
    expect(curveNodes({ recipe: { source: { Calibrated: {} } } })).toEqual([])
    expect(curveNodes(undefined)).toEqual([])
  })
  it('labels a pillar by its kind and value', () => {
    expect(pillarLabel({ Tenor: 5 })).toBe('Tenor 5')
    expect(pillarLabel({ Date: '2027-01-15' })).toBe('Date 2027-01-15')
  })
})
