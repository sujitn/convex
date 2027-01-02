import type { MarketOverride, PublishedValuation } from '@convex/api-client'
import { codeWords, formatMeasure, formatPrice, formatBasisPointChange, formatSigned } from './format'
import { isFailed } from './sheet'

// The curves the Live runtime builds, as `GET /api/v1/runtime/curves` shows them and the
// trial of an override shows them without it and with it. Pure, so how a node is read and
// what moved is tested apart from the screen.

/** The override version a curve was built on. */
export interface OverrideVersion {
  version: number
  definition: MarketOverride
}

export type ObservationSide = 'bid' | 'ask' | 'mid'

/** What an observable's source holds. */
export interface Observation extends Partial<Record<ObservationSide, string>> {
  source: string
  quality: string
  source_time: string
}

/** Why a build leaves a node out. */
export type NodeOmission =
  | { kind: 'contract_ended' }
  | { kind: 'no_value'; market_data_key: string }
  | { kind: 'pillar_clash' }
  | { kind: 'refused'; reason: string }

/** One instrument, or supplied value, a curve is built from. */
export interface CurveNode {
  label: string
  market_data_key: string
  side: ObservationSide
  unit: string | null
  /** What its source holds, an overridden node's included. */
  observed: Observation | null
  override: OverrideVersion | null
  /** What an overnight index future's price is adjusted by; none for any other node. */
  convexity: { override: OverrideVersion | null } | null
  /** The value the curve is built on, with the node's spread and the curve's shift. */
  quote: string | null
  omission: NodeOmission | null
  pillar_date: string | null
  /** Years to its pillar; none for a dated one of a curve that is not built. */
  tenor: number | null
  /** Its quote repriced on the curve. */
  repriced_quote: number | null
}

/** A curve's rates at one tenor, as decimals. */
export interface CurveRates {
  tenor: number
  discount_factor: number
  zero_rate: number
  /** The simple rate over the three months from the tenor; none past the curve's end. */
  forward_rate_3m: number | null
}

export interface LiveCurve {
  curve_id: string
  /** Whether another group defines it too, so no result reads it. */
  is_contested: boolean
  shift: OverrideVersion | null
  nodes: CurveNode[]
  built: { version: number; quality: string; rates: CurveRates[] } | null
}

/** A rate past its publication hour and not held, and what it is valued on meanwhile. */
export interface LateFixing {
  index_id: string
  observation_date: string
  stand_in: 'projected' | { carried: { from: string } } | null
}

export interface LiveCurveGroup {
  curve_group_id: string
  status:
    | 'built'
    | 'left_out'
    | 'failed'
    | 'awaiting_first_build'
    | 'not_required'
    | 'not_in_force'
    | 'runtime_stopped'
  /** Why no result is priced on it, where it failed or was left out. */
  reason?: string
  values_read_at: string | null
  late_fixings: LateFixing[]
  curves: LiveCurve[]
}

/** The curve groups of the set the runtime reads, at the server's time. */
export interface LiveCurveGroups {
  evaluated_at: string
  /** None where the runtime builds no curve. */
  set_id: string | null
  groups: LiveCurveGroup[]
}

/** A curve and the group it is built with. */
export interface GroupedCurve {
  group: LiveCurveGroup
  curve: LiveCurve
}

/** `curveId` among `groups`; none where no group shows it. */
export function findCurve(groups: readonly LiveCurveGroup[], curveId: string): GroupedCurve | null {
  for (const group of groups) {
    const curve = group.curves.find((candidate) => candidate.curve_id === curveId)
    if (curve) return { group, curve }
  }
  return null
}

/** Every override a group's build read: its curves' shifts, and their nodes' values and convexities. */
export function overridesRead({ curves }: LiveCurveGroup): OverrideVersion[] {
  return curves
    .flatMap((curve) => [curve.shift, ...curve.nodes.flatMap((node) => [node.override, node.convexity?.override])])
    .filter((read) => read !== null && read !== undefined)
}

/** Each curve a result was priced on, with its version. */
export function curveInputs(valuation: PublishedValuation): { id: string; version: number }[] {
  return valuation.result.provenance.input_versions.filter((input) => input.kind === 'curve')
}

/**
 * The latest version of each curve `valuations` were priced on and whether any failed, as
 * text that changes when either does: a new build names a new version, and a result whose
 * curve is not built fails and names none.
 */
