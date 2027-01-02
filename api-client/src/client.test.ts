import { afterEach, describe, expect, it, vi } from 'vitest'
import { ApiFailure, call, callQueue, decodeFailure, rawObject, readAllPages, writeHeaders } from './index'

describe('readAllPages', () => {
  const record = (id: string, revision: number) =>
    ({ runtime_id: 'R', revision, result: { provenance: { subject: { instrument_id: id } } } }) as never

  it('walks from the start until no more follow, resuming after each page', async () => {
    const asked: (string | null)[] = []
    const pages = new Map([
      [null, { results: [record('A', 3), record('B', 1)], next_after: 'B', more: true }],
      ['B', { results: [record('C', 2)], next_after: null, more: false }],
    ])
    const all = await readAllPages(async (after) => {
      asked.push(after)
      return pages.get(after as never)!
    })
    expect(asked).toEqual([null, 'B'])
    expect(all.map((r) => (r as { revision: number }).revision)).toEqual([3, 1, 2])
  })

  it('reads one page of a runtime with no results', async () => {
    let reads = 0
    const all = await readAllPages(async () => {
      reads += 1
      return { results: [], next_after: null, more: false }
    })
    expect(all).toEqual([])
    expect(reads).toBe(1)
  })
})

describe('decodeFailure', () => {
  it('reads configuration refusals', () => {
    const failure = decodeFailure(409, { schema_version: 1, error: { code: 'CONFIGURATION_CONFLICT', reason: 'stale' } }, '')
    expect([failure.status, failure.code, failure.reason]).toEqual([409, 'CONFIGURATION_CONFLICT', 'stale'])
  })
  it('reads reference refusals with importer diagnostics', () => {
    const diagnostic = { section: 'changes', row: 0, field: 'day_count', code: 'INVALID_INPUT', line: null, column: null }
    const failure = decodeFailure(400, { code: 'INVALID_INPUT', error: 'bad row', diagnostics: [diagnostic] }, '')
    expect(failure.code).toBe('INVALID_INPUT')
    expect(failure.diagnostics).toEqual([diagnostic])
  })
  it('reads the rows a quote batch refused', () => {
    const row = { index: 0, code: 'LEVEL_OUT_OF_RANGE', reason: 'the level is outside the rule range' }
    const failure = decodeFailure(422, { code: 'QUOTES_REJECTED', error: 'batch rejected; nothing was queued', rows: [row], truncated: false }, '')
    expect([failure.code, failure.rows]).toEqual(['QUOTES_REJECTED', [row]])
  })
  it('reads access refusals and plain text', () => {
    expect(decodeFailure(403, { code: 'FORBIDDEN', error: 'FORBIDDEN' }, '').reason).toBe('FORBIDDEN')
    const text = decodeFailure(400, null, 'Failed to deserialize query string')
    expect(text).toBeInstanceOf(ApiFailure)
    expect(text.reason).toBe('Failed to deserialize query string')
  })
})

describe('exact JSON', () => {
  it('embeds pasted documents verbatim', () => {
    const document = '{"value": 1.0}'
    expect(rawObject({ document, reason: JSON.stringify('a "quoted" reason') })).toBe(
      '{"document":{"value": 1.0},"reason":"a \\"quoted\\" reason"}',
    )
  })
})

describe('writeHeaders', () => {
  it('sends If-Match only when the write names an expected revision', () => {
    expect(writeHeaders('k')).toEqual({ 'Idempotency-Key': 'k' })
    expect(writeHeaders('k', 0)).toEqual({ 'Idempotency-Key': 'k', 'If-Match': '0' })
  })
})

describe('callQueue', () => {
  it('runs at most its limit at once, the rest in the order asked, a failure included', async () => {
    const queue = callQueue(2)
    let running = 0
    let most = 0
    const order: number[] = []
    const run = (index: number) =>
      queue.run(async () => {
        running += 1
        most = Math.max(most, running)
        await new Promise((resolve) => setTimeout(resolve, 5))
        running -= 1
        order.push(index)
        if (index === 1) throw new Error('refused')
        return index
      })
    const settled = await Promise.allSettled([0, 1, 2, 3, 4].map(run))
    expect(most).toBe(2)
    expect(order).toEqual([0, 1, 2, 3, 4])
    expect(settled.map((result) => result.status)).toEqual(['fulfilled', 'rejected', 'fulfilled', 'fulfilled', 'fulfilled'])
  })
})

describe('a closed callQueue', () => {
  it('refuses the calls still waiting and those asked later; the running one finishes', async () => {
    const queue = callQueue(1)
    let finish = () => {}
    const running = queue.run(() => new Promise<string>((resolve) => (finish = () => resolve('sent'))))
    let isWaitingSent = false
    const waiting = queue.run(async () => {
      isWaitingSent = true
      return 'late'
    })
    queue.close()
    finish()
    await expect(running).resolves.toBe('sent')
    await expect(waiting).rejects.toThrow('the token was changed')
    await expect(queue.run(async () => 'after')).rejects.toThrow('the token was changed')
    expect(isWaitingSent).toBe(false)
  })
  it('never runs a call once closed, however soon after the handoff it closes', async () => {
    for (let hops = 0; hops < 8; hops += 1) {
      const queue = callQueue(1)
      let finish = () => {}
      let isClosed = false
      let isSentAfterClose = false
      const running = queue.run(() => new Promise<void>((resolve) => (finish = resolve)))
      const waiting = queue.run(async () => {
        isSentAfterClose = isClosed
      })
      finish()
      for (let hop = 0; hop < hops; hop += 1) await Promise.resolve()
      queue.close()
      isClosed = true
      await running
      await waiting.catch(() => {})
      expect(isSentAfterClose).toBe(false)
    }
  })
})

describe('call', () => {
  afterEach(() => {
    vi.unstubAllGlobals()
  })
  it('ends when its signal aborts, before any answer', async () => {
    vi.stubGlobal(
      'fetch',
      (_path: string, init: RequestInit) =>
        new Promise((_resolve, refuse) => init.signal?.addEventListener('abort', () => refuse(init.signal?.reason))),
    )
    const leaving = new AbortController()
    const reading = call(null, '/api/v1/books/B/pnl', { signal: leaving.signal })
    leaving.abort()
    await expect(reading).rejects.toThrow(/abort/i)
  })
  it('sends a PUT body as written and answers with its status', async () => {
    const sent: RequestInit[] = []
    vi.stubGlobal('fetch', async (_path: string, init: RequestInit) => {
      sent.push(init)
      return new Response('{"version":2}', { status: 202, headers: { 'Content-Type': 'application/json' } })
    })
    const raw = '{"rate": 1.0}'
    const reply = await call('T', '/api/v1/reference/calendars', {
      method: 'PUT',
      raw,
      headers: { 'Idempotency-Key': 'k', 'If-Match': '1' },
    })
    expect(reply.status).toBe(202)
    expect(reply.data).toEqual({ version: 2 })
    expect(sent[0]?.method).toBe('PUT')
    expect(sent[0]?.body).toBe(raw)
    expect(sent[0]?.headers).toMatchObject({ 'If-Match': '1', Authorization: 'Bearer T' })
  })
})
