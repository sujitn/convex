import { useQueries, useQuery } from '@tanstack/react-query'
import { type MasterRecord, useSession } from '@convex/api-client'
import { CalendarProposals, ProposalTable } from '../components/Proposals'
import { ErrorNotice, Panel, Table } from '../components/ui'
import { scopeLabel } from '../lib/proposals'
import { type OverrideList, overrideListQuery, SETS_PAGE, useMarketDataSets } from '../lib/queries'
import { setIdOf } from '../lib/sets'

interface PolicyList {
  policies: MasterRecord[]
  proposals: MasterRecord[]
}

/** The fields of an approval policy this page shows. */
interface PolicyView {
  governs: { governed_kind: string; scope: unknown }
  rule: { proposer_role: string; approver_role: string; needs_second_subject: boolean; approver_identity: string }
}

/**
 * Every open proposal this token may read, from each kind's own read: approval policies,
 * calendars, and each set's overrides. A kind the token may not read shows its refusal
 * and hides nothing else. Book limit proposals stay on the Books screen.
 */
export function ApprovalsPage() {
  const { call } = useSession()
  const policies = useQuery({
    queryKey: ['approval-policies'],
    queryFn: async ({ signal }) => (await call<PolicyList>('/api/v1/approval-policies', { signal })).data,
  })
  const sets = useMarketDataSets()
  const overrides = useQueries({
    queries: sets.items.map((set) => ({
      ...overrideListQuery(call, setIdOf(set)),
      select: (list: OverrideList) => list.proposals,
    })),
  })
  const overrideProposals = overrides.flatMap((result) => result.data ?? [])
  const overrideError = sets.page.error ?? overrides.find((result) => result.error)?.error
  return (
    <div className="flex flex-col gap-4">
      <CalendarProposals />
      <Panel title="Override proposals">
        <div className="flex flex-col gap-3">
          <ErrorNotice error={overrideError} />
          <ProposalTable proposals={overrideProposals} />
          {sets.page.data?.next && (
            <p className="text-sm text-slate-500">The first {SETS_PAGE} sets are read; the Overrides screen reads any set.</p>
          )}
        </div>
      </Panel>
      <Panel title="Approval policies">
        <div className="flex flex-col gap-3">
          <ErrorNotice error={policies.error} />
          {policies.data && (
            <>
              <Table
                columns={['Kind', 'Scope', 'Proposer', 'Approver', 'Second subject', 'Approver identity', 'Version']}
                rows={policies.data.policies.map((record) => {
                  const policy = record.definition.definition as unknown as PolicyView
                  return [
                    policy.governs.governed_kind,
                    scopeLabel(policy.governs.scope),
                    policy.rule.proposer_role,
                    policy.rule.approver_role,
                    policy.rule.needs_second_subject ? 'needed' : 'not needed',
                    policy.rule.approver_identity,
                    record.version,
                  ]
                })}
              />
              <h3 className="text-xs font-semibold uppercase text-slate-500">Policy proposals</h3>
              <ProposalTable proposals={policies.data.proposals} />
            </>
          )}
        </div>
      </Panel>
    </div>
  )
}
