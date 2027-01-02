import { ApiFailure, type PublishedValuation } from '@convex/api-client'
import { describe, expect, it, vi } from 'vitest'
import { calculatedMeasures } from './calculation'
import { addDecimal, isDecimal } from './decimal'
import {
  codeWords,
  formatAge,
  formatAmount,
  formatCountdown,
  formatCoupon,
  formatMeasure,
  formatPercent,
  formatSignedAmount,
  formatThirtySeconds,
  formatYears,
  localDate,
  measureUnit,
} from './format'
import { failureNotice } from './failure'
import { MarkWriter, type DeskBond, type PostMark } from './marks'
import {
  isQuotedInThirtySeconds,
  methodLabel,
  newerValuation,
  nudgedLevel,
  rowState,
  sheetRows,
  shownLevel,
  withHeldMarks,
  withMarks,
  withValuation,
  type Bond,
  type PricingRule,
} from './sheet'
import {
  bookTopicSubscription,
  readTopicMessage,
  streamProtocols,
  subscriptionMessages,
  type StreamMessage,
  type TopicHandlers,
} from './stream'

function valuation(
  revision: number,
  clean: string,
  overrides: {
    runtime?: string
    status?: string
    quality?: string
    validUntil?: string | null
    quoted?: { field: string; value: string; unit: string }
  } = {},
): PublishedValuation {
  return {
    runtime_id: overrides.runtime ?? 'R1',
    revision,
    generation: revision,
    live_valid_until: overrides.validUntil ?? null,
    result: {
      request_id: `r-${revision}`,
      status: overrides.status ?? 'Complete',
      quality: overrides.quality ?? 'Valid',
      configuration_version: 1,
      results: {
        clean_price_mid: { value: { value: clean, unit: 'price_per_100' }, quality: 'Valid', method: 'm' },
        ytm_mid: { value: { value: 0.0525, unit: 'decimal_rate' }, quality: 'Valid', method: 'm' },
      },
      errors: [],
      provenance: { subject: { instrument_id: 'BOND-001', version: 1 }, calculated_at: '2026-11-20T14:30:00Z', input_versions: [] },
    },
    quote_input: overrides.quoted && {
      field: overrides.quoted.field,
      observation: {
        value: { value: overrides.quoted.value, unit: overrides.quoted.unit },
        source_time_ms: 0,
        receive_time_ms: 0,
        sequence: revision,
      },
    },
  }
}

const corporate: Bond = {
  instrument_id: 'BOND-001',
  description: 'ACME 5.25 2035',
  issuer_name: 'ACME',
  issuer_type: 'Corporate',
  bond_type: 'FixedBullet',
  currency: 'USD',
  coupon_rate: 0.0525,
  maturity_date: '2035-06-15',
  cusip: '000000AA0',
  isin: null,
}

describe('exact decimals', () => {
  it('add at the larger scale, never through a float', () => {
    expect(addDecimal('0.0525', '0.0001')).toBe('0.0526')
    expect(addDecimal('0.1', '0.2')).toBe('0.3')
    expect(addDecimal('125', '-0.25')).toBe('124.75')
    expect(addDecimal('0.5', '-1')).toBe('-0.5')
    expect(addDecimal('-0.0001', '0.0001')).toBe('0.0000')
  })
  it('takes only plain decimals', () => {
    for (const text of ['125', '-0.25', '0.0525']) expect(isDecimal(text)).toBe(true)
    for (const text of ['', '1e3', '1.', '.5', '1,000', ' 1', '+1']) expect(isDecimal(text)).toBe(false)
  })
})

describe('nudges', () => {
  it('move a spread by a basis point or a quarter, and a yield by a basis point of yield', () => {
    expect(nudgedLevel('125', 'mid_spread', 1)).toBe('126')
    expect(nudgedLevel('125', 'mid_spread', -1, true)).toBe('124.75')
    expect(nudgedLevel('0.0525', 'mid_yield', 1)).toBe('0.0526')
    expect(nudgedLevel('0.0525', 'mid_yield', -1, true)).toBe('0.052475')
    expect(nudgedLevel('0.5', 'mid_spread', -1)).toBe('-0.5')
  })
  it('label each method', () => {
    expect(methodLabel({ kind: 'benchmark_spread', tenor: '10Y' })).toBe('Sprd 10Y')
    expect(methodLabel({ kind: 'discount_margin' })).toBe('DM')
    expect(methodLabel({ kind: 'asset_swap_par' })).toBe('ASW')
    expect(methodLabel({ kind: 'asset_swap_proceeds' })).toBe('ASW proc')
    expect(methodLabel({ kind: 'asset_swap_yield_yield' })).toBe('ASW yy')
    expect(methodLabel({ kind: 'cross_currency_asset_swap_yield_yield' })).toBe('xccy ASW yy')
  })
})

