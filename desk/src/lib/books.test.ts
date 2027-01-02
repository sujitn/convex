import { describe, expect, it } from 'vitest'
import {
  bookPart,
  bookSubscription,
  closeTaken,
  holdLater,
  MAX_SUMMARY_BOOKS,
  noBookPnlText,
  onlyFollowed,
  PNL_PARTS,
  positionChangeCell,
  positionPart,
  withSummaries,
  type BookSummary,
  type PnlParts,
  type PositionExplain,
} from './books'
import { bookList } from './followedBooks'
import { boundsLabel, countStatuses, countsSummary, formatLimitValue, measureLabel, unknownReasonText, worstCounted } from './limits'
import { limitStatusQuery, type Call } from './reads'

const STARTED = '2026-11-27T09:00:00Z'

function summary(bookId: string, sequence: number, overrides: Partial<BookSummary> = {}): BookSummary {
  return {
    book_id: bookId,
    book_version: 1,
    limit_set_version: 1,
    sequence,
    monitor_started_at: STARTED,
    evaluated_at: '2026-11-27T12:00:00Z',
    currency: 'USD',
    settlement_date: '2026-11-30',
    risk: { status: 'unknown', reason: { code: 'book_currency_required' } },
    pnl: { status: 'unknown', reason: 'no_close' },
    limits: [],
    ...overrides,
  }
}

const merged = (...arrived: BookSummary[]) => withSummaries(new Map(), arrived)

describe('book summaries', () => {
  it('keep the higher sequence of one monitor, whatever order they arrive in', () => {
    const later = merged(summary('BOOK-IG', 7))
    const kept = withSummaries(later, [summary('BOOK-IG', 5)])
    expect(kept.get('BOOK-IG')?.sequence).toBe(7)
    expect(kept).toBe(later)
    expect(withSummaries(kept, [summary('BOOK-IG', 8)]).get('BOOK-IG')?.sequence).toBe(8)
    expect(merged(summary('BOOK-IG', 9), summary('BOOK-IG', 4)).get('BOOK-IG')?.sequence).toBe(9)
  })

  it('take a later start of the monitor over a higher sequence of an earlier one', () => {
    const restarted = withSummaries(merged(summary('BOOK-IG', 900)), [
      summary('BOOK-IG', 1, { monitor_started_at: '2026-11-27T10:00:00Z' }),
    ])
    expect(restarted.get('BOOK-IG')?.sequence).toBe(1)
    expect(withSummaries(restarted, [summary('BOOK-IG', 901)]).get('BOOK-IG')?.sequence).toBe(1)
  })

  it('are held at most one a book until merged', () => {
    const held = new Map<string, BookSummary>()
    for (const sequence of [3, 9, 4]) holdLater(held, summary('BOOK-IG', sequence))
    holdLater(held, summary('BOOK-HY', 2))
    expect([...held.values()].map((one) => [one.book_id, one.sequence])).toEqual([
      ['BOOK-IG', 9],
      ['BOOK-HY', 2],
    ])
  })

  it('are kept by book, and dropped for a book no longer followed', () => {
    const both = merged(summary('BOOK-IG', 1), summary('BOOK-HY', 1))
    expect([...both.keys()]).toEqual(['BOOK-IG', 'BOOK-HY'])
    expect([...onlyFollowed(both, ['BOOK-HY']).keys()]).toEqual(['BOOK-HY'])
  })

  it('count their limits by status, the worst first', () => {
    const counted = countStatuses(['within', 'unknown', 'breach', 'within'])
    expect(worstCounted(counted)).toBe('breach')
    expect(countsSummary(counted)).toBe('breach 1 · unknown 1 · within 2')
    expect(countsSummary({})).toBe('no limits')
    expect(worstCounted({})).toBeNull()
  })
})

describe('the book topic', () => {
  it('subscribes to at most a session of books', () => {
    expect(JSON.parse(bookSubscription(['BOOK-IG', 'BOOK-HY']))).toEqual({
      type: 'subscribe_books',
      book_ids: ['BOOK-IG', 'BOOK-HY'],
    })
    const many = Array.from({ length: MAX_SUMMARY_BOOKS + 1 }, (_, index) => `BOOK-${index}`)
    expect(() => bookSubscription(many)).toThrow(/at most 64/)
  })

})

const PARTS: PnlParts = { carry: '12.5', rates: '-8091.7412', spread: '-1.01', convexity: '0.6', residual: '-0.2807' }

const shown = (explain: PositionExplain) => PNL_PARTS.map(({ part }) => positionPart(explain, part))

