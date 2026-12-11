import { useInfiniteQuery } from '@tanstack/react-query'
import { useMemo, useState } from 'react'
import { type ListedMaster, type MasterVersionsPage, readExact, useSession, writeExact } from '@convex/api-client'
import { Button, ErrorNotice, Field, Pager, Panel, Table, inputClass } from '../components/ui'
import { LISTED_KINDS, type ListedKind, masterLabel } from '../lib/admin'
import { type DefinitionChange, definitionChanges } from '../lib/diff'
import { useMasterPage } from '../lib/queries'

const PAGE = 50
const VERSIONS_PAGE = 100

/** Each page of versions read with `readExact` once, kept while the page is. */
const exactPages = new WeakMap<{ text: string }, MasterVersionsPage>()

function exactPage(page: { text: string }): MasterVersionsPage {
  let exact = exactPages.get(page)
  if (!exact) {
    exact = readExact(page.text) as MasterVersionsPage
    exactPages.set(page, exact)
  }
  return exact
}

/** One resource's versions, oldest first, and the difference between any two of them. */
export function HistoryPage() {
  const [kind, setKind] = useState<ListedKind>('calendar')
  return (
    <Panel
      title="History"
      actions={
        <select value={kind} onChange={(event) => setKind(event.target.value as ListedKind)} className={inputClass}>
          {LISTED_KINDS.map((listed) => (
            <option key={listed} value={listed}>
              {listed}
            </option>
          ))}
        </select>
      }
    >
      <Resources key={kind} kind={kind} />
    </Panel>
  )
}

function Resources({ kind }: { kind: ListedKind }) {
  const { page, items, selected, setSelected, chosen, first, next } = useMasterPage(kind, PAGE)
  return (
    <div className="flex flex-col gap-3">
      <ErrorNotice error={page.error} />
      <Table
        columns={['Identity', 'Current version', 'Recorded']}
        selected={selected}
        onSelect={setSelected}
        rows={items.map((item) => [masterLabel(item), item.version, item.recorded_at])}
      />
      <Pager onFirst={first} onNext={next} hasNext={Boolean(page.data?.next)} />
      {chosen && <Versions key={JSON.stringify(chosen.key)} resource={chosen} />}
    </div>
  )
}

/**
 * A resource's versions read a page at a time. Each page keeps its reply text, read again
 * exactly only for the two versions a diff compares.
 */
function Versions({ resource }: { resource: ListedMaster }) {
  const { call } = useSession()
  const history = useInfiniteQuery({
    queryKey: ['master-versions', resource.key],
    initialPageParam: 1,
    queryFn: async ({ pageParam, signal }) => {
      const key = encodeURIComponent(JSON.stringify(resource.key))
      const path = `/api/v1/reference/masters/versions?key=${key}&from=${pageParam}&limit=${VERSIONS_PAGE}`
      const reply = await call<MasterVersionsPage>(path, { signal })
      return { page: reply.data, text: reply.text }
    },
    getNextPageParam: (last) => last.page.next_from ?? undefined,
  })
  const versions = history.data?.pages.flatMap((page) => page.page.versions) ?? []
  const [before, setBefore] = useState<number | null>(null)
  const [after, setAfter] = useState<number | null>(null)
  const changes = useMemo(() => {
    const pages = history.data?.pages
    if (!pages || before === null || after === null) return undefined
    // A page ends early where its versions are large, so each is found by counting.
    const definitionAt = (index: number) => {
      let offset = index
      for (const page of pages) {
        if (offset < page.page.versions.length) {
          return exactPage(page).versions[offset]?.definition.definition
        }
        offset -= page.page.versions.length
      }
      return undefined
    }
    return definitionChanges(definitionAt(before), definitionAt(after))
  }, [history.data, before, after])
  const choose = (value: string, set: (index: number | null) => void) => set(value === '' ? null : Number(value))
  return (
    <div className="flex flex-col gap-3 border-t border-slate-100 pt-3">
      <ErrorNotice error={history.error} />
      <Table
        columns={['Version', 'Recorded']}
        rows={versions.map((version) => [version.version, version.recorded_at])}
      />
      {history.hasNextPage && (
        <div>
          <Button tone="plain" disabled={history.isFetchingNextPage} onClick={() => history.fetchNextPage()}>
            Read later versions
          </Button>
        </div>
      )}
      <div className="flex gap-3">
        {[
          { label: 'From version', value: before, set: setBefore },
          { label: 'To version', value: after, set: setAfter },
        ].map(({ label, value, set }) => (
          <Field key={label} label={label}>
            <select value={value ?? ''} onChange={(event) => choose(event.target.value, set)} className={inputClass}>
              <option value="">Choose</option>
              {versions.map((version, index) => (
                <option key={version.version} value={index}>
                  v{version.version} · {version.recorded_at}
                </option>
              ))}
            </select>
          </Field>
        ))}
      </div>
      {changes && <ChangeTable changes={changes} />}
    </div>
  )
}

function ChangeTable({ changes }: { changes: DefinitionChange[] }) {
  if (changes.length === 0) return <p className="text-sm text-slate-500">The two definitions are the same.</p>
  const shown = (value: unknown) => (value === undefined ? null : writeExact(value))
  return (
    <Table
      columns={['Path', 'Change', 'Before', 'After']}
      rows={changes.map((change) => [change.path || '(whole)', change.change, shown(change.before), shown(change.after)])}
    />
  )
}
