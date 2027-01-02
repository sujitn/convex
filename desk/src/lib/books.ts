import { codeWords, formatSignedAmount } from './format'
import type { LimitStatus, UnknownReason } from './limits'
import { bookTopicSubscription, followTopic, type TopicHandlers } from './stream'

// The book screen's model: each followed book's latest summary from the `book` topic, and
// its P&L since the close by position. Pure, so the merge and the wording are tested apart
// from the screen.

/** The books one subscription names, as a session follows them. */
export const MAX_SUMMARY_BOOKS = 64

/** A risk measure: its value, or why it is not known. */
export type RiskMeasure = { status: 'known'; value: string } | { status: 'unknown'; reason: UnknownReason }

export type BookRisk =
  | {
      status: 'measured'
      market_value: RiskMeasure
      gross_market_value: RiskMeasure
      dv01: RiskMeasure
      cs01: RiskMeasure
      modified_duration: RiskMeasure
      key_rate_dv01: (RiskMeasure & { tenor: string })[]
    }
  | { status: 'unknown'; reason: UnknownReason }

/** Why a book has no P&L since its close. */
export type NoBookPnlReason =
  | 'no_close'
  | 'book_currency_required'
  | 'book_currency_changed'
  | 'settlement_date_unavailable'
  | 'close_settles_later'
  | 'refused'

export type BookPnl =
  | {
      status: 'measured'
      close_version: number
      close_date: string
      pnl: string
      entitled_cash: string
      excluded_count: number
    }
  | { status: 'unknown'; reason: NoBookPnlReason }

/** A `book_summary`: one evaluation of a watched book. */
export interface BookSummary {
  book_id: string
  book_version: number
  limit_set_version?: number
  sequence: number
  monitor_started_at: string
  evaluated_at: string
  currency?: string
  settlement_date?: string
  risk: BookRisk
  pnl: BookPnl
  /** Each limit's status of the moment, its value and use. */
  limits: { limit_id: string; status: LimitStatus; value?: string; utilisation?: string }[]
}

/** Why a position has no P&L since the close. */
export type NoPnlReason =
  | 'added_since_close'
  | 'removed_since_close'
  | 'side_changed'
  | 'unvalued_at_close'
  | 'unvalued_now'
  | 'cash_not_projected'

/** A P&L's parts, each an amount in the book's currency; they add to the P&L exactly. */
export interface PnlParts {
  carry: string
  rates: string
  spread: string
  convexity: string
  residual: string
}

export type PnlPart = keyof PnlParts

/** The parts in the order they add up, as the screen heads them, and what each is. */
export const PNL_PARTS: readonly { part: PnlPart; heading: string; description: string }[] = [
  { part: 'carry', heading: 'Carry', description: "The cash entitled since the close, and the price's change from time alone on the close's level" },
  { part: 'rates', heading: 'Rates', description: "Minus the close's DV01 times the yield's move in bp, less the spread part; none for a floater" },
  { part: 'spread', heading: 'Spread', description: "Minus the close's CS01 times a Z-spread's or a floater's discount margin's move in bp, or its DV01 times a G-spread's" },
  { part: 'convexity', heading: 'Convexity', description: "Half the close's convexity times the dirty value times the yield's move squared" },
  { part: 'residual', heading: 'Residual', description: 'The P&L less the four: cross and higher-order terms, and what the risk does not see' },
]

/** Why a position's P&L is all residual. */
export type UnexplainedReason = 'no_risk_at_close' | 'no_levels_now'

/** The spread a spread part reads. */
export type ExplainedSpread = 'z_spread' | 'g_spread' | 'discount_margin'

/** How a position's P&L was split: by the close's risk, or not at all. */
export type PositionExplain = PnlParts &
  (
    | { basis: 'risk'; spread_type?: ExplainedSpread; is_carry_cash_only: boolean }
    | { basis: 'unexplained'; reason: UnexplainedReason }
  )

/** A face added or removed since the close, and its value at the dirty price now when there is one. */
export interface PositionChange {
  face: string
  value?: string
}

/** A position held at the close or now, as `GET .../pnl` lists it. */
export interface PositionPnl {
  instrument_id: string
  close_face: string
  close_dirty_price?: string
  face: string
  dirty_price?: string
  held_face?: string
  pnl?: string
  entitled_cash?: string
  no_pnl?: NoPnlReason
  explain?: PositionExplain
  position_change?: PositionChange
}

/** P&L since the latest close, by position, as `GET .../pnl` answers. */
export interface BookPnlDetail {
  close: { version: number; close_date: string }
  currency: string
  pnl: string
  entitled_cash: string
  excluded_count: number
  explain: BookExplain
  positions: PositionPnl[]
}

/** A book's parts, each its positions' summed and its residual its P&L less them, and how many of its positions are all residual. */
export type BookExplain = PnlParts & { unexplained_count: number }

/** A close as `POST .../close` answers; only what the screen reports is read. */
export interface BookClose {
  version: number
  close_date: string
  positions: { value: { status: 'valued' | 'unvalued' } }[]
}

/**
 * Whether `summary` is later than `held`: one from a later start of the monitor, or from
 * the same start with a higher sequence. A summary sent at subscription can be newer than
 * one still on its way, so the order they arrive in says nothing.
 */
