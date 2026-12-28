import { useQuery } from '@tanstack/react-query'
import { useState } from 'react'
import { type MasterRecord, useSession } from '@convex/api-client'
import { SetPicker } from '../components/SetPicker'
import { Badge, Button, ErrorNotice, Field, JsonBlock, Panel, Table, inputClass } from '../components/ui'
import { curveNodes, pillarLabel } from '../lib/curves'
import { setCounts, type SetCurvesReply, type SetValues, type Tally } from '../lib/sets'

interface FrozenSet {
  record: MasterRecord
  values: SetValues
}

/** The fields of a frozen date's record this page shows. */
interface DatedSet {
  set_id: string
  business_date: string
  frozen_at: string
  frozen_by?: string
  signed_off_by?: string
  corrects?: number
  copied_from?: { set_id: string; business_date: string; version: number }
}

/** One business date of one market data set: its state, its values counted, and its curve groups built on demand. */
export function SetsPage() {
  const { call } = useSession()
  const [set, setSet] = useState<{ setId: string; definition: MasterRecord } | null>(null)
  const [businessDate, setBusinessDate] = useState(new Date().toISOString().slice(0, 10))
  const [version, setVersion] = useState('')
  const frozen = useQuery({
    queryKey: ['frozen-set', set?.setId, businessDate, version],
    enabled: set !== null && /^\d{4}-\d{2}-\d{2}$/.test(businessDate) && /^\d*$/.test(version.trim()),
    queryFn: async ({ signal }) => {
      const pinned = version.trim() ? `&version=${version.trim()}` : ''
      const query = `set_id=${encodeURIComponent(set?.setId ?? '')}&business_date=${businessDate}${pinned}`
      return (await call<FrozenSet>(`/api/v1/market/sets?${query}`, { signal })).data
    },
  })
  const groups = ((set?.definition.definition.definition.observations ?? []) as { curve_group_id: string }[]).map(
    (selector) => selector.curve_group_id,
  )
  return (
    <div className="flex flex-col gap-4">
      <Panel title="Market data sets">
        <div className="flex flex-col gap-3">
          <SetPicker setId={set?.setId ?? null} onChange={(setId, definition) => setSet({ setId, definition })} />
          <div className="flex gap-3">
            <Field label="Business date">
              <input
                type="date"
                value={businessDate}
                onChange={(event) => setBusinessDate(event.target.value)}
                className={inputClass}
              />
            </Field>
            <Field label="Version (blank for the current)">
              <input value={version} onChange={(event) => setVersion(event.target.value)} className={`${inputClass} w-24`} />
            </Field>
          </div>
          <ErrorNotice error={frozen.error} />
          {frozen.data && <FrozenSetSummary frozen={frozen.data} />}
        </div>
      </Panel>
      {frozen.data && set && (
        <Panel title="Curve groups">
          <div className="flex flex-col gap-3">
            {groups.length === 0 && <p className="text-sm text-slate-500">The set holds no curve group's observations.</p>}
            {groups.map((groupId) => (
              <GroupCurves
                key={`${groupId}/${frozen.data.record.version}`}
                groupId={groupId}
                isInForce={!frozen.data.values.groups_not_in_force.includes(groupId)}
                query={`set_id=${encodeURIComponent(set.setId)}&business_date=${businessDate}&version=${frozen.data.record.version}`}
              />
            ))}
          </div>
        </Panel>
      )}
    </div>
  )
}

function FrozenSetSummary({ frozen }: { frozen: FrozenSet }) {
  const dated = frozen.record.definition.definition as unknown as DatedSet
  const counts = setCounts(frozen.values)
  const tallies: { title: string; tally: Tally[] }[] = [
    { title: 'Observations by kind', tally: counts.observationsByKind },
    { title: 'Observations by quality', tally: counts.observationsByQuality },
    { title: 'Observations by source', tally: counts.observationsBySource },
    { title: 'Missing keys by kind', tally: counts.missingByKind },
    { title: 'Levels by source', tally: counts.levelsBySource },
  ]
  return (
    <div className="flex flex-col gap-3">
      <div className="flex flex-wrap items-center gap-3 text-sm">
        <span className="font-mono">
          {dated.set_id} {dated.business_date} v{frozen.record.version}
        </span>
        {dated.signed_off_by ? (
          <Badge tone="good">signed off by {dated.signed_off_by}</Badge>
        ) : (
          <Badge tone="warn">not signed off</Badge>
        )}
        <span className="text-slate-600">
          frozen {dated.frozen_at}
          {dated.frozen_by ? ` by ${dated.frozen_by}` : ''}
        </span>
        {dated.corrects !== undefined && <span className="text-slate-600">corrects v{dated.corrects}</span>}
        {dated.copied_from && (
          <span className="text-slate-600">
            copies {dated.copied_from.set_id} {dated.copied_from.business_date} v{dated.copied_from.version}
          </span>
        )}
      </div>
      <Table
        columns={['Levels', 'Overridden levels', 'Observations', 'Missing keys', 'Overrides']}
        rows={[[counts.levels, counts.overriddenLevels, counts.observations, counts.missing, counts.overrides]]}
      />
      <div className="grid gap-3 md:grid-cols-3">
        {tallies.map(({ title, tally }) => (
          <div key={title} className="flex flex-col gap-1">
            <h3 className="text-xs font-semibold uppercase text-slate-500">{title}</h3>
            <Table columns={['Name', 'Count']} rows={tally.map(({ name, count }) => [name, count])} />
          </div>
        ))}
      </div>
    </div>
  )
}

/**
 * One curve group built from the frozen version on demand, on the groups it depends on, whose curves are shown too.
 * A build takes one of the server's analytics slots, so a busy server refuses it (429) until one is free.
 */
function GroupCurves({ groupId, isInForce, query }: { groupId: string; isInForce: boolean; query: string }) {
  const { call } = useSession()
  // Built only when asked, by the button.
  const built = useQuery({
    queryKey: ['set-curves', query, groupId],
    enabled: false,
    queryFn: async () =>
      (await call<SetCurvesReply>(`/api/v1/market/sets/curves?${query}&curve_group_id=${encodeURIComponent(groupId)}`))
        .data,
  })
  return (
    <div className="flex flex-col gap-2 border-t border-slate-100 pt-3">
      <div className="flex items-center gap-3">
        <span className="font-mono text-sm">{groupId}</span>
        <Badge tone={isInForce ? 'good' : 'bad'}>{isInForce ? 'in force' : 'not in force'}</Badge>
        <Button tone="plain" disabled={built.isFetching} onClick={() => built.refetch()}>
          {built.error ? 'Retry' : 'Build curves'}
        </Button>
      </div>
      <ErrorNotice error={built.error} />
      {built.data?.recipes.map((recipe) => {
        const nodes = curveNodes(recipe)
        return (
          <div key={recipe.curve_id} className="flex flex-col gap-1">
            <p className="text-sm">
              <span className="font-mono">{recipe.curve_id}</span> · {recipe.quality}
            </p>
            {nodes.length > 0 && (
              <Table
                columns={['Pillar', 'Value', 'Unit']}
                rows={nodes.map((node) => [pillarLabel(node.pillar), node.quote.value, node.quote.unit])}
              />
            )}
          </div>
        )
      })}
      {built.data?.calibrations.map((capture) => (
        <div key={capture.graph_id} className="flex flex-col gap-1">
          <p className="text-sm">
            <span className="font-mono">{capture.graph_id}</span> calibrated capture · {capture.quality} · curves{' '}
            {capture.curves.map((pin) => `${pin.curve_id} v${pin.version}`).join(', ')}
            {capture.upstream_curves && ` · fitted on ${capture.upstream_curves.map((read) => read.curve_id).join(', ')}`}
          </p>
          <JsonBlock value={capture.expected} />
        </div>
      ))}
    </div>
  )
}