export function curvesRead(valuations: Iterable<PublishedValuation>): string {
  const latest = new Map<string, number>()
  let isAnyFailed = false
  for (const valuation of valuations) {
    for (const { id, version } of curveInputs(valuation)) latest.set(id, Math.max(version, latest.get(id) ?? 0))
    isAnyFailed ||= isFailed(valuation)
  }
  const versions = [...latest].map(([id, version]) => `${id}@${version}`).sort()
  return `${versions.join(',')}|${isAnyFailed}`
}

/** A rate the screen draws: its field, its name and how it reads. */
export interface RateMeasure {
  key: 'forward_rate_3m' | 'zero_rate' | 'discount_factor'
  label: string
  /** What its value is multiplied by to be shown, in which unit and at how many decimals. */
  scale: number
  unit: string
  places: number
  /** How a change in it is written, and in which unit. */
  formatChange: (change: number) => string
  changeUnit: string
}

const RATE = { scale: 100, unit: '%', places: 3, formatChange: formatBasisPointChange, changeUnit: ' bp' }

export const FORWARD_RATE: RateMeasure = { key: 'forward_rate_3m', label: 'Three-month forward', ...RATE }
export const ZERO_RATE: RateMeasure = { key: 'zero_rate', label: 'Zero rate', ...RATE }
export const DISCOUNT_FACTOR: RateMeasure = {
  key: 'discount_factor',
  label: 'Discount factor',
  scale: 1,
  unit: '',
  places: 4,
  formatChange: (change) => formatSigned(change, 4),
  changeUnit: '',
}

/** The rates drawn, the one that shows a bad quote most first. */
export const RATE_MEASURES: readonly RateMeasure[] = [FORWARD_RATE, ZERO_RATE, DISCOUNT_FACTOR]

/** A rate as it is shown, less its unit. */
export function formatRate({ scale, places }: RateMeasure, value: number): string {
  return (value * scale).toFixed(places)
}

/** A change in a rate with its unit: basis points, or a discount factor's own. */
export function formatRateChange({ formatChange, changeUnit }: RateMeasure, change: number): string {
  return `${formatChange(change)}${changeUnit}`
}

/** Two tenors of one curve closer than this are one: less than a thousandth of a day. */
const SAME_TENOR_YEARS = 1e-6

/** The curve's rates at `tenor`, which is one of its nodes' or sampled tenors. */
export function ratesAt(curve: LiveCurve | null | undefined, tenor: number | null): CurveRates | undefined {
  if (tenor === null) return undefined
  return curve?.built?.rates.find((rates) => Math.abs(rates.tenor - tenor) < SAME_TENOR_YEARS)
}

/** Every tenor any of `curves` is sampled at, in order: an override can lengthen a curve. */
export function sampledTenors(curves: readonly (LiveCurve | null)[]): number[] {
  const tenors = curves.flatMap((curve) => curve?.built?.rates.map((rates) => rates.tenor) ?? []).sort((a, b) => a - b)
  return tenors.filter((tenor, index) => tenor - (tenors[index - 1] ?? -Infinity) >= SAME_TENOR_YEARS)
}

/** How far a rate at `tenor` moved between two builds, as a decimal; none where either lacks it. */
export function rateChange(
  before: LiveCurve | null | undefined,
  after: LiveCurve | null | undefined,
  tenor: number | null,
  key: RateMeasure['key'],
): number | null {
  const from = ratesAt(before, tenor)?.[key] ?? null
  const to = ratesAt(after, tenor)?.[key] ?? null
  return from === null || to === null ? null : to - from
}

/** Where a rate moved most between two builds, and by how much as a decimal. */
export function largestChange(
  before: LiveCurve,
  after: LiveCurve,
  key: RateMeasure['key'],
): { tenor: number; change: number } | null {
  let largest: { tenor: number; change: number } | null = null
  for (const { tenor } of after.built?.rates ?? []) {
    const change = rateChange(before, after, tenor, key)
    if (change !== null && (largest === null || Math.abs(change) > Math.abs(largest.change))) largest = { tenor, change }
  }
  return largest
}

/** Years to the pillar of the node `label`, from the first of `builds` that places it: one not built places no dated node. */
export function nodeTenor(label: string, builds: readonly (LiveCurve | null | undefined)[]): number | null {
  const tenors = builds.map((build) => build?.nodes.find((node) => node.label === label)?.tenor ?? null)
  return tenors.find((tenor) => tenor !== null) ?? null
}

