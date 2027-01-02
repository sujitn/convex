import type { OverrideRecord, PublishedValuation } from '@convex/api-client'
import type { BookSummary, RiskMeasure } from './books'
import { curveInputs, curvesRead, overridesRead, type LiveCurveGroup } from './curves'
import type { LimitStatus } from './limits'
import { targetKey, type RebuiltGroups } from './overrides'
import { isFailed, measure } from './sheet'

// What moved when an override was approved: the results and the book summaries held just
// before, against those held once every bond on the curve is priced on its new build. The
// feed moves prices between the two as well, so the screen says so. Pure, so when the new
// build has landed and what moved are tested apart from the screen.

/** The latest result of each bond and summary of each book, held at one time. */
export interface HeldResults {
  /** When they were held, in milliseconds. */
  at: number
  valuations: ReadonlyMap<string, PublishedValuation>
  summaries: ReadonlyMap<string, BookSummary>
}

/** The version of each curve to look for. */
type CurveVersions = ReadonlyMap<string, number>

/** The version of each curve built in `groups`. */
function builtVersions(groups: readonly LiveCurveGroup[]): CurveVersions {
  const curves = groups.flatMap((group) => group.curves)
  return new Map(curves.flatMap(({ curve_id, built }) => (built ? [[curve_id, built.version] as const] : [])))
}

/** How a result stands against `curves`: priced on none of them, on an older build of one, or on these builds or later. */
type Standing = 'elsewhere' | 'older' | 'current'

function standing(valuation: PublishedValuation, curves: CurveVersions): Standing {
  const inputs = curveInputs(valuation).filter((input) => curves.has(input.id))
  if (inputs.length === 0) return 'elsewhere'
  return inputs.some(({ id, version }) => version < (curves.get(id) ?? 0)) ? 'older' : 'current'
}

/**
 * Whether the results held have moved to `curves`: none is on an older build, and some are on
 * these where any was before. A result that had failed may have been on them, since it does
 * not say which curve it lacked.
 */
function haveResultsLanded(before: HeldResults, held: HeldResults, curves: CurveVersions): boolean {
  const standings = [...held.valuations.values()].map((valuation) => standing(valuation, curves))
  if (standings.includes('older')) return false
  const isAnyAwaited = [...before.valuations.values()].some((then) => isFailed(then) || standing(then, curves) !== 'elsewhere')
  return !isAnyAwaited || standings.includes('current')
}

const calculatedAt = (valuation: PublishedValuation) => Date.parse(valuation.result.provenance.calculated_at)

/** The bonds that had failed and have not been calculated since: some follow a repaired curve later than others. */
function failedNotCalculatedSince(before: HeldResults, held: HeldResults): string[] {
  const isBehind = ([instrumentId, then]: [string, PublishedValuation]) => {
    const now = held.valuations.get(instrumentId)
    return isFailed(then) && (now === undefined || calculatedAt(now) <= calculatedAt(then))
  }
  return [...before.valuations].filter(isBehind).map(([instrumentId]) => instrumentId)
}

/** When the last of the results on `curves` was calculated, in milliseconds; none where no result is on them. */
function lastCalculatedAt(held: HeldResults, curves: CurveVersions): number | null {
  const current = [...held.valuations.values()].filter((valuation) => standing(valuation, curves) === 'current')
  return current.length === 0 ? null : Math.max(...current.map(calculatedAt))
}

/** The books last evaluated before `time`, in milliseconds: one with no bond on the new curves may stay so. */
function booksBefore(held: HeldResults, time: number | null): string[] {
  if (time === null) return []
  return [...held.summaries].filter(([, summary]) => Date.parse(summary.evaluated_at) < time).map(([bookId]) => bookId)
}

/** What an approval moved: what was held just before it against what was held on the curves built with it. */
export interface ApprovalEffect {
  /** The time between the two, in seconds. */
  seconds: number
  /** Whether every result had moved to the new curves. */
  hasLanded: boolean
  /** The bonds that had failed and have not been calculated since, for this curve or another reason. */
  bondsBehind: string[]
  /** The books not evaluated since. */
  booksBehind: string[]
  bonds: Moved<BondMove>
  books: BookMove[]
  limits: Moved<LimitMove>
}