function isLaterSummary(summary: BookSummary, held: BookSummary | undefined): boolean {
  if (held === undefined) return true
  const started = Date.parse(summary.monitor_started_at) - Date.parse(held.monitor_started_at)
  return started > 0 || (started === 0 && summary.sequence > held.sequence)
}

/** Keep `summary` in `held` if it is the later of its book. */
export function holdLater(held: Map<string, BookSummary>, summary: BookSummary): void {
  if (isLaterSummary(summary, held.get(summary.book_id))) held.set(summary.book_id, summary)
}

/** `summaries` with each of `arrived` kept that is the later of its book; the same map when none is. */
export function withSummaries(
  summaries: ReadonlyMap<string, BookSummary>,
  arrived: Iterable<BookSummary>,
): ReadonlyMap<string, BookSummary> {
  let next: Map<string, BookSummary> | null = null
  for (const summary of arrived) {
    if (!isLaterSummary(summary, (next ?? summaries).get(summary.book_id))) continue
    next ??= new Map(summaries)
    next.set(summary.book_id, summary)
  }
  return next ?? summaries
}

/** What is held of `followedIds` only, as of the books or the bonds still followed. */
export function onlyFollowed<T>(held: ReadonlyMap<string, T>, followedIds: readonly string[]): Map<string, T> {
  const followed = new Set(followedIds)
  return new Map([...held].filter(([id]) => followed.has(id)))
}

/** The `subscribe_books` message for `bookIds`, at most [`MAX_SUMMARY_BOOKS`]. */
export function bookSubscription(bookIds: readonly string[]): string {
  return bookTopicSubscription('subscribe_books', bookIds, MAX_SUMMARY_BOOKS)
}

/**
 * Follow the summaries of `bookIds` until the returned function is called. Subscribing
 * sends each book's latest summary first, so a reconnection subscribes again and the later
 * summary of each book is kept.
 */
export function followBooks(token: string | null, bookIds: readonly string[], handlers: TopicHandlers<BookSummary>): () => void {
  if (bookIds.length === 0) return () => {}
  return followTopic(token, [bookSubscription(bookIds)], 'book_summary', handlers)
}

/** Why a book has no P&L, in a line. */
export function noBookPnlText(reason: NoBookPnlReason): string {
  return reason === 'no_close' ? 'no close yet' : codeWords(reason)
}

/** Why a position's P&L is all residual, in a line. */
const UNEXPLAINED_TEXT: Record<UnexplainedReason, string> = {
  no_risk_at_close: 'all residual: the close recorded no risk for it',
  no_levels_now: 'all residual: it has no level now of the kind the close recorded',
}

/** What a spread part reads, by the spread that moved. */
const SPREAD_NOTE: Record<ExplainedSpread, string> = {
  z_spread: "the Z-spread's move times the close's CS01",
  g_spread: "the G-spread's move times the close's DV01",
  discount_margin: "the discount margin's move times the close's CS01; the curves' effect on a floater is in the residual",
}

/** A part as a cell shows it: its amount, what it reads beyond its column, and what it lacks. */
export interface ShownPart {
  amount: string
  /** The spread a spread part moved by. */
  note?: string
  /** Carry without a price on the close's level, or a P&L, or positions, all residual. */
  caveat?: string
}

/** A position's part as its cell shows it; null for a part of a P&L that was not split, which is all residual. */
export function positionPart(explain: PositionExplain, part: PnlPart): ShownPart | null {
  const amount = explain[part]
  if (explain.basis === 'unexplained') return part === 'residual' ? { amount, caveat: UNEXPLAINED_TEXT[explain.reason] } : null
  if (part === 'carry' && explain.is_carry_cash_only) {
    return { amount, caveat: "the cash alone: no price at now's settlement on the close's level" }
  }
  if (part !== 'spread') return { amount }
  const note = explain.spread_type ? SPREAD_NOTE[explain.spread_type] : "no spread quoted at the close and now: the yield's move is all rates"
  return { amount, note }
}

/** A book's part as its Total cell shows it: the residual says how many positions are all residual. */
export function bookPart(explain: BookExplain, part: PnlPart): ShownPart {
  const amount = explain[part]
  const count = explain.unexplained_count
  return part === 'residual' && count > 0 ? { amount, caveat: `with ${count} position${count === 1 ? '' : 's'} all residual` } : { amount }
}

/** A face added or removed since the close as its cell shows it: its value now signed, or its face when it has none, and its hover. */
export interface ShownChange {
  text: string
  note: string
}

/** A position's change since the close as its cell shows it. */
export function positionChangeCell(change: PositionChange): ShownChange {
  const face = `face ${formatSignedAmount(change.face)}`
  return change.value === undefined
    ? { text: face, note: `${face}, with no dirty price now` }
    : { text: formatSignedAmount(change.value), note: `${face} at the dirty price now; in no total` }
}

/** A close as the screen reports it once taken. */
export function closeTaken(bookId: string, close: BookClose): string {
  const unvalued = close.positions.filter((position) => position.value.status === 'unvalued').length
  const valued = close.positions.length - unvalued
  return `${bookId} closed for ${close.close_date} (version ${close.version}): ${valued} valued${unvalued > 0 ? `, ${unvalued} unvalued` : ''}`
}