/** How a node's observable is quoted. */
interface NodeUnit {
  /** What a typed value is, with an example. */
  hint: string
  format: (value: number) => string
  /** Basis points of rate one unit is worth; none where its change is read in the unit itself. */
  basisPoints?: number
}

/** Rates to a hundredth of a basis point, finer than a bond's yield: a curve is fitted to them. */
const NODE_UNITS: Record<string, NodeUnit> = {
  decimal_rate: { hint: 'decimal rate, 0.0395 for 3.95%', format: (rate) => (rate * 100).toFixed(4), basisPoints: 10_000 },
  percent_rate: { hint: 'rate in percent', format: (rate) => rate.toFixed(4), basisPoints: 100 },
  future_price100_minus_rate: { hint: 'price, 100 less the rate', format: (price) => price.toFixed(4), basisPoints: -100 },
  spread_basis_points: { hint: 'basis points', format: (spread) => spread.toFixed(2), basisPoints: 1 },
  upfront_fraction: { hint: 'fraction of notional', format: (upfront) => upfront.toFixed(6) },
  price_per100: { hint: 'price per 100', format: formatPrice },
  forward_points: { hint: 'forward points', format: (points) => points.toFixed(2) },
  exchange_rate: { hint: 'exchange rate', format: (rate) => rate.toFixed(5) },
}

function nodeUnit(unit: string | null): NodeUnit {
  return (unit === null ? undefined : NODE_UNITS[unit]) ?? { hint: codeWords(unit ?? ''), format: (value) => formatMeasure(value, unit ?? '') }
}

/** What a value typed for a node is. */
export function unitHint(unit: string | null): string {
  return nodeUnit(unit).hint
}

/** A node's value as its market quotes it: a rate in percent, a future by its price. */
export function formatNodeValue(value: number | string, unit: string | null): string {
  return nodeUnit(unit).format(Number(value))
}

/** How far `to` is from `from`, in basis points of rate where the unit has them. */
export function formatNodeChange(from: string, to: string, unit: string | null): string {
  const { basisPoints: worth } = nodeUnit(unit)
  const change = Number(to) - Number(from)
  if (worth === undefined) return formatSigned(change, 6)
  return `${formatSigned(change * worth, 1)} bp`
}

/** The value of the side a node reads that its source holds. */
export function observedValue(node: CurveNode): string | undefined {
  return node.observed?.[node.side]
}

/** Why a node is left out, in a line. */
export function omissionText(omission: NodeOmission): string {
  switch (omission.kind) {
    case 'contract_ended':
      return 'contract ended'
    case 'no_value':
      return `no value of ${omission.market_data_key}`
    case 'pillar_clash':
      return 'left out: its pillar is too close to another'
    case 'refused':
      return omission.reason
  }
}

/** Whether results are priced on a group, as the screen words it. */
export const GROUP_STATUS: Record<LiveCurveGroup['status'], { text: string; tone: string }> = {
  built: { text: 'built', tone: 'text-emerald-400' },
  left_out: { text: 'left out: no result is priced on it', tone: 'text-amber-300' },
  failed: { text: 'failed: nothing is priced on it', tone: 'text-red-400' },
  awaiting_first_build: { text: 'awaiting its first build: results read the stored curves', tone: 'text-amber-300' },
  not_required: { text: 'not built: the configuration requires none of its curves', tone: 'text-slate-500' },
  not_in_force: { text: 'not in force', tone: 'text-slate-500' },
  runtime_stopped: { text: 'the runtime has stopped', tone: 'text-red-400' },
}

/** A late rate, and what it is valued on meanwhile, in a line. */
export function lateFixingText({ index_id, observation_date, stand_in }: LateFixing): string {
  let meanwhile = 'nothing may stand in for it'
  if (stand_in === 'projected') meanwhile = 'projected by the curve meanwhile'
  else if (stand_in !== null) meanwhile = `carried from ${stand_in.carried.from} meanwhile`
  return `${index_id} for ${observation_date} is late: ${meanwhile}`
}

/** A tenor as an axis and a readout name it: weeks and months short of a year, then years. */
export function formatTenor(years: number): string {
  if (years < 1 / 12) return `${Math.round(years * 52)}W`
  if (years < 1) return `${Math.round(years * 12)}M`
  return `${Number(years.toFixed(2))}Y`
}
