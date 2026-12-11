import { useQuery } from '@tanstack/react-query'
import { useState } from 'react'
import { type QuoteValue, useSession } from '@convex/api-client'
import { ProposalTable } from '../components/Proposals'
import { SetPicker } from '../components/SetPicker'
import { ErrorNotice, JsonBlock, Panel, Table } from '../components/ui'
import { formatMeasure } from '../lib/admin'
import { overrideTarget } from '../lib/proposals'
import { overrideListQuery } from '../lib/queries'

/**
 * One set's overrides in force and its open proposals. The token pasted above is the one
 * identity every decision is made as: approving under a controller's policy takes the
 * controller's token, since no identity holds both trader and controller roles.
 */
export function OverridesPage() {
  const { call } = useSession()
  const [setId, setSetId] = useState<string | null>(null)
  const [selected, setSelected] = useState<number | null>(null)
  const list = useQuery({ ...overrideListQuery(call, setId ?? ''), enabled: setId !== null })
  const overrides = list.data?.overrides ?? []
  const chosen = selected === null ? undefined : overrides[selected]
  return (
    <div className="flex flex-col gap-4">
      <Panel title="Overrides">
        <div className="flex flex-col gap-3">
          <SetPicker
            setId={setId}
            onChange={(id) => {
              setSetId(id)
              setSelected(null)
            }}
          />
          <ErrorNotice error={list.error} />
          {list.data && (
            <Table
              columns={['Target', 'Value', 'Reason', 'Until', 'Approved by', 'Version']}
              selected={selected}
              onSelect={setSelected}
              rows={overrides.map((record) => {
                const held = record.definition.definition as {
                  target: Record<string, unknown>
                  value: QuoteValue
                  reason: string
                  approved_by: string
                  effective: { until: string | null }
                }
                return [
                  overrideTarget(held.target),
                  formatMeasure(held.value),
                  held.reason,
                  held.effective.until ?? 'open',
                  held.approved_by,
                  record.version,
                ]
              })}
            />
          )}
          {chosen && <JsonBlock value={chosen} />}
        </div>
      </Panel>
      {list.data && (
        <Panel title="Override proposals">
          <ProposalTable proposals={list.data.proposals} />
        </Panel>
      )}
    </div>
  )
}
