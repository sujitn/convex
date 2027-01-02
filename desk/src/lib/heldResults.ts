import type { PublishedValuation } from '@convex/api-client'
import { useCallback, useEffect, useRef, useState } from 'react'
import { bookSubscription, holdLater, onlyFollowed, type BookSummary } from './books'
import type { HeldResults } from './curveMoves'
import { curvesRead } from './curves'
import { instrumentOf, newerValuation } from './sheet'
import { openStream, readTopicMessage, subscriptionMessages, type StreamStatus } from './stream'

// Each bond's latest result and each book's latest summary, held as the stream sends them
// and rendered by nothing: the curve screen reads them when an override is approved.

export interface FollowedResults {
  /** The results and summaries held now. */
  hold: () => HeldResults
  /** Which builds of the curves the results are priced on, as `curvesRead` writes them. */
  curvesRead: string
  status: StreamStatus | 'idle'
  /** The last refusal the stream sent. */
  refusal: string | null
}

/** Follow the results of `instrumentIds` and the summaries of `bookIds`, on one connection. */
export function useFollowedResults(token: string | null, instrumentIds: string[], bookIds: string[]): FollowedResults {
  const valuations = useRef(new Map<string, PublishedValuation>())
  const summaries = useRef(new Map<string, BookSummary>())
  const [read, setRead] = useState('')
  const [status, setStatus] = useState<StreamStatus | 'idle'>('idle')
  const [refusal, setRefusal] = useState<string | null>(null)

  useEffect(() => {
    // What is still followed stays held while the stream opens again, so an approval being
    // compared loses no bond when other books are followed. Another token mounts the page again.
    valuations.current = onlyFollowed(valuations.current, instrumentIds)
    summaries.current = onlyFollowed(summaries.current, bookIds)
    const subscription = subscriptionMessages(instrumentIds)
    if (bookIds.length > 0) subscription.push(bookSubscription(bookIds))
    if (subscription.length === 0) return
    // Results arrive in bursts, one a bond; which curves they name is worked out once a frame.
    let frame: number | null = null
    const onItem = (valuation: PublishedValuation) => {
      const held = valuations.current
      const instrumentId = instrumentOf(valuation)
      if (instrumentId === undefined) return
      held.set(instrumentId, newerValuation(held.get(instrumentId) ?? null, valuation))
      frame ??= requestAnimationFrame(() => {
        frame = null
        setRead(curvesRead(valuations.current.values()))
      })
    }
    const onRefusal = (code: string, message: string) => setRefusal(`${code}: ${message}`)
    const stop = openStream(token, {
      onOpen: (send) => subscription.forEach(send),
      onStatus: setStatus,
      onMessage: (message, send) => {
        if (message.type === 'book_summary') holdLater(summaries.current, message as unknown as BookSummary)
        else readTopicMessage(message, send, subscription, 'valuation', { onItem, onStatus: setStatus, onRefusal })
      },
    })
    return () => {
      stop()
      if (frame !== null) cancelAnimationFrame(frame)
    }
  }, [token, instrumentIds, bookIds])

  const hold = useCallback(
    () => ({ at: Date.now(), valuations: new Map(valuations.current), summaries: new Map(summaries.current) }),
    [],
  )
  return { hold, curvesRead: read, status, refusal }
}
