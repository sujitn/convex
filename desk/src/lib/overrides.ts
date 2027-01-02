import {
  writeHeaders,
  type CallOptions,
  type MarketOverride,
  type OverrideList,
  type OverrideProposal,
  type OverrideReason,
  type OverrideRecord,
  type OverrideTarget,
} from '@convex/api-client'
import {
  findCurve,
  formatRateChange,
  formatTenor,
  FORWARD_RATE,
  largestChange,
  overridesRead,
  ZERO_RATE,
  type GroupedCurve,
  type LiveCurveGroup,
  type RateMeasure,
} from './curves'

// The overrides of the set the Live runtime reads, as the desk sets them: a value tried on
// the curves, proposed, approved and ended early. Pure, so what each route is sent is
// tested apart from the screen.

/** The body the trial, propose and set routes take. */
export interface OverrideRequest {
  set_id: string
  target: OverrideTarget
  value: MarketOverride['value']
  reason: OverrideReason
  note?: string
  expires_at: string
}

/** The curves an override would move, without it and with it, as the trial route answers. */
export interface OverrideTrial {
  /** The group it would leave with no curve, for which the server refuses it. */
  broken_group: { curve_group_id: string; reason: string } | null
  /** Each group it moves; none where no curve the runtime builds takes it. */
  groups: { before: LiveCurveGroup; after: LiveCurveGroup }[]
}

/** The reasons a person gives; a desk's mark has a route of its own. */
export const OVERRIDE_REASONS: readonly { reason: Exclude<OverrideReason, 'desk_mark'>; label: string }[] = [
  { reason: 'source_error', label: 'The source is wrong' },
  { reason: 'stale_source', label: 'The source has stopped' },
  { reason: 'unquoted', label: 'No source quotes it' },
  { reason: 'price_verification', label: 'Price verification' },
]

const MINUTE_MS = 60_000
const HOUR_MS = 60 * MINUTE_MS

/** How long an override may be set for, each from when it is sent. */
export const OVERRIDE_TERMS: readonly { label: string; milliseconds: number }[] = [
  { label: '5 minutes', milliseconds: 5 * MINUTE_MS },
  { label: '30 minutes', milliseconds: 30 * MINUTE_MS },
  { label: '1 hour', milliseconds: HOUR_MS },
  { label: '4 hours', milliseconds: 4 * HOUR_MS },
  { label: '24 hours', milliseconds: 24 * HOUR_MS },
]

/** The term a ticket starts with. */
export const DEFAULT_TERM_MS = HOUR_MS

/** How far ahead of the server's time an override ended now expires: long enough to arrive. */
const END_NOW_MS = 2000

/** The server's subject for a caller with no identity, as under local development. */
const NO_IDENTITY = 'local-development'

/** What an override replaces, as one text, so two targets compare. */
export function targetKey(target: OverrideTarget): string {
  switch (target.kind) {
    case 'observation':
      return `observation|${target.market_data_key}`
    case 'curve_node':
      return `curve_node|${target.curve_id}|${target.label}`
    case 'curve_shift':
      return `curve_shift|${target.curve_id}`
    case 'bond_level':
      return `bond_level|${target.instrument_id}`
  }
}

/** What an override replaces, as a desk names it. */
export function targetLabel(target: OverrideTarget): string {
  switch (target.kind) {
    case 'observation':
      return target.market_data_key
    case 'curve_node':
      return `${target.label} of ${target.curve_id}`
    case 'curve_shift':
      return `shift of ${target.curve_id}`
    case 'bond_level':
      return target.instrument_id
  }
}

/** Whether an override can move a curve; a bond's level moves none. */
function movesCurves({ target }: MarketOverride): boolean {
  return target.kind !== 'bond_level'
}

/** The override a proposal would set. */
export function proposedOverride(proposal: OverrideProposal): MarketOverride {
  return proposal.definition.definition.change.definition
}

/** The list less the desk's marks and every other bond's level. */
export function curveOverrides({ overrides, proposals }: OverrideList): OverrideList {
  return {
    overrides: overrides.filter((record) => movesCurves(record.definition.definition)),
    proposals: proposals.filter((proposal) => movesCurves(proposedOverride(proposal))),
  }
}

/** Whether `override` is in force at `now`, in milliseconds. */
export function isInForce(override: MarketOverride, now: number): boolean {
  return Date.parse(override.effective.until) > now
}

/** The override of `target` in force at `now`, in milliseconds: a change to it names its version. */
export function overrideInForce(overrides: readonly OverrideRecord[], target: OverrideTarget, now: number): OverrideRecord | undefined {
  const wanted = targetKey(target)
  return overrides.find(({ definition: { definition: held } }) => targetKey(held.target) === wanted && isInForce(held, now))
}

