import type { QueryKey } from '@tanstack/react-query'
import type { MasterRecord } from '@convex/api-client'
import { writeHeaders } from './admin'

type Json = Record<string, unknown>

// A proposal is approved or withdrawn through its own kind's route: each route checks its
// own access, and names the resource by its own key.

export type Decision = 'approve' | 'withdraw'

/** The change a proposal would commit. */
export function proposedChange(proposal: MasterRecord): { kind: string; definition: Json } {
  return proposal.definition.definition.change as { kind: string; definition: Json }
}

/** A governed kind's route, and how a change of that kind is named and read back. */
interface GovernedKind {
  path: string
  /** The key naming a change's resource on the route. */
  key: (change: Json) => Json
  /** What a change targets, as an operator names it. */
  target: (change: Json) => string
  /** The screens' reads a decision on a change makes stale. */
  reads: (change: Json) => QueryKey[]
}

/** The screens' reads a calendar's change makes stale: its listing, its proposals and its history. */
export const CALENDAR_READS: QueryKey[] = [['reference', 'calendar'], ['calendar-proposals'], ['master-versions']]

const GOVERNED: Record<string, GovernedKind> = {
  calendar: {
    path: '/api/v1/reference/calendars',
    key: (change) => ({ calendar_id: change.calendar_id }),
    target: (change) => String(change.calendar_id),
    reads: () => CALENDAR_READS,
  },
  market_override: {
    path: '/api/v1/market/overrides',
    key: (change) => ({ set_id: change.set_id, target: change.target }),
    target: (change) => `${String(change.set_id)} · ${overrideTarget(change.target as Json)}`,
    reads: (change) => [['overrides', change.set_id]],
  },
  approval_policy: {
    path: '/api/v1/approval-policies',
    key: (change) => change.governs as Json,
    target: (change) => {
      const governs = change.governs as { governed_kind: string; scope: unknown }
      return `${governs.governed_kind} · ${scopeLabel(governs.scope)}`
    },
    reads: () => [['approval-policies']],
  },
}

export interface DecisionRequest {
  path: string
  /** The resource's key; it holds no number, so plain JSON sends it exactly. */
  body: Json
  headers: Record<string, string>
}

/** Approve or withdraw `proposal` at its version, through its kind's route. */
export function decisionRequest(proposal: MasterRecord, decision: Decision, key: string): DecisionRequest {
  const change = proposedChange(proposal)
  const route = GOVERNED[change.kind]
  if (!route) throw new Error(`no route decides a proposed ${change.kind}`)
  return {
    path: `${route.path}/${decision}`,
    body: route.key(change.definition),
    headers: writeHeaders(key, proposal.version),
  }
}

/** What a proposal changes, as an operator names it. */
export function proposalTarget(proposal: MasterRecord): string {
  const change = proposedChange(proposal)
  return GOVERNED[change.kind]?.target(change.definition) ?? change.kind
}

/** A proposal's identity: its kind, the resource its route names, and its version. */
export function proposalIdentity(proposal: MasterRecord): string {
  const change = proposedChange(proposal)
  return JSON.stringify([change.kind, GOVERNED[change.kind]?.key(change.definition) ?? null, proposal.version])
}

/** The screens' reads a decision on `proposal` makes stale. */
export function readsChangedBy(proposal: MasterRecord): QueryKey[] {
  const change = proposedChange(proposal)
  return GOVERNED[change.kind]?.reads(change.definition) ?? []
}

/** An override's target: the bond, observable, curve node or curve it replaces. */
export function overrideTarget(target: Json): string {
  const parts = Object.entries(target)
    .filter(([name]) => name !== 'kind')
    .map(([, value]) => String(value))
  return `${String(target.kind)} ${parts.join(' ')}`.trim()
}

/** An approval scope: `desk_marks`, `reference_data`, or one set purpose. */
export function scopeLabel(scope: unknown): string {
  if (typeof scope === 'string') return scope
  const [[name, value] = ['', '']] = Object.entries(scope as Json)
  return `${name} ${String(value)}`.trim()
}