describe('the P&L explained', () => {
  it('adds up in the order the screen heads it', () => {
    expect(PNL_PARTS.map(({ part }) => part)).toEqual(['carry', 'rates', 'spread', 'convexity', 'residual'])
  })

  it('shows each part split by the risk, naming the spread that moved', () => {
    const byZ = shown({ ...PARTS, basis: 'risk', spread_type: 'z_spread', is_carry_cash_only: false })
    expect(byZ.map((part) => part?.amount)).toEqual(['12.5', '-8091.7412', '-1.01', '0.6', '-0.2807'])
    expect(byZ.every((part) => part?.caveat === undefined)).toBe(true)
    expect(byZ[2]?.note).toBe("the Z-spread's move times the close's CS01")
    const byG = positionPart({ ...PARTS, basis: 'risk', spread_type: 'g_spread', is_carry_cash_only: false }, 'spread')
    expect(byG?.note).toBe("the G-spread's move times the close's DV01")
    const byMargin = positionPart({ ...PARTS, basis: 'risk', spread_type: 'discount_margin', is_carry_cash_only: false }, 'spread')
    expect(byMargin?.note).toBe("the discount margin's move times the close's CS01; the curves' effect on a floater is in the residual")
    const none = positionPart({ ...PARTS, basis: 'risk', is_carry_cash_only: false }, 'spread')
    expect(none?.note).toBe("no spread quoted at the close and now: the yield's move is all rates")
  })

  it('marks carry that is the cash alone', () => {
    const carry = positionPart({ ...PARTS, basis: 'risk', is_carry_cash_only: true }, 'carry')
    expect(carry).toEqual({ amount: '12.5', caveat: "the cash alone: no price at now's settlement on the close's level" })
  })

  it('leaves a P&L that was not split all residual, saying why', () => {
    const noRisk = shown({ ...PARTS, carry: '0', rates: '0', spread: '0', convexity: '0', basis: 'unexplained', reason: 'no_risk_at_close' })
    expect(noRisk.slice(0, 4)).toEqual([null, null, null, null])
    expect(noRisk[4]).toEqual({ amount: '-0.2807', caveat: 'all residual: the close recorded no risk for it' })
    const noLevels = positionPart({ ...PARTS, basis: 'unexplained', reason: 'no_levels_now' }, 'residual')
    expect(noLevels?.caveat).toBe('all residual: it has no level now of the kind the close recorded')
  })

  it("totals the book's parts, its residual counting the positions all residual", () => {
    const book = (unexplained_count: number) => PNL_PARTS.map(({ part }) => bookPart({ ...PARTS, unexplained_count }, part))
    expect(book(0)).toEqual(PNL_PARTS.map(({ part }) => ({ amount: PARTS[part] })))
    expect(book(1)[4]).toEqual({ amount: '-0.2807', caveat: 'with 1 position all residual' })
    expect(book(6)[4]?.caveat).toBe('with 6 positions all residual')
    expect(book(6).slice(0, 4).every((part) => part.caveat === undefined)).toBe(true)
  })

  it('values a face added or removed since the close, signed', () => {
    expect(positionChangeCell({ face: '5000000', value: '5012345.67' })).toEqual({
      text: '+5,012,346',
      note: 'face +5,000,000 at the dirty price now; in no total',
    })
    expect(positionChangeCell({ face: '-2000000' })).toEqual({
      text: 'face -2,000,000',
      note: 'face -2,000,000, with no dirty price now',
    })
  })
})

describe('the books followed', () => {
  it('are each book typed, once, in order', () => {
    expect(bookList(' BOOK-IG, BOOK-HY BOOK-IG,,')).toEqual(['BOOK-IG', 'BOOK-HY'])
  })
})

describe('limits as the desk words them', () => {
  it('are those of the version asked for, and none of a later one', async () => {
    const status = { limit_set_version: 5, limits: [{ limit_id: 'MV' }] }
    const call = (() => Promise.resolve({ data: status, status: 200, text: '', headers: new Headers() })) as Call
    const read = (version: number) => limitStatusQuery(call, 'IG', version).queryFn({ signal: new AbortController().signal })
    expect(await read(5)).toEqual(status.limits)
    expect(await read(4)).toEqual([])
  })

  it('name each measure and its member', () => {
    expect(measureLabel({ kind: 'face', instrument: 'each' })).toBe('Face · each')
    expect(measureLabel({ kind: 'face', instrument: { one: 'IG-1' } })).toBe('Face · IG-1')
    expect(measureLabel({ kind: 'key_rate_dv01', tenor: '10Y' })).toBe('Key-rate DV01 10Y')
    expect(measureLabel({ kind: 'group_share', by: 'issuer', group: 'each' })).toBe('issuer share · each')
    expect(measureLabel({ kind: 'dv01' })).toBe('DV01')
  })

  it('show bounds and values in the measure unit', () => {
    const share = { kind: 'group_share', by: 'sector', group: { one: 'Energy' } } as const
    expect(boundsLabel({ measure: share, upper: '0.25' })).toBe('≤ 25.0%')
    expect(boundsLabel({ measure: { kind: 'dv01' }, lower: '-50000', upper: '50000' })).toBe('-50,000 to 50,000')
    expect(boundsLabel({ measure: { kind: 'market_value' }, lower: '0' })).toBe('≥ 0')
    expect(formatLimitValue({ kind: 'modified_duration' }, '4.4567')).toBe('4.46')
    expect(formatLimitValue({ kind: 'market_value' }, '49870123.456')).toBe('49,870,123')
  })

  it('say why a value is unknown, naming the first positions', () => {
    expect(unknownReasonText({ code: 'missing_result', instruments: { count: 3, first: ['IG-1', 'IG-2'] } })).toBe(
      'missing result: 3 positions (IG-1, IG-2, …)',
    )
    expect(
      unknownReasonText({ code: 'measure_not_computed', measure: 'dv01_mid', instruments: { count: 1, first: ['HY-1'] } }),
    ).toBe('measure not computed: dv01_mid: 1 position (HY-1)')
    expect(unknownReasonText({ code: 'quote_refused', instrument: 'IG-3', detail: 'stale quote' })).toBe(
      'quote refused: IG-3: stale quote',
    )
    expect(noBookPnlText('no_close')).toBe('no close yet')
    expect(noBookPnlText('close_settles_later')).toBe('close settles later')
  })

  it('report a close taken', () => {
    const close = {
      version: 2,
      close_date: '2026-11-27',
      positions: [{ value: { status: 'valued' as const } }, { value: { status: 'unvalued' as const } }, { value: { status: 'valued' as const } }],
    }
    expect(closeTaken('BOOK-IG', close)).toBe('BOOK-IG closed for 2026-11-27 (version 2): 2 valued, 1 unvalued')
  })
})
