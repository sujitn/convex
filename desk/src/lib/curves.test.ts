import type { PublishedValuation } from '@convex/api-client'
import { describe, expect, it } from 'vitest'
import {
  curvesRead,
  DISCOUNT_FACTOR,
  findCurve,
  formatNodeChange,
  formatNodeValue,
  formatRateChange,
  formatTenor,
  FORWARD_RATE,
  largestChange,
  lateFixingText,
  observedValue,
  omissionText,
  nodeTenor,
  overridesRead,
  rateChange,
  ratesAt,
  sampledTenors,
  unitHint,
  type CurveNode,
  type LiveCurve,
  type LiveCurveGroup,
  type OverrideVersion,
} from './curves'
import { formatSigned } from './format'
import { tenorAt, tenorPosition, tenorTicks, valueAxis } from './plot'

/** A curve with a zero rate at each tenor, and its three-month forward where it has one. */
function curve(curveId: string, rates: [tenor: number, zero: number, forward: number | null][] | null): LiveCurve {
  return {
    curve_id: curveId,
    is_contested: false,
    shift: null,
    nodes: [],
    built: rates && {
      version: 1,
      quality: 'Valid',
      rates: rates.map(([tenor, zero, forward]) => ({
        tenor,
        zero_rate: zero,
        forward_rate_3m: forward,
        discount_factor: Math.exp(-zero * tenor),
      })),
    },
  }
}

const group = (curves: LiveCurve[]): LiveCurveGroup => ({
  curve_group_id: 'USD',
  status: 'built',
  values_read_at: null,
  late_fixings: [],
  curves,
})

describe('a curve’s rates', () => {
  const before = curve('D.OIS', [[1, 0.04, 0.038], [10, 0.039, 0.0406], [30, 0.041, null]])
  const after = curve('D.OIS', [[1, 0.04, 0.038], [10, 0.0401, 0.0391], [30, 0.0409, null]])

  it('are read at a tenor the curve is sampled at, and at no other', () => {
    expect(ratesAt(before, 10)?.zero_rate).toBe(0.039)
    expect(ratesAt(before, 10 + 1e-9)?.zero_rate).toBe(0.039)
    expect(ratesAt(before, 10.01)).toBeUndefined()
    expect(ratesAt(before, null)).toBeUndefined()
    expect(ratesAt(curve('D.OIS', null), 10)).toBeUndefined()
  })

  it('say where an override moves each most, whichever way', () => {
    const forward = largestChange(before, after, 'forward_rate_3m')
    expect(forward?.tenor).toBe(10)
    expect(forward?.change).toBeCloseTo(-0.0015, 12)
    expect(largestChange(before, after, 'zero_rate')?.change).toBeCloseTo(0.0011, 12)
  })

  it('have no change to or from a curve that is not built', () => {
    const failed = curve('D.OIS', null)
    expect(largestChange(failed, after, 'zero_rate')).toBeNull()
    expect(largestChange(before, failed, 'zero_rate')).toBeNull()
    expect(rateChange(before, after, 30, 'forward_rate_3m')).toBeNull()
  })

  it('show a change of rate in basis points, and a discount factor’s as it is', () => {
    expect(formatRateChange(FORWARD_RATE, -0.0015)).toBe('-15.0 bp')
    expect(formatRateChange(DISCOUNT_FACTOR, -0.0077)).toBe('-0.0077')
  })

  it('are of the group that holds the curve', () => {
    const groups = [group([curve('D.EUR', null)]), group([curve('P.SOFR', null), before])]
    expect(findCurve(groups, 'D.OIS')).toEqual({ group: groups[1], curve: before })
    expect(findCurve(groups, 'D.GBP')).toBeNull()
  })
})

describe('a curve’s instrument', () => {
  const node: CurveNode = {
    label: 'SR3H7',
    market_data_key: 'future:SR3H7',
    side: 'mid',
    unit: 'future_price100_minus_rate',
    observed: { source: 'desk-feed', quality: 'Valid', source_time: '2027-01-02T10:00:00Z', bid: '96.0', mid: '96.0494' },
    override: null,
    convexity: null,
    quote: null,
    omission: null,
    pillar_date: null,
    tenor: null,
    repriced_quote: null,
  }

  it('has the value of the side it reads, where its source holds one', () => {
    expect(observedValue(node)).toBe('96.0494')
    expect(observedValue({ ...node, side: 'ask' })).toBeUndefined()
    expect(observedValue({ ...node, observed: null })).toBeUndefined()
  })

  it('reads as its market quotes it: a rate in percent and a future by its price', () => {
    expect(formatNodeValue('0.0390862', 'decimal_rate')).toBe('3.9086')
    expect(formatNodeValue('96.0494', 'future_price100_minus_rate')).toBe('96.0494')
    expect(formatNodeValue('1.25', null)).toBe('1.25')
  })

  it('moves in basis points of rate, which a future’s price moves against', () => {
    expect(formatNodeChange('0.0390', '0.0400', 'decimal_rate')).toBe('+10.0 bp')
    expect(formatNodeChange('96.05', '96.00', 'future_price100_minus_rate')).toBe('+5.0 bp')
    expect(formatNodeChange('1.10', '1.11', 'exchange_rate')).toBe('+0.010000')
  })

  it('names an unfamiliar unit rather than guess at it', () => {
    expect(unitHint('per_mille_running')).toBe('per mille running')
    expect(formatNodeValue('2.5', 'per_mille_running')).toBe('2.5')
  })

  it('is placed by whichever build places it', () => {
    const on = (tenor: number | null): LiveCurve => ({ ...curve('D.OIS', null), nodes: [{ ...node, tenor }] })
    expect(nodeTenor('SR3H7', [on(null), on(0.45)])).toBe(0.45)
    expect(nodeTenor('SR3H7', [on(0.45), null])).toBe(0.45)
    expect(nodeTenor('SR3H7', [on(null), undefined])).toBeNull()
    expect(nodeTenor('10Y', [on(0.45)])).toBeNull()
  })

  it('reads an override of its value, its convexity or its curve', () => {
    const read = (version: number) => ({ version }) as unknown as OverrideVersion
    const nodes = [{ ...node, override: read(1) }, { ...node, convexity: { override: read(2) } }, node]
    const shifted = group([{ ...curve('D.OIS', null), shift: read(3), nodes }, curve('P.SOFR', null)])
    expect(overridesRead(shifted).map(({ version }) => version)).toEqual([3, 1, 2])
  })

  it('says why the curve leaves it out', () => {
    expect(omissionText({ kind: 'no_value', market_data_key: 'ois:USD.SOFR:10Y' })).toBe('no value of ois:USD.SOFR:10Y')
    expect(omissionText({ kind: 'refused', reason: 'its value has expired' })).toBe('its value has expired')
  })
})

