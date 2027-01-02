import { useMutation } from '@tanstack/react-query'
import {
  useSession,
  writeHeaders,
  type MarketOverride,
  type OverrideProposal,
  type OverrideRecord,
} from '@convex/api-client'
import { Refusal, rowButton } from '../components/form'
import { NUMBER_CELL, TableHead, type Column } from '../components/TableHead'
import { serverNow, useServerNow } from '../lib/clock'
import { formatNodeValue } from '../lib/curves'
import { codeWords, formatCountdown, secondsLeft } from '../lib/format'
import {
  decisionRequest,
  endNowRequest,
  isInForce,
  isWithoutIdentity,
  openProposal,
  proposedOverride,
  targetKey,
  targetLabel,
} from '../lib/overrides'
import { readOverrides } from '../lib/reads'

// The set's open proposals, each shown on the curve, approved or withdrawn, and its
// overrides in force, each ended early.

const OVERRIDE_COLUMNS: Column[] = [
  { heading: 'Override' },
  { heading: 'Value', isNumeric: true },
  { heading: 'Reason' },
  { heading: 'Expires in', isNumeric: true },
  { heading: '' },
]

/** How long until `until` on the server's clock. */
function CountdownCell({ until }: { until: string }) {
  const now = useServerNow()
  return <td className={`${NUMBER_CELL} text-slate-400`}>{Date.parse(until) <= now ? 'expired' : formatCountdown(secondsLeft(until, now))}</td>
}

/** What an override says: its target, its value as its market quotes it, and why. */
function OverrideCells({ override, subject }: { override: MarketOverride; subject: string }) {
  const { value, reason, note } = override
  return (
    <>
      <td className="px-2 py-0.5 font-mono text-slate-200" title={subject}>
        {targetLabel(override.target)}
      </td>
      <td className={`${NUMBER_CELL} text-amber-300`} title={`${value.value} ${codeWords(value.unit)}`}>
        {formatNodeValue(value.value, value.unit)}
      </td>
      <td className="px-2 py-0.5 text-slate-400">
        {codeWords(reason)}
        {note && <span className="text-slate-500"> · {note}</span>}
      </td>
    </>
  )
}

interface ProposalListProps {
  proposals: readonly OverrideProposal[]
  /** Show what a proposal would do to the curves. */
  onShow: (proposal: OverrideProposal) => void
  /** Approve a proposal and compare what it moved. */
  onApprove: (proposal: OverrideProposal) => void
  isApproving: boolean
  approvalError: Error | null
  onWithdrawn: () => void
}

export function ProposalList({ proposals, onShow, onApprove, isApproving, approvalError, onWithdrawn }: ProposalListProps) {
  const { call } = useSession()
  const withdraw = useMutation({
    mutationFn: async (proposal: OverrideProposal) => {
      const { path, options } = decisionRequest(proposal, 'withdraw', crypto.randomUUID())
      await call(path, options)
    },
    onSuccess: onWithdrawn,
  })
  const isDeciding = isApproving || withdraw.isPending
  return (
    <section className="flex flex-col gap-2 text-xs">
      <h2 className="font-medium text-slate-400">Awaiting approval</h2>
      {proposals.length === 0 ? (
        <p className="text-slate-500">No proposals.</p>
      ) : (
        <table className="w-full border-collapse">
          <TableHead columns={OVERRIDE_COLUMNS} />
          <tbody>
            {proposals.map((proposal) => {
              const override = proposedOverride(proposal)
              return (
                <tr key={`${targetKey(override.target)}@${proposal.version}`} className="border-t border-slate-800">
                  <OverrideCells override={override} subject={`proposed by ${proposal.definition.definition.proposed_by}`} />
                  <CountdownCell until={override.effective.until} />
                  <td className="flex justify-end gap-1 px-2 py-0.5">
                    <button type="button" className={rowButton} onClick={() => onShow(proposal)}>
                      Show
                    </button>
                    <button
                      type="button"
                      className="rounded bg-sky-700 px-2 py-0.5 text-white hover:bg-sky-600 disabled:opacity-40"
                      disabled={isDeciding}
                      onClick={() => onApprove(proposal)}
                    >
                      Approve
                    </button>
                    <button type="button" className={rowButton} disabled={isDeciding} onClick={() => withdraw.mutate(proposal)}>
                      Withdraw
                    </button>
                  </td>
                </tr>
              )
            })}
          </tbody>
        </table>
      )}
      {proposals.some(isWithoutIdentity) && (
        <p className="text-slate-500">
          Nobody signs in to this server, so one person plays both parts here: the trader who proposes and the one who approves.
        </p>
      )}
      {(approvalError ?? withdraw.error) && <Refusal error={approvalError ?? withdraw.error} />}
    </section>
  )
}

export function InForceList({ overrides, onEnded }: { overrides: readonly OverrideRecord[]; onEnded: () => void }) {
  const { call } = useSession()
  const now = useServerNow()
  const held = overrides.filter((record) => isInForce(record.definition.definition, now))
  const end = useMutation({
    mutationFn: async (record: OverrideRecord) => {
      // Where a policy needs a second subject, setting an override replaces its open proposal.
      const { set_id, target } = record.definition.definition
      const { proposals } = await readOverrides(call, set_id)
      if (openProposal(proposals, target)) {
        throw new Error(`${targetLabel(target)} has an open proposal: approve or withdraw that first`)
      }
      const reply = await call<OverrideProposal>('/api/v1/market/overrides', {
        method: 'PUT',
        body: endNowRequest(record, serverNow()),
        headers: writeHeaders(crypto.randomUUID(), record.version),
      })
      if (reply.status !== 202) return
      // What that opened expires before anyone could approve it.
      const { path, options } = decisionRequest(reply.data, 'withdraw', crypto.randomUUID())
      await call(path, options)
      throw new Error('ending it takes a second person here: propose the same value with a short expiry, and have that approved')
    },
    onSettled: onEnded,
  })
  return (
    <section className="flex flex-col gap-2 text-xs">
      <h2 className="font-medium text-slate-400">Overrides in force</h2>
      {held.length === 0 ? (
        <p className="text-slate-500">None: every instrument reads its source.</p>
      ) : (
        <table className="w-full border-collapse">
          <TableHead columns={OVERRIDE_COLUMNS} />
          <tbody>
            {held.map((record) => {
              const override = record.definition.definition
              return (
                <tr key={targetKey(override.target)} className="border-t border-slate-800">
                  <OverrideCells
                    override={override}
                    subject={`proposed by ${override.proposed_by}, approved by ${override.approved_by}`}
                  />
                  <CountdownCell until={override.effective.until} />
                  <td className="px-2 py-0.5 text-right">
                    <button type="button" className={rowButton} disabled={end.isPending} onClick={() => end.mutate(record)}>
                      End now
                    </button>
                  </td>
                </tr>
              )
            })}
          </tbody>
        </table>
      )}
      {end.error && <Refusal error={end.error} />}
    </section>
  )
}
