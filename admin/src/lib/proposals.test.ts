import { describe, expect, it } from 'vitest'
import type { MasterRecord } from '@convex/api-client'
import { CALENDAR_READS, decisionRequest, proposalIdentity, proposalTarget, readsChangedBy } from './proposals'

const proposal = (kind: string, definition: Record<string, unknown>): MasterRecord => ({
  version: 3,
  recorded_at: '2026-12-11T09:00:00Z',
  definition: {
    kind: 'proposal',
    definition: { base_version: 1, change: { kind, definition }, proposed_by: 'writer-a' },
  },
})

const calendar = proposal('calendar', { calendar_id: 'USNY', code: 'sifma' })
const override = proposal('market_override', {
  set_id: 'DESK-CLOSE',
  target: { kind: 'curve_node', curve_id: 'D.GOV', label: '5Y' },
  value: { value: '0.041', unit: 'decimal_rate' },
})
const policy = proposal('approval_policy', {
  governs: { governed_kind: 'market_override', scope: { purpose: 'control' } },
  rule: { needs_second_subject: true },
})

describe('decisionRequest', () => {
  it("decides each kind through its own route, naming the resource by the route's key", () => {
    expect(decisionRequest(calendar, 'approve', 'k')).toEqual({
      path: '/api/v1/reference/calendars/approve',
      body: { calendar_id: 'USNY' },
      headers: { 'Idempotency-Key': 'k', 'If-Match': '3' },
    })
    expect(decisionRequest(override, 'withdraw', 'k')).toEqual({
      path: '/api/v1/market/overrides/withdraw',
      body: { set_id: 'DESK-CLOSE', target: { kind: 'curve_node', curve_id: 'D.GOV', label: '5Y' } },
      headers: { 'Idempotency-Key': 'k', 'If-Match': '3' },
    })
    expect(decisionRequest(policy, 'approve', 'k').body).toEqual({
      governed_kind: 'market_override',
      scope: { purpose: 'control' },
    })
    expect(decisionRequest(policy, 'approve', 'k').path).toBe('/api/v1/approval-policies/approve')
  })
  it('refuses a kind no route decides', () => {
    expect(() => decisionRequest(proposal('limit_set', {}), 'approve', 'k')).toThrow('limit_set')
  })
})

describe('proposals', () => {
  it('name what they change', () => {
    expect(proposalTarget(calendar)).toBe('USNY')
    expect(proposalTarget(override)).toBe('DESK-CLOSE · curve_node D.GOV 5Y')
    expect(proposalTarget(policy)).toBe('market_override · purpose control')
  })
  it('are told apart by kind, resource and version', () => {
    expect(proposalIdentity(override)).not.toBe(proposalIdentity({ ...override, version: 4 }))
    expect(proposalIdentity(calendar)).not.toBe(proposalIdentity(policy))
  })
  it('make stale only the reads of the resource decided', () => {
    expect(readsChangedBy(calendar)).toEqual(CALENDAR_READS)
    expect(readsChangedBy(override)).toEqual([['overrides', 'DESK-CLOSE']])
    expect(readsChangedBy(policy)).toEqual([['approval-policies']])
  })
})