/** Why there is no effect to show: no result was held before the approval, or none reached its curves in time. */
export type NoEffect = 'no_prior_result' | 'not_landed'

/** How a page reads what follows an approval. */
export interface ApprovalReads {
  /** Read the curves, giving up after `withinMs`. */
  groups: (withinMs: number) => Promise<readonly LiveCurveGroup[]>
  held: () => HeldResults
  /** Wait a moment before looking again. */
  pause: () => Promise<void>
  now: () => number
}

/** The longest the page waits for the curves and the results to follow an approval. */
const LANDED_WITHIN_MS = 5000
/** The longest it then waits for the slower bonds and the books, whose summaries go out at most four a second. */
const SETTLED_WITHIN_MS = 1000
/** How often the curves are read while no result names a new one, as where no bond is on them. */
const UNPROMPTED_READ_MS = 500

/** Whether a build of `group` read the override `approved`, or a later version of it. */
function isBuiltOn(group: LiveCurveGroup, approved: OverrideRecord): boolean {
  const key = targetKey(approved.definition.definition.target)
  return overridesRead(group).some((read) => read.version >= approved.version && targetKey(read.definition.target) === key)
}

/**
 * What an approval of `approved` moved, once the results on the curves of `rebuilt` are
 * priced with it, or why that is not known; `before` was held just before the approval. The
 * curves are read when a result names a new one, so their build is looked for at the
 * stream's pace, and a read that fails is made again.
 */
export async function effectOnceLanded(
  before: HeldResults,
  rebuilt: RebuiltGroups,
  approved: OverrideRecord,
  { groups, held, pause, now }: ApprovalReads,
): Promise<ApprovalEffect | NoEffect> {
  if (before.valuations.size === 0) return 'no_prior_result'
  const landsBy = now() + LANDED_WITHIN_MS
  let curves: CurveVersions = new Map()
  let named = curvesRead(before.valuations.values())
  let readsBy = now() + UNPROMPTED_READ_MS
  let hasLanded = false
  while (!hasLanded && now() < landsBy) {
    const naming = curvesRead(held().valuations.values())
    if (curves.size === 0 && (naming !== named || now() >= readsBy)) {
      const read = await groups(landsBy - now()).catch(() => [])
      const builtOn = read.filter((group) => isBuiltOn(group, approved)).map((group) => group.curve_group_id)
      if (rebuilt.readingGroupIds.every((groupId) => builtOn.includes(groupId))) {
        curves = builtVersions(read.filter((group) => rebuilt.groupIds.includes(group.curve_group_id)))
      }
      named = naming
      readsBy = now() + UNPROMPTED_READ_MS
    }
    hasLanded = curves.size > 0 && haveResultsLanded(before, held(), curves)
    if (!hasLanded) await pause()
  }
  if (!hasLanded && lastCalculatedAt(held(), curves) === null) return 'not_landed'
  const settlesBy = now() + SETTLED_WITHIN_MS
  while (failedNotCalculatedSince(before, held()).length > 0 && now() < settlesBy) await pause()
  // Taken once: the feed prices these bonds again meanwhile, and the books would never catch up.
  const pricedAt = lastCalculatedAt(held(), curves)
  while (booksBefore(held(), pricedAt).length > 0 && now() < settlesBy) await pause()
  const after = held()
  return {
    seconds: (after.at - before.at) / 1000,
    hasLanded,
    bondsBehind: failedNotCalculatedSince(before, after),
    booksBehind: booksBefore(after, pricedAt),
    bonds: bondMoves(before, after, curves),
    books: bookMoves(before, after),
    limits: limitMoves(before, after),
  }
}

/** A number before and after; none on a side with no value. */
export interface Move {
  before: number | null
  after: number | null
}

/** How far a number moved; none unless it had a value on both sides. */
export function changeOf({ before, after }: Move): number | null {
  return before === null || after === null ? null : after - before
}

/** A bond priced on the curve, before and after. */
export interface BondMove {
  instrumentId: string
  /** Its result's status on each side. */
  status: { before: string; after: string }
  cleanPrice: Move
  yield: Move
}

