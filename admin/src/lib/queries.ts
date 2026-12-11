import { queryOptions, useQuery } from '@tanstack/react-query'
import { useState } from 'react'
import {
  type MasterPage,
  type MasterRecord,
  readAllPages,
  readExact,
  type RuntimeResultsPage,
  useSession,
} from '@convex/api-client'
import { useSelectionBy } from './selection'
import type { HistoryPage, RuntimeHealth } from './types'

const RECENT_ACTIVATIONS = 20
/** The most results the server returns a page. */
const RESULTS_PAGE = 1024
/** The market data sets a screen reads a page. */
export const SETS_PAGE = 100

type SessionCall = ReturnType<typeof useSession>['call']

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
 * One page of a master kind's listing, its exact reply text, and the selected item, held by
 * its key. Moving to the first or next page clears the selection.
 */
export function useMasterPage(kind: string, limit: number) {
  const { call } = useSession()
  const [after, setAfter] = useState<string | null>(null)
  const page = useQuery({
    queryKey: ['reference', kind, limit, after],
    queryFn: async () => {
      const cursor = after ? `&after=${encodeURIComponent(after)}` : ''
      const reply = await call<MasterPage>(`/api/v1/reference/masters/${kind}?limit=${limit}${cursor}`)
      return { ...reply.data, text: reply.text }
    },
  })
  const items = page.data?.items ?? []
  const { selected, chosen, select, clear } = useSelectionBy(items, (item) => JSON.stringify(item.key))
  return {
    page,
    items,
    selected,
    setSelected: select,
    chosen,
    /** The selected item read again with `readExact`, its numbers as written. */
    exactChosen: () =>
      selected < 0 ? undefined : (readExact(page.data?.text ?? '') as MasterPage).items[selected],
    first: () => {
      setAfter(null)
      clear()
    },
    next: () => {
      setAfter(page.data?.next ?? null)
      clear()
    },
  }
}

/** Market data set definitions, a page at a time. */
export function useMarketDataSets() {
  return useMasterPage('market_data_set', SETS_PAGE)
}

/** One set's overrides in force and its open proposals. */
export interface OverrideList {
  overrides: MasterRecord[]
  proposals: MasterRecord[]
}

/** The read of one set's overrides and open proposals, one cache entry for every screen. */
export function overrideListQuery(call: SessionCall, setId: string) {
  return queryOptions({
    queryKey: ['overrides', setId],
    queryFn: async ({ signal }) =>
      (await call<OverrideList>(`/api/v1/market/overrides?set_id=${encodeURIComponent(setId)}`, { signal })).data,
  })
}
