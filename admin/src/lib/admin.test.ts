import { describe, expect, it } from 'vitest'
import { readExact, writeExact, type MasterRecord } from '@convex/api-client'
import {
  bondEditCommand,
  writeHeaders,
  etagVersion,
  formatMeasure,
  masterEditCommand,
  masterLabel,
  newIdempotencyKey,
  restartState,
} from './admin'

const calendar: MasterRecord = {
  version: 3,
  recorded_at: '2026-10-07T12:00:00Z',
  definition: { kind: 'calendar', definition: { calendar_id: 'calendar-example', code: 'weekends_only' } },
}

describe('restartState', () => {
  it('reports a restart-required activation the runtime has not accepted', () => {
    expect(restartState({ activation_revision: 3, desired_activation_revision: 3 }, 4)).toBe('pending_restart')
  })
  it('reports current, applying and unknown', () => {
    expect(restartState({ activation_revision: 4, desired_activation_revision: 4 }, 4)).toBe('current')
    expect(restartState({ activation_revision: 3, desired_activation_revision: 4 }, 4)).toBe('applying')
    expect(restartState({ activation_revision: null, desired_activation_revision: null }, null)).toBe('unknown')
  })
})

describe('edit commands', () => {
  it('replace a master resource whole at its current version', () => {
    expect(masterEditCommand(calendar, 'k')).toEqual({
      idempotency_key: 'k',
      changes: [],
      master_changes: [{ expected_version: 3, definition: calendar.definition }],
    })
    expect(masterLabel(calendar)).toBe('calendar-example')
    const observable = {
      ...calendar,
      definition: { kind: 'observable', definition: { market_data_key: 'ois:USD.SOFR:5Y', kind: { kind: 'ois' } } },
    }
    expect(masterLabel(observable)).toBe('ois:USD.SOFR:5Y')
    const binding = {
      ...calendar,
      definition: {
        kind: 'source_binding',
        definition: { market_data_key: 'ois:USD.SOFR:5Y', source: 'rates-feed' },
      },
    }
    expect(masterLabel(binding)).toBe('ois:USD.SOFR:5Y · rates-feed')
    const level = {
      ...calendar,
      definition: {
        kind: 'inflation_index_level',
        definition: { index_id: 'US.CPI', month: { year: 2026, month: 9 }, level: '330.000' },
      },
    }
    expect(masterLabel(level)).toBe('US.CPI · 2026-09')
    const rule = (selector: object) => ({
      ...calendar,
      definition: { kind: 'market_data_rule', definition: { selector, max_age_ms: 500 } },
    })
    expect(masterLabel(rule({ source: 'rates-feed' }))).toBe('every observable · rates-feed')
    expect(masterLabel(rule({ market_data_key: 'ois:USD.SOFR:5Y' }))).toBe('ois:USD.SOFR:5Y · every source')
  })
  it('update a bond at the version its ETag names', () => {
    expect(etagVersion('"7"')).toBe(7)
    expect(etagVersion('7')).toBeNull()
    expect(etagVersion('"0"')).toBeNull()
    expect(etagVersion(null)).toBeNull()
    expect(bondEditCommand({ instrument_id: 'X' }, 7, 'k')).toEqual({
      idempotency_key: 'k',
      changes: [{ kind: 'update', expected_version: 7, bond: { instrument_id: 'X' } }],
    })
  })
})

describe('exact JSON', () => {
  it('keeps the written scale of every number', () => {
    const text = '{"version":3,"definition":{"kind":"curve","definition":{"quote":1.0,"rate":0.037,"big":1e21}}}'
    expect(JSON.stringify(JSON.parse(text))).not.toContain('1.0')
    const command = masterEditCommand(readExact(text) as MasterRecord, 'k')
    const written = writeExact(command)
    expect(written).toContain('"quote": 1.0')
    expect(written).toContain('"rate": 0.037')
    expect(written).toContain('"big": 1e21')
    expect(written).toContain('"expected_version": 3')
  })
})

describe('headers and keys', () => {
  it('send If-Match only when the write names an expected revision', () => {
    expect(writeHeaders('k')).toEqual({ 'Idempotency-Key': 'k' })
    expect(writeHeaders('k', 0)).toEqual({ 'Idempotency-Key': 'k', 'If-Match': '0' })
  })
  it('make keys the server accepts', () => {
    const key = newIdempotencyKey('stage')
    expect(key).toMatch(/^[A-Za-z0-9][A-Za-z0-9_.:/-]{0,127}$/)
    expect(newIdempotencyKey('stage')).not.toBe(key)
  })
  it('show decimal strings exactly and round floats for display', () => {
    expect(formatMeasure({ value: '99.5413', unit: 'price_per_100' })).toBe('99.5413 price_per_100')
    expect(formatMeasure({ value: 0.055291869588800675, unit: 'decimal_rate' })).toBe('0.05529187 decimal_rate')
  })
})