/** Its largest first; a move from or to no value before any other. */
function byLargestChange<T>(moves: T[], move: (row: T) => Move): T[] {
  const size = (row: T) => Math.abs(changeOf(move(row)) ?? Infinity)
  return [...moves].sort((a, b) => (size(a) === size(b) ? 0 : size(b) - size(a)))
}

/** A measure of a result that did not fail; never the last good value of one that did. */
function resultMeasure(valuation: PublishedValuation, ...names: string[]): number | null {
  if (isFailed(valuation)) return null
  for (const name of names) {
    const found = measure(valuation, name)
    if (found) return Number(found.value.value)
  }
  return null
}

/** Rows that moved, and how many did not. */
export interface Moved<Row> {
  moved: Row[]
  unmovedCount: number
}

const hasMoved = ({ before, after }: Move) => before !== after

/** Each bond priced on `curves` before or after that moved, the price that moved most first. */
export function bondMoves(before: HeldResults, after: HeldResults, curves: CurveVersions): Moved<BondMove> {
  const moves: BondMove[] = []
  for (const [instrumentId, now] of after.valuations) {
    const then = before.valuations.get(instrumentId)
    if (!then || (standing(now, curves) === 'elsewhere' && standing(then, curves) === 'elsewhere')) continue
    const move = (...names: string[]) => ({ before: resultMeasure(then, ...names), after: resultMeasure(now, ...names) })
    moves.push({
      instrumentId,
      status: { before: then.result.status, after: now.result.status },
      cleanPrice: move('clean_price_mid'),
      yield: move('ytm_mid', 'ytw_mid'),
    })
  }
  const moved = moves.filter((bond) => hasMoved(bond.cleanPrice) || hasMoved(bond.yield))
  return { moved: byLargestChange(moved, (bond) => bond.cleanPrice), unmovedCount: moves.length - moved.length }
}

/** A book, before and after. */
export interface BookMove {
  bookId: string
  currency: string | undefined
  marketValue: Move
  dv01: Move
}

const known = (risk: RiskMeasure) => (risk.status === 'known' ? Number(risk.value) : null)

/** Each book whose value or DV01 moved, the value that moved most first. */
export function bookMoves(before: HeldResults, after: HeldResults): BookMove[] {
  const moves: BookMove[] = []
  for (const [bookId, now] of after.summaries) {
    const then = before.summaries.get(bookId)
    if (!then) continue
    const move = (name: 'market_value' | 'dv01') => {
      const value = (summary: BookSummary) => (summary.risk.status === 'measured' ? known(summary.risk[name]) : null)
      return { before: value(then), after: value(now) }
    }
    const book = { bookId, currency: now.currency, marketValue: move('market_value'), dv01: move('dv01') }
    if (hasMoved(book.marketValue) || hasMoved(book.dv01)) moves.push(book)
  }
  return byLargestChange(moves, (book) => book.marketValue)
}

/** A limit whose value or status moved. */
export interface LimitMove {
  bookId: string
  /** The version of the book's limit set. */
  setVersion: number | undefined
  limitId: string
  value: { before?: string; after?: string }
  status: { before: LimitStatus; after: LimitStatus }
}

/**
 * Each limit whose value or status moved, by book and in its set's order, and how many did
 * not. A book whose limit set changed between has none to compare: another version may give
 * a limit's id another measure.
 */
export function limitMoves(before: HeldResults, after: HeldResults): Moved<LimitMove> {
  const moved: LimitMove[] = []
  let unmovedCount = 0
  for (const [bookId, now] of after.summaries) {
    const then = before.summaries.get(bookId)
    if (!then || then.limit_set_version !== now.limit_set_version) continue
    const limits = new Map(then.limits.map((limit) => [limit.limit_id, limit]))
    for (const limit of now.limits) {
      const held = limits.get(limit.limit_id)
      if (!held) continue
      if (held.value === limit.value && held.status === limit.status) unmovedCount += 1
      else {
        moved.push({
          bookId,
          setVersion: now.limit_set_version,
          limitId: limit.limit_id,
          value: { before: held.value, after: limit.value },
          status: { before: held.status, after: limit.status },
        })
      }
    }
  }
  return { moved, unmovedCount }
}