describe('formats', () => {
  it('show only Treasury notes and bonds in 32nds', () => {
    const treasury = { ...corporate, issuer_type: 'Sovereign', cusip: '91282CBB6' }
    expect(isQuotedInThirtySeconds(treasury)).toBe(true)
    // Named by its US ISIN alone; another government's dollar bond is quoted in decimals.
    expect(isQuotedInThirtySeconds({ ...treasury, cusip: null, isin: 'US91282CBB63' })).toBe(true)
    expect(isQuotedInThirtySeconds({ ...treasury, cusip: '91087BAA8' })).toBe(false)
    expect(isQuotedInThirtySeconds({ ...treasury, cusip: null, isin: null })).toBe(false)
    expect(isQuotedInThirtySeconds(corporate)).toBe(false)
    expect(isQuotedInThirtySeconds({ ...treasury, bond_type: 'ZeroCoupon' })).toBe(false)
    expect(isQuotedInThirtySeconds({ ...treasury, currency: 'EUR' })).toBe(false)
  })
  it('show Treasury prices in 32nds, halves and eighths', () => {
    expect(formatThirtySeconds('99.5')).toBe('99-16')
    expect(formatThirtySeconds('99.515625')).toBe('99-16+')
    expect(formatThirtySeconds('99.5078125')).toBe('99-162')
    expect(formatThirtySeconds(100)).toBe('100-00')
    expect(formatThirtySeconds('98.03125')).toBe('98-01')
  })
  it('show yields in percent and spreads in basis points', () => {
    expect(formatMeasure(0.0525, 'decimal_rate')).toBe('5.250')
    expect(formatMeasure(125.04, 'bp')).toBe('125.0')
    expect(formatMeasure('140.25', 'bp')).toBe('140.25')
    expect(formatMeasure('-0.5', 'bp')).toBe('-0.5')
    expect(formatMeasure('99.24373766953476661001332101', 'price_per_100')).toBe('99.244')
    expect(formatMeasure('99.5', 'price_per_100', true)).toBe('99-16')
    expect(formatCoupon(0.04125)).toBe('4.125')
    expect(formatCoupon(null)).toBe('—')
  })
  it('read a flat measure unit from its name', () => {
    expect(measureUnit('clean_price_mid')).toBe('price_per_100')
    expect(measureUnit('accrued_interest')).toBe('price_per_100')
    expect(measureUnit('ytm_mid')).toBe('decimal_rate')
    expect(measureUnit('z_spread_mid')).toBe('bp')
    expect(measureUnit('discount_margin_mid')).toBe('bp')
    expect(measureUnit('oas_mid')).toBe('bp')
    expect(measureUnit('asw_yield_yield_mid')).toBe('bp')
    expect(measureUnit('dated_swap_rate_mid')).toBe('decimal_rate')
    expect(measureUnit('xccy_asw_yield_yield_mid')).toBe('bp')
    expect(measureUnit('xccy_funding_leg_basis_mid')).toBe('bp')
    expect(measureUnit('ytc')).toBe('decimal_rate')
    expect(measureUnit('modified_duration_mid')).toBeNull()
    expect(measureUnit('spread_duration_mid')).toBeNull()
    expect(measureUnit('dv01_mid')).toBeNull()
  })
  it('show a mark age coarsely', () => {
    const now = Date.parse('2026-11-22T12:00:00Z')
    expect(formatAge('2026-11-22T11:59:30Z', now)).toBe('30s')
    expect(formatAge('2026-11-22T11:45:00Z', now)).toBe('15m')
    expect(formatAge('2026-11-22T09:00:00Z', now)).toBe('3h')
    expect([42, 245, 3900].map(formatCountdown)).toEqual(['42s', '4:05', '1h 05m'])
  })
  it('take the calendar date where the page runs, late and early in its day', () => {
    expect(localDate(new Date(2026, 0, 15, 23, 30))).toBe('2026-01-15')
    expect(localDate(new Date(2026, 0, 15, 0, 30))).toBe('2026-01-15')
  })
  it('group amounts, keep two places of years and show fractions in percent', () => {
    expect(formatAmount('-19338.77')).toBe('-19,339')
    expect(formatAmount(5000000)).toBe('5,000,000')
    expect(formatAmount('-0.2807')).toBe('0')
    expect(formatAmount('-0.5')).toBe('-1')
    expect(formatSignedAmount('5000000')).toBe('+5,000,000')
    expect(formatSignedAmount('-1250000')).toBe('-1,250,000')
    expect(formatSignedAmount('-0.3')).toBe('0')
    expect(formatYears('6.1')).toBe('6.10')
    expect(formatPercent('1.0526')).toBe('105.3%')
    expect(codeWords('traded_away')).toBe('traded away')
  })
})

