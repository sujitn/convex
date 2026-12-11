import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState } from 'react'
import { type MasterRecord, useSession } from '@convex/api-client'
import { newIdempotencyKey } from '../lib/admin'
import { type Decision, decisionRequest, proposalTarget, proposedChange, readsChangedBy } from '../lib/proposals'
import { Button, ErrorNotice, JsonBlock, Panel, Table } from './ui'

/** Open proposals to change a calendar, for a caller granted each one's source. */
export function CalendarProposals() {
  const { call } = useSession()
  const proposals = useQuery({
    queryKey: ['calendar-proposals'],
    queryFn: async ({ signal }) =>
      (await call<{ proposals: MasterRecord[] }>('/api/v1/reference/calendars/proposals', { signal })).data.proposals,
  })
  return (
    <Panel title="Calendar proposals">
      <div className="flex flex-col gap-3">
        <ErrorNotice error={proposals.error} />
        {proposals.data && <ProposalTable proposals={proposals.data} />}
      </div>
    </Panel>
  )
}

/**
 * Open proposals, each approved or withdrawn through its own kind's route at its version.
 * The server decides who may: the proposer may not approve their own, and a 403 says why.
 */
export function ProposalTable({ proposals }: { proposals: MasterRecord[] }) {
  const { call } = useSession()
  const client = useQueryClient()
  const [selected, setSelected] = useState<number | null>(null)
  const decide = useMutation({
    mutationFn: async ({ proposal, decision }: { proposal: MasterRecord; decision: Decision }) => {
      const request = decisionRequest(proposal, decision, newIdempotencyKey(decision))
      await call<MasterRecord>(request.path, { method: 'POST', body: request.body, headers: request.headers })
    },
    onSuccess: (_, { proposal }) => {
      setSelected(null)
      return Promise.all(readsChangedBy(proposal).map((queryKey) => client.invalidateQueries({ queryKey })))
    },
  })
  const chosen = selected === null ? undefined : proposals[selected]
  const proposer = (proposal: MasterRecord) => String(proposal.definition.definition.proposed_by)
  return (
    <div className="flex flex-col gap-3">
      <Table
        columns={['Changes', 'Kind', 'Proposed by', 'Replaces version', 'Proposal version', 'Recorded']}
        selected={selected}
        onSelect={setSelected}
        rows={proposals.map((proposal) => [
          proposalTarget(proposal),
          proposedChange(proposal).kind,
          proposer(proposal),
          (proposal.definition.definition.base_version as number | undefined) ?? 'first',
          proposal.version,
          proposal.recorded_at,
        ])}
      />
      <ErrorNotice error={decide.error} />
      {decide.isSuccess && (
        <p className="text-sm font-medium text-emerald-800">
          {decide.variables.decision === 'withdraw' ? 'Withdrawn.' : 'Approved and committed.'}
        </p>
      )}
      {chosen && (
        <div className="flex flex-col gap-2">
          <div className="flex gap-2">
            <Button disabled={decide.isPending} onClick={() => decide.mutate({ proposal: chosen, decision: 'approve' })}>
              Approve
            </Button>
            <Button
              tone="plain"
              disabled={decide.isPending}
              onClick={() => decide.mutate({ proposal: chosen, decision: 'withdraw' })}
            >
              Withdraw
            </Button>
          </div>
          <JsonBlock value={proposedChange(chosen).definition} />
        </div>
      )}
    </div>
  )
}
