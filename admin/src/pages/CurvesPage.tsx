import { useQuery } from '@tanstack/react-query'
import { useState } from 'react'
import { type MasterPage, useSession } from '@convex/api-client'
import { ErrorNotice, JsonBlock, Pager, Panel, Table } from '../components/ui'
import type { CurvePage } from '../lib/types'

const PAGE = 50

interface CurveNode {
  pillar: unknown
  quote: { unit: string; value: number }
}

/** One node of a curve definition, as the reference master stores it. */
interface NodeDefinition {
  label: string
  market_data_key: string
  side: string
  date_rule: { kind: string; date?: string }
  required: boolean
}

/** Curve definitions, then stored recipes. */
export function CurvesPage() {
  return (
    <div className="flex flex-col gap-4">
      <CurveDefinitions />
      <CurveRecipes />
    </div>
  )
}

/**
 * Curve definitions, read-only: each is a reference master record, written through a
 * reference transaction on the Reference screen.
 */
function CurveDefinitions() {
  const { call } = useSession()
  const [after, setAfter] = useState<string | null>(null)
  const [selected, setSelected] = useState<number | null>(null)
  const page = useQuery({
    queryKey: ['curve-definitions', after],
    queryFn: async () => {
      const cursor = after ? `&after=${encodeURIComponent(after)}` : ''
      return (await call<MasterPage>(`/api/v1/reference/masters/curve_definition?limit=${PAGE}${cursor}`)).data
    },
  })
  const items = page.data?.items ?? []
  const chosen = selected === null ? undefined : items[selected]
  const definition = chosen?.definition.definition
  const nodes = (definition?.nodes as NodeDefinition[] | undefined) ?? []
  return (
    <Panel title="Curve definitions">
      <div className="flex flex-col gap-3">
        <ErrorNotice error={page.error} />
        <Table
          columns={['Curve', 'Form', 'Nodes', 'Depends on', 'Version', 'Recorded']}
          selected={selected}
          onSelect={setSelected}
          rows={items.map((item) => {
            const d = item.definition.definition
            return [
              String(d.curve_id),
              String((d.form as { kind?: string } | undefined)?.kind ?? ''),
              ((d.nodes as unknown[] | undefined) ?? []).length,
              ((d.depends_on as string[] | undefined) ?? []).join(', '),
              item.version,
              item.recorded_at,
            ]
          })}
        />
        <Pager
          onFirst={() => {
            setAfter(null)
            setSelected(null)
          }}
          onNext={() => {
            setAfter(page.data?.next ?? null)
            setSelected(null)
          }}
          hasNext={Boolean(page.data?.next)}
        />
        {chosen && (
          <div className="grid gap-4 lg:grid-cols-2">
            <Table
              columns={['Label', 'Key', 'Side', 'Pillar', 'Required']}
              rows={nodes.map((n) => [
                n.label,
                n.market_data_key,
                n.side,
                n.date_rule.date ? `${n.date_rule.kind} ${n.date_rule.date}` : n.date_rule.kind,
                n.required ? 'yes' : 'no',
              ])}
            />
            <JsonBlock value={chosen} />
          </div>
        )}
      </div>
    </Panel>
  )
}

/** Stored curve recipes, read-only: recipes are written by the save route or the CLI. */
function CurveRecipes() {
  const { call } = useSession()
  const [after, setAfter] = useState<string | null>(null)
  const [selected, setSelected] = useState<string | null>(null)
  const page = useQuery({
    queryKey: ['curves', after],
    queryFn: async () => {
      const cursor = after ? `&after=${encodeURIComponent(after)}` : ''
      return (await call<CurvePage>(`/api/v1/curves?limit=${PAGE}${cursor}`)).data
    },
  })
  const recipe = useQuery({
    queryKey: ['curve', selected],
    enabled: selected !== null,
    queryFn: async () => (await call<Record<string, unknown>>(`/api/v1/curves/${encodeURIComponent(selected ?? '')}`)).data,
  })
  const curves = page.data?.curves ?? []
  const nodes = curveNodes(recipe.data)
  return (
    <Panel title="Curve recipes">
      <div className="flex flex-col gap-3">
        <ErrorNotice error={page.error} />
        <Table
          columns={['Curve', 'Latest version', 'Recorded']}
          selected={curves.findIndex((c) => c.curve_id === selected)}
          onSelect={(index) => setSelected(curves[index]?.curve_id ?? null)}
          rows={curves.map((c) => [c.curve_id, c.version, c.recorded_at])}
        />
        <Pager onFirst={() => setAfter(null)} onNext={() => setAfter(page.data?.next ?? null)} hasNext={Boolean(page.data?.next)} />
        <ErrorNotice error={recipe.error} />
        {recipe.data && (
          <div className="grid gap-4 lg:grid-cols-2">
            <Table
              columns={['Pillar', 'Quote', 'Unit']}
              rows={nodes.map((n) => [JSON.stringify(n.pillar), n.quote.value, n.quote.unit])}
            />
            <JsonBlock value={recipe.data} />
          </div>
        )}
      </div>
    </Panel>
  )
}

/** Direct recipes list their nodes; other calibrations show as JSON only. */
function curveNodes(record: Record<string, unknown> | undefined): CurveNode[] {
  const recipe = record?.recipe as { source?: { Nodes?: CurveNode[] } } | undefined
  return recipe?.source?.Nodes ?? []
}