describe('results', () => {
  it('keep the newer by revision within a runtime, and a new runtime replaces the old', () => {
    const current = valuation(5, '99.5')
    expect(newerValuation(current, valuation(4, '99'))).toBe(current)
    expect(newerValuation(current, valuation(6, '99')).revision).toBe(6)
    expect(newerValuation(current, valuation(1, '98', { runtime: 'R2' })).runtime_id).toBe('R2')
    expect(newerValuation(null, current)).toBe(current)
  })
  it('colour a row by the way its clean price moved, and ignore an older result', () => {
    const [row] = sheetRows([{ instrument_id: 'BOND-001', method: { kind: 'price' } }], [corporate], null)
    const first = withValuation(row!, valuation(1, '99.5'), 10)
    expect(first.tick).toBeNull()
    const down = withValuation(first, valuation(2, '99.25'), 20)
    expect(down.tick).toEqual({ move: 'down', at: 20 })
    expect(withValuation(down, valuation(1, '100'), 30)).toBe(down)
    expect(withValuation(down, valuation(3, '99.75'), 40).tick).toEqual({ move: 'up', at: 40 })
  })
  it('judge a row by the server: status, quality and the stamped validity', () => {
    const now = Date.parse('2026-11-22T12:00:00Z')
    expect(rowState(null, now)).toBe('awaiting')
    expect(rowState(valuation(1, '99'), now)).toBe('valid')
    expect(rowState(valuation(1, '99', { status: 'Partial' }), now)).toBe('partial')
    expect(rowState(valuation(1, '99', { status: 'Failed' }), now)).toBe('failed')
    expect(rowState(valuation(1, '99', { quality: 'Stale' }), now)).toBe('stale')
    expect(rowState(valuation(1, '99', { validUntil: '2026-11-22T11:59:59Z' }), now)).toBe('expired')
  })
})

describe('rows', () => {
  // The server lists rules in instrument id order, and the sheet keeps it.
  const rules: PricingRule[] = [
    { instrument_id: 'BOND-001', method: { kind: 'benchmark_spread', tenor: '10Y' }, benchmark_set_id: 'UST-OTR' },
    { instrument_id: 'BOND-002', method: { kind: 'yield' } },
  ]
  it('list each rule once, in instrument order, with the desk marks where the desk quotes it', () => {
    const desk = {
      source: 'desk',
      levels: [{ instrument_id: 'BOND-001', field: 'mid_spread' as const, mark: { level: '125', marked_at: '2026-11-22T12:00:00Z' } }],
    }
    const rows = sheetRows(rules, [corporate], desk)
    expect(rows.map((row) => row.instrumentId)).toEqual(['BOND-001', 'BOND-002'])
    expect(sheetRows(rules, [], null).map((row) => row.deskField)).toEqual([null, null])
    expect(rows[0]!.deskField).toBe('mid_spread')
    expect(shownLevel(rows[0]!)).toEqual({ value: '125', unit: 'bp' })
    expect(rows[1]!.bond).toBeNull()
    expect(rows[1]!.deskField).toBeNull()
  })
  it('show a level the desk does not mark from the quote its result was priced from', () => {
    const [spreadRow, yieldRow] = sheetRows(rules, [], null)
    expect(shownLevel(yieldRow!)).toBeNull()
    const byYield = valuation(1, '99', { quoted: { field: 'mid_yield', value: '0.0525', unit: 'yield_decimal' } })
    expect(shownLevel(withValuation(yieldRow!, byYield, 0))).toEqual({ value: '0.0525', unit: 'decimal_rate' })
    const bySpread = valuation(1, '99', { quoted: { field: 'mid_spread', value: '125.25', unit: 'spread_basis_points' } })
    expect(shownLevel(withValuation(spreadRow!, bySpread, 0))).toEqual({ value: '125.25', unit: 'bp' })
    expect(shownLevel(withValuation(spreadRow!, valuation(1, '99'), 0))).toBeNull()
  })
})

