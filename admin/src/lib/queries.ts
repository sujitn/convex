import { useQuery } from '@tanstack/react-query'
import { useState } from 'react'
import { type MasterPage, readAllPages, type RuntimeResultsPage, useSession } from '@convex/api-client'
import type { HistoryPage, RuntimeHealth } from './types'

const RECENT_ACTIVATIONS = 20
/** The most results the server returns a page. */
const RESULTS_PAGE = 1024

export function useRuntimeHealth() {
  const { call } = useSession()
  return useQuery({
    queryKey: ['runtime'],
    queryFn: async () => (await call<RuntimeHealth>('/api/v1/runtime')).data,
    refetchInterval: 5000,
  })
}

/** Every runtime result, in instrument ID order, a page at a time. */
export function useRuntimeResults() {
  const { call } = useSession()
  return useQuery({
    queryKey: ['runtime-results'],
    queryFn: () =>
      readAllPages(async (after) => {
        const cursor = after === null ? '' : `&after=${encodeURIComponent(after)}`
        return (await call<RuntimeResultsPage>(`/api/v1/runtime/results?limit=${RESULTS_PAGE}${cursor}`)).data
      }),
    refetchInterval: 5000,
  })
}

/**
 * The most recent activations, newest first. History pages count from the oldest
 * record, so the first read learns the total and the second reads the tail.
 */
export function useRecentActivations(configurationId: string | null) {
  const { call } = useSession()
  return useQuery({
    queryKey: ['activations', configurationId],
    enabled: configurationId !== null,
    queryFn: async () => {
      const base = `/api/v1/configuration/${encodeURIComponent(configurationId ?? '')}/history`
      const head = (await call<HistoryPage>(`${base}?offset=0&limit=1`)).data
      const offset = Math.max(0, head.total - RECENT_ACTIVATIONS)
      const tail = (await call<HistoryPage>(`${base}?offset=${offset}&limit=${RECENT_ACTIVATIONS}`)).data
      return { total: tail.total, items: [...tail.items].reverse() }
    },
  })
}

/**
 * One page of a master kind's listing, its exact reply text, and the selected item. Moving
 * to the first or next page clears the selection.
 */
export function useMasterPage(kind: string, limit: number, queryKey: readonly unknown[] = ['reference', kind]) {
  const { call } = useSession()
  const [after, setAfter] = useState<string | null>(null)
  const [selected, setSelected] = useState<number | null>(null)
  const page = useQuery({
    queryKey: [...queryKey, after],
    queryFn: async () => {
      const cursor = after ? `&after=${encodeURIComponent(after)}` : ''
      const reply = await call<MasterPage>(`/api/v1/reference/masters/${kind}?limit=${limit}${cursor}`)
      return { ...reply.data, text: reply.text }
    },
  })
  const items = page.data?.items ?? []
  return {
    page,
    items,
    selected,
    setSelected,
    chosen: selected === null ? undefined : items[selected],
    first: () => {
      setAfter(null)
      setSelected(null)
    },
    next: () => {
      setAfter(page.data?.next ?? null)
      setSelected(null)
    },
  }
}
