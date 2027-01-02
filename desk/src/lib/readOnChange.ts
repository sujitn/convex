import type { UseQueryResult } from '@tanstack/react-query'
import { useEffect, useRef } from 'react'

// A read made again when what it shows has moved, as the stream tells it.

/** What the hook has read for before any read: nothing, so cached data a remount shows is read again. */
const NOT_READ = Symbol('not read')

/**
 * Read `query` again whenever `wanted` changes, once no read of it is in flight and at
 * least `minIntervalMs` after the last began: a change that arrives during a read is read
 * after it, the last of a burst included, and reads never overlap. A read the query begins
 * itself, on mount or for a new key, reads what is wanted then; one the hook begins reads
 * what it was begun for, even if a later change shows in the render it starts in. The query
 * passes its abort signal to the read, so a table mounted again never takes over one begun
 * for an earlier `wanted`.
 */
export function useReadOnChange(
  query: Pick<UseQueryResult, 'refetch' | 'isFetching'>,
  wanted: unknown,
  isEnabled: boolean,
  minIntervalMs = 0,
): void {
  const readFor = useRef<unknown>(NOT_READ)
  const readAt = useRef(0)
  const wasFetching = useRef(false)
  const isOwnRead = useRef(false)
  const { refetch, isFetching } = query
  useEffect(() => {
    if (isFetching && !wasFetching.current) {
      if (!isOwnRead.current) {
        readFor.current = wanted
        readAt.current = Date.now()
      }
      isOwnRead.current = false
    }
    wasFetching.current = isFetching
    if (!isEnabled || isFetching || Object.is(readFor.current, wanted)) return
    const read = () => {
      readFor.current = wanted
      readAt.current = Date.now()
      isOwnRead.current = true
      void refetch()
    }
    const wait = readAt.current + minIntervalMs - Date.now()
    if (wait <= 0) {
      read()
      return
    }
    const timer = setTimeout(read, wait)
    return () => clearTimeout(timer)
  }, [wanted, isEnabled, isFetching, refetch, minIntervalMs])
}