describe('stream', () => {
  it('offers its token base64url-encoded beside the stream protocol, and only then', () => {
    expect(streamProtocols(null)).toEqual(['convex.v1'])
    const [stream, bearer] = streamProtocols('a+b/c==')
    expect(stream).toBe('convex.v1')
    expect(bearer).toBe(`convex.bearer.${btoa('a+b/c==').replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '')}`)
    expect(bearer).toMatch(/^convex\.bearer\.[A-Za-z0-9_-]+$/)
  })
  it('subscribes at most 256 instruments a message', () => {
    const ids = Array.from({ length: 600 }, (_, index) => `B${index}`)
    const messages = subscriptionMessages(ids).map((text) => JSON.parse(text) as { instrument_ids: string[] })
    expect(messages.map((message) => message.instrument_ids.length)).toEqual([256, 256, 88])
    expect(messages.flatMap((message) => message.instrument_ids)).toEqual(ids)
  })
  it('gives each item, subscribes again after RESYNC_REQUIRED and reports any other error', () => {
    const handlers = { onItem: vi.fn(), onRefusal: vi.fn(), onStatus: vi.fn() } satisfies TopicHandlers<{ book_id: string }>
    const send = vi.fn()
    const subscription = [bookTopicSubscription('subscribe_books', ['BOOK-IG'], 64)]
    const read = (message: StreamMessage) => readTopicMessage(message, send, subscription, 'book_summary', handlers)
    read({ type: 'book_summary', book_id: 'BOOK-IG', sequence: 3 })
    expect(handlers.onItem).toHaveBeenCalledWith(expect.objectContaining({ book_id: 'BOOK-IG', sequence: 3 }))
    read({ type: 'error', code: 'RESYNC_REQUIRED', message: 'fell behind' })
    expect(send).toHaveBeenCalledWith(subscription[0])
    read({ type: 'error', code: 'FORBIDDEN', message: 'the summary of book BOOK-IG needs read access' })
    expect(handlers.onRefusal).toHaveBeenCalledWith('FORBIDDEN', 'the summary of book BOOK-IG needs read access')
    read({ type: 'subscribed', subscription_type: 'books', count: 1 })
    expect(handlers.onItem).toHaveBeenCalledTimes(1)
    expect(handlers.onRefusal).toHaveBeenCalledTimes(1)
  })
})

describe('calculator reply', () => {
  // Members of a real reply to a benchmark spread of 125 on a fixture bullet.
  const reply = {
    accrued_interest: 1.2222602739726027,
    asw_mid: null,
    clean_price_mid: 99.24351871676679,
    currency: 'USD',
    dv01: 0.02943454874710283,
    g_spread_mid: 161.0,
    input: { benchmark: { instrument_id: 'UST-10Y', tenor: '10Y', ytm: 0.0437 } },
    instrument_id: 'BOND-001',
    is_stale: false,
    key_rate_durations: [['3M', -0.0046]],
    measure_errors: [{ code: 'MISSING_MARKET_DATA', field: 'i_spread_mid', message: 'invalid input' }],
    pricing_spec: 'DiscountToMaturity',
    quality: 75,
    settlement_date: '2026-10-06',
    source: 'convex-library',
    spread_duration: 3.0137265511949796,
    timestamp: 1795339212890,
    workouts: [{ date: '2030-01-15', kind: 'maturity', yield: 0.0563 }],
    ytm_mid: 0.056269218012215454,
    z_spread_mid: 252.4181,
  }
  it('lists the measures only, in reply order', () => {
    expect(calculatedMeasures(reply).map(([name]) => name)).toEqual([
      'accrued_interest',
      'clean_price_mid',
      'dv01',
      'g_spread_mid',
      'spread_duration',
      'ytm_mid',
      'z_spread_mid',
    ])
  })
  it('reads each measure in its unit', () => {
    const shown = Object.fromEntries(calculatedMeasures(reply).map(([name, value]) => [name, formatMeasure(value, measureUnit(name) ?? '')]))
    expect(shown).toEqual({
      accrued_interest: '1.222',
      clean_price_mid: '99.244',
      dv01: '0.029434549',
      g_spread_mid: '161.0',
      spread_duration: '3.0137266',
      ytm_mid: '5.627',
      z_spread_mid: '252.4',
    })
  })
})