/** The open proposal to override `target`. */
export function openProposal(proposals: readonly OverrideProposal[], target: OverrideTarget): OverrideProposal | undefined {
  return proposals.find((proposal) => targetKey(proposedOverride(proposal).target) === targetKey(target))
}

/** What the routes are sent to try, propose or set an override until `expiresAt`, in milliseconds. */
export function overrideRequest(
  { set_id, target, value, reason, note }: Omit<OverrideRequest, 'expires_at'>,
  expiresAt: number,
): OverrideRequest {
  return { set_id, target, value, reason, ...(note ? { note } : {}), expires_at: new Date(expiresAt).toISOString() }
}

/** What the trial is sent to try a proposal. */
export function proposedRequest(proposal: OverrideProposal): OverrideRequest {
  const override = proposedOverride(proposal)
  return overrideRequest(override, Date.parse(override.effective.until))
}

/** What ends `record` just after `now`, the server's time in milliseconds: its own value, expiring. */
export function endNowRequest(record: OverrideRecord, now: number): OverrideRequest {
  return overrideRequest(record.definition.definition, now + END_NOW_MS)
}

/** What approves or withdraws `proposal`, at its version. */
export function decisionRequest(
  proposal: OverrideProposal,
  decision: 'approve' | 'withdraw',
  idempotencyKey: string,
): { path: string; options: CallOptions } {
  const { set_id, target } = proposedOverride(proposal)
  return {
    path: `/api/v1/market/overrides/${decision}`,
    options: { method: 'POST', body: { set_id, target }, headers: writeHeaders(idempotencyKey, proposal.version) },
  }
}

/** Whether two requests ask for one value of one target, whenever each would end. */
export function isSameValue(a: OverrideRequest, b: Pick<OverrideRequest, 'set_id' | 'target' | 'value'>): boolean {
  return (
    a.set_id === b.set_id &&
    targetKey(a.target) === targetKey(b.target) &&
    a.value.value === b.value.value &&
    a.value.unit === b.value.unit
  )
}

/** Whether the server knew no identity for who proposed: then one person may approve too. */
export function isWithoutIdentity(proposal: OverrideProposal): boolean {
  return proposal.definition.definition.proposed_by === NO_IDENTITY
}

/** A curve without the override tried and with it, each in its group; none where the trial does not move it. */
export interface TriedCurve {
  before: GroupedCurve
  after: GroupedCurve
}

/** `curveId` as a trial has it. */
export function triedCurve(trial: OverrideTrial, curveId: string): TriedCurve | null {
  const before = findCurve(trial.groups.map((group) => group.before), curveId)
  const after = findCurve(trial.groups.map((group) => group.after), curveId)
  return before && after && { before, after }
}

/**
 * The groups an approval of an override of `target` gives new curves, by its trial: each it
 * moves and leaves built, where one of them reads it. None does where another override
 * stands in its place, as a node's own does for its observable's.
 */
export function groupsRebuilt(trial: OverrideTrial, target: OverrideTarget): Set<string> {
  const built = trial.groups.map((group) => group.after).filter((group) => group.status === 'built')
  const isRead = built.flatMap(overridesRead).some((read) => targetKey(read.definition.target) === targetKey(target))
  return new Set(isRead ? built.map((group) => group.curve_group_id) : [])
}

/** What a trial found, in a line, and whether it leaves a group with no curve. */
export function trialFinding(trial: OverrideTrial, tried: TriedCurve | null): { text: string; isBroken: boolean } {
  const { broken_group: broken, groups } = trial
  if (broken) {
    return { text: `It would leave group ${broken.curve_group_id} with no curve, so it is refused: ${broken.reason}`, isBroken: true }
  }
  if (groups.length === 0) return { text: 'No curve the runtime builds takes it.', isBroken: false }
  const failed = groups.find(({ after }) => after.status === 'failed')?.after
  if (failed) return { text: `Group ${failed.curve_group_id} is still not built: ${failed.reason ?? ''}`, isBroken: true }
  if (!tried) return { text: 'It does not move the curve shown.', isBroken: false }
  if (!tried.before.curve.built) return { text: 'With it the curve is built again.', isBroken: false }
  const moved = [FORWARD_RATE, ZERO_RATE].flatMap((measure) => largestChangeText(tried, measure))
  return { text: moved.join(' · '), isBroken: false }
}

function largestChangeText({ before, after }: TriedCurve, measure: RateMeasure): string[] {
  const largest = largestChange(before.curve, after.curve, measure.key)
  return largest ? [`${measure.label} moves most at ${formatTenor(largest.tenor)}: ${formatRateChange(measure, largest.change)}`] : []
}