describe('a late rate', () => {
  it('says what it is valued on meanwhile', () => {
    const late = { index_id: 'USD.SOFR', observation_date: '2026-12-31' }
    expect(lateFixingText({ ...late, stand_in: 'projected' })).toBe('USD.SOFR for 2026-12-31 is late: projected by the curve meanwhile')
    expect(lateFixingText({ ...late, stand_in: { carried: { from: '2026-12-30' } } })).toContain('carried from 2026-12-30')
    expect(lateFixingText({ ...late, stand_in: null })).toContain('nothing may stand in for it')
  })
})

describe('the curves results are priced on', () => {
  const priced = (status: string, versions: [id: string, version: number][]) =>
    ({
      result: {
        status,
        provenance: {
          input_versions: [{ kind: 'bond', id: 'D.OIS', version: 9 }, ...versions.map(([id, version]) => ({ kind: 'curve', id, version }))],
        },
      },
    }) as unknown as PublishedValuation

  const one = priced('Complete', [['D.OIS', 5]])
  const newer = priced('Complete', [['D.OIS', 6]])
  const failed = priced('Failed', [])

  it('read the same however many bonds name them, and differ on a new build or a failure', () => {
    const held = curvesRead([one])
    expect(curvesRead([one, one])).toBe(held)
    expect(curvesRead([newer])).not.toBe(held)
    expect(curvesRead([one, failed])).not.toBe(held)
  })

  it('change once as the bonds move to a new build one after another', () => {
    expect(curvesRead([newer, one])).toBe(curvesRead([newer, newer]))
    expect(curvesRead([one, failed, failed])).toBe(curvesRead([one, failed]))
  })
})

describe('the curve charts', () => {
  it('give the short tenors room and name the ones the curve reaches', () => {
    expect(tenorTicks(10)).toEqual([0.5, 1, 2, 3, 5, 7, 10])
    expect(tenorPosition(30, 30)).toBe(1)
    expect(tenorPosition(7.5, 30)).toBe(0.5)
  })

  it('find the tenor nearest the pointer on that axis', () => {
    const tenors = [1, 5, 10, 30]
    expect(tenorAt(0, tenors)).toBe(1)
    expect(tenorAt(tenorPosition(10, 30) + 0.01, tenors)).toBe(10)
    expect(tenorAt(1, tenors)).toBe(30)
    expect(tenorAt(0.5, [])).toBeNull()
  })

  it('hold every value between round ticks', () => {
    const axis = valueAxis([3.63, 4.22], 3)
    expect(axis.ticks.map((tick) => tick.toFixed(axis.places))).toEqual(['3.6', '3.8', '4.0', '4.2', '4.4'])
    expect([axis.low <= 3.63, axis.high >= 4.22]).toEqual([true, true])
  })

  it('have a height for a flat curve, and are ruled no finer than its values are shown to', () => {
    for (const flat of [[4, 4], [0, 0], [4, 4 + 5e-9], [-5e-9, 5e-9], [1 - Number.EPSILON / 2, 1], [-0.5, -0.5 + Number.EPSILON]]) {
      const { low, high, places } = valueAxis(flat, 3)
      expect(high).toBeGreaterThan(low)
      expect([low <= Math.min(...flat), high >= Math.max(...flat), places]).toEqual([true, true, 3])
    }
  })

  it('reach the longest tenor of either curve drawn, each once', () => {
    const toTen = curve('D.OIS', [[1, 0.04, null], [10, 0.04, null]])
    const toThirty = curve('D.OIS', [[1, 0.04, null], [10 + 1e-9, 0.04, null], [30, 0.04, null]])
    expect(sampledTenors([toTen, toThirty])).toEqual([1, 10, 30])
    expect(sampledTenors([curve('D.OIS', null), toTen])).toEqual([1, 10])
    expect(sampledTenors([toTen, null])).toEqual([1, 10])
  })

  it('name a tenor in weeks, months or years', () => {
    expect([1 / 52, 0.25, 1, 10.016].map(formatTenor)).toEqual(['1W', '3M', '1Y', '10.02Y'])
  })
})

describe('a change', () => {
  it('has its sign, and none where it rounds to nothing', () => {
    expect([1.25, -1.25, 0.04, -0.04].map((change) => formatSigned(change, 1))).toEqual(['+1.3', '-1.3', '0.0', '0.0'])
  })
})