describe('marks read back', () => {
  const rules: PricingRule[] = [{ instrument_id: 'BOND-001', method: { kind: 'z_spread' } }]
  const read = (level: string | null, at = '2026-11-22T12:00:00.000Z') => ({
    source: 'desk',
    levels: [
      { instrument_id: 'BOND-001', field: 'mid_spread' as const, mark: level === null ? null : { level, marked_at: at } },
    ],
  })
  const [row] = sheetRows(rules, [], read('125'))
  it("take another page's mark, and none once it expires", () => {
    expect(withMarks([row!], read('130', '2026-11-22T12:00:05.000Z'), new Set())[0]!.mark?.level).toBe('130')
    expect(withMarks([row!], read(null), new Set())[0]!.mark).toBeNull()
  })
  it('keep, when the rows are built again, the mark of a bond the last read may not reflect', () => {
    const held = { ...row!, mark: { level: '127', marked_at: '2026-11-22T12:00:09.000Z' } }
    const built = sheetRows(rules, [], read('125'))
    expect(withHeldMarks(built, [held], new Set(['BOND-001']))[0]!.mark?.level).toBe('127')
    expect(withHeldMarks(built, [held], new Set())[0]!.mark?.level).toBe('125')
  })
  it('leave a bond the read may not reflect, and change nothing when nothing changed', () => {
    const rows = [row!]
    expect(withMarks(rows, read(null), new Set(['BOND-001']))).toBe(rows)
    expect(withMarks(rows, read('125'), new Set())).toBe(rows)
  })
})

describe('marks written', () => {
  const bond: DeskBond = {
    instrumentId: 'BOND-001',
    field: 'mid_spread',
    acknowledged: { level: '125', marked_at: '2026-11-22T12:00:00.000Z' },
  }

  /** A writer on a counting clock whose posts wait until settled, refusing any level in `refused`. */
  function harness(refused: string[] = []) {
    let clock = 0
    const shown: (string | null)[] = []
    const notices: (string | null)[] = []
    const sent: string[] = []
    const settles: (() => void)[] = []
    const writer = new MarkWriter(
      { onShown: (_, mark) => shown.push(mark?.level ?? null), onNotice: (notice) => notices.push(notice) },
      () => (clock += 1),
    )
    const post: PostMark = (_, __, level) => {
      sent.push(level)
      return new Promise((resolve, reject) => {
        const row = { index: 0, code: 'LEVEL_OUT_OF_RANGE', reason: 'the level is outside the rule range' }
        settles.push(() =>
          refused.includes(level)
            ? reject(new ApiFailure(422, 'QUOTES_REJECTED', 'batch rejected', [], [row]))
            : resolve(Date.UTC(2026, 10, 22, 12)),
        )
      })
    }
    const settle = async () => {
      settles.shift()!()
      await new Promise((resolve) => setTimeout(resolve))
    }
    return { writer, post, shown, notices, sent, settle }
  }

  it('send one mark a bond at a time, and only the latest level queued behind it', async () => {
    const { writer, post, shown, sent, settle } = harness()
    for (const level of ['126', '127', '128']) writer.mark(bond, level, post)
    await settle()
    await settle()
    expect(sent).toEqual(['126', '128'])
    expect(shown.at(-1)).toBe('128')
  })
  it("revert a refused mark to the server's last, not to a level only queued, and say why", async () => {
    const { writer, post, shown, notices, settle } = harness(['127'])
    writer.mark(bond, '126', post)
    writer.mark(bond, '127', post)
    await settle()
    await settle()
    expect(shown.at(-1)).toBe('126')
    expect(notices.at(-1)).toBe('LEVEL_OUT_OF_RANGE: the level is outside the rule range')
  })
  it('order a read of the marks against the marks the server took', async () => {
    const { writer, post, settle } = harness()
    const before = writer.readIssued()
    writer.mark(bond, '126', post)
    expect(writer.unread(before)).toEqual(new Set(['BOND-001']))
    await settle()
    expect(writer.unread(before)).toEqual(new Set(['BOND-001']))
    expect(writer.unread(writer.readIssued())).toEqual(new Set())
  })
})

describe('failures', () => {
  it("say the server's reason for a refused row, else the request's, else the error's", () => {
    const row = { index: 0, code: 'LEVEL_OUT_OF_RANGE', reason: 'the level is outside the rule range' }
    expect(failureNotice(new ApiFailure(422, 'QUOTES_REJECTED', 'batch rejected', [], [row]))).toBe(
      'LEVEL_OUT_OF_RANGE: the level is outside the rule range',
    )
    expect(failureNotice(new ApiFailure(403, 'FORBIDDEN', 'FORBIDDEN'))).toBe('403 FORBIDDEN: FORBIDDEN')
    expect(failureNotice(new TypeError('Failed to fetch'))).toBe('Failed to fetch')
  })
})
