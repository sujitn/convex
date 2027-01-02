import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useSession, type OverrideProposal } from '@convex/api-client'
import { useEffect, useMemo, useRef, useState } from 'react'
import { Age } from '../components/Age'
import { BookPicker } from '../components/BookPicker'
import { Refusal, rowButton } from '../components/form'
import { RateCharts } from '../components/RateCharts'
import { StreamBadge } from '../components/StreamBadge'
import { MAX_SUMMARY_BOOKS } from '../lib/books'
import { effectOnceLanded, type ApprovalEffect, type NoEffect } from '../lib/curveMoves'
import { findCurve, GROUP_STATUS, lateFixingText, nodeTenor, type LiveCurveGroup } from '../lib/curves'
import { failureNotice } from '../lib/failure'
import { useFollowedBooks } from '../lib/followedBooks'
import { codeWords } from '../lib/format'
import { useFollowedResults } from '../lib/heldResults'
import {
  approveProposal,
  curveOverrides,
  groupsRebuilt,
  isSameValue,
  proposedOverride,
  proposedRequest,
  trialFinding,
  triedCurve,
  type OverrideRequest,
  type OverrideTrial,
  type TriedCurve,
} from '../lib/overrides'
import { useReadOnChange } from '../lib/readOnChange'
import { pricedBondsQuery, readLiveCurves, readOverrides } from '../lib/reads'
import type { Bond } from '../lib/sheet'
import { ApprovalMoves } from './ApprovalMoves'
import { NodeTable } from './NodeTable'
import { InForceList, ProposalList } from './OverrideLists'
import { OverrideTicket } from './OverrideTicket'

// The curves the Live results are priced on: each instrument with its source's value and any
// override, and the curve drawn. An override is tried on the curve, proposed, then approved,
// and the screen shows what the approval moved.

/** The shortest time between two reads of the curves as results name new versions of them. */
const CURVES_READ_MS = 500
/** How often the curves and the overrides are read again whatever the stream says. */
const REFRESH_MS = 5000
/** How often an approval's effect is looked for. */
const LANDING_POLL_MS = 50

/** The query that holds the curves, which an approval's own reads keep current. */
const LIVE_CURVES = ['live-curves']

/** What an approval made here came to. */
type ApprovalOutcome = { kind: 'compared'; effect: ApprovalEffect } | { kind: 'not_compared' | 'rebuilds_no_curve' | NoEffect }

/** Why nothing is compared. */
const UNCOMPARED_TEXT = {
  none: 'Approve an override here to compare bonds, books and limits before and after it.',
  not_compared: 'Approved. What it moved is not shown, since the curves could not be tried with it first.',
  rebuilds_no_curve: 'Approved. It gives no curve the runtime builds a new value.',
  no_prior_result: 'Approved. What it moved is not shown, since no result had arrived before it.',
  not_landed: 'Approved. What it moved is not shown, since no result on the new curve arrived in time.',
}

const pause = (milliseconds: number) => new Promise<void>((resume) => setTimeout(resume, milliseconds))

/** What `read` gives, unless `signal` is aborted first: a read still waiting its turn does not hear it. */
function unlessAborted<T>(read: Promise<T>, signal: AbortSignal): Promise<T> {
  const aborted = new Promise<never>((_, refuse) => {
    if (signal.aborted) refuse(signal.reason)
    signal.addEventListener('abort', () => refuse(signal.reason), { once: true })
  })
  return Promise.race([read, aborted])
}

/** A signal aborted when the page closes, as it does for another token. */
function usePageSignal() {
  const signal = useRef(new AbortController().signal)
  useEffect(() => {
    const controller = new AbortController()
    signal.current = controller.signal
    return () => controller.abort()
  }, [])
  return signal
}

export function CurveMonitor() {
  const { call, token } = useSession()
  const client = useQueryClient()
  const pageSignal = usePageSignal()
  const books = useFollowedBooks(MAX_SUMMARY_BOOKS)
  const priced = useQuery(pricedBondsQuery(call))
  const instrumentIds = useMemo(() => priced.data?.rules.map((rule) => rule.instrument_id) ?? [], [priced.data])
  const bonds = useMemo(() => new Map<string, Bond>(priced.data?.bonds.map((bond) => [bond.instrument_id, bond])), [priced.data])
  const results = useFollowedResults(token, instrumentIds, books.bookIds)

  const live = useQuery({
    queryKey: LIVE_CURVES,
    queryFn: ({ signal }) => readLiveCurves(call, signal),
    refetchInterval: REFRESH_MS,
  })
  // A result names the version of each curve it was priced on, so a new one says to read again.
  useReadOnChange(live, results.curvesRead, true, CURVES_READ_MS)
  const setId = live.data?.set_id ?? null
  const overrides = useQuery({
    queryKey: ['curve-overrides', setId],
    queryFn: async ({ signal }) => curveOverrides(await readOverrides(call, setId ?? '', signal)),
    enabled: setId !== null,
    refetchInterval: REFRESH_MS,
  })
  const readAgain = () => {
    void client.invalidateQueries({ queryKey: ['curve-overrides'] })
    void client.invalidateQueries({ queryKey: LIVE_CURVES })
  }

  const [chosenCurveId, setChosenCurveId] = useState<string | null>(null)
  const [chosenLabel, setChosenLabel] = useState<string | null>(null)
  const groups = live.data?.groups ?? []
  // Two groups may define one curve, which the group lines say.
  const curveIds = [...new Set(groups.flatMap((group) => group.curves.map((curve) => curve.curve_id)))]
  const shown = findCurve(groups, chosenCurveId ?? '') ?? findCurve(groups, curveIds[0] ?? '')
  const node = shown?.curve.nodes.find((candidate) => candidate.label === chosenLabel) ?? null
  const choose = (curveId: string, label: string | null) => {
    setChosenCurveId(curveId)
    setChosenLabel(label)
  }

  const readTrial = async (request: OverrideRequest) =>
    (await call<OverrideTrial>('/api/v1/market/overrides/trial', { method: 'POST', body: request })).data
  const trial = useMutation({ mutationFn: readTrial })
  const tried = trial.data && shown ? triedCurve(trial.data, shown.curve.curve_id) : null
  // While an override is tried the charts show its own two builds: made on the same values,
  // they differ by the override alone.
  const drawn = tried?.before.curve ?? shown?.curve
  const overridden = tried?.after.curve ?? null
  const selectedTenor = node && nodeTenor(node.label, [drawn, overridden])

  const showProposal = (proposal: OverrideProposal) => {
    const { target } = proposedOverride(proposal)
    if (target.kind === 'curve_node') choose(target.curve_id, target.label)
    trial.mutate(proposedRequest(proposal))
  }

  const approval = useMutation({
    mutationFn: async (proposal: OverrideProposal): Promise<ApprovalOutcome> => {
      // The trial names the groups the override moves. One that cannot be made stops no
      // approval: the server judges it again, and there is then nothing to compare.
      const request = proposedRequest(proposal)
      const isShown = trial.data !== undefined && isSameValue(trial.variables, request)
      const found = isShown ? trial.data : await readTrial(request).catch(() => null)
      const before = results.hold()
      const approved = await approveProposal(call, proposal)
      trial.reset()
      void client.invalidateQueries({ queryKey: ['curve-overrides'] })
      if (found === null) return { kind: 'not_compared' }
      const rebuilt = groupsRebuilt(found, approved.definition.definition.target)
      if (rebuilt === null) return { kind: 'rebuilds_no_curve' }
      const effect = await effectOnceLanded(before, rebuilt, approved, {
        groups: async (withinMs) => {
          // Nothing read for one token is kept for the next.
          const signal = AbortSignal.any([pageSignal.current, AbortSignal.timeout(withinMs)])
          const read = await unlessAborted(readLiveCurves(call, signal), signal)
          client.setQueryData(LIVE_CURVES, read)
          return read.groups
        },
        held: results.hold,
        pause: async () => {
          pageSignal.current.throwIfAborted()
          await pause(LANDING_POLL_MS)
        },
        now: () => performance.now(),
      })
      return typeof effect === 'string' ? { kind: effect } : { kind: 'compared', effect }
    },
    onSettled: readAgain,
  })

  if (live.isPending) return <p className="text-sm text-slate-400">Reading the Live curves…</p>
  if (!live.data) return <p className="text-sm text-red-400">{failureNotice(live.error)}</p>

  return (
    <div className="flex flex-col gap-4">
      <div className="flex flex-wrap items-center gap-4 text-xs text-slate-400">
        {shown && curveIds.length > 1 && (
          <select
            aria-label="Curve"
            value={shown.curve.curve_id}
            onChange={(event) => choose(event.target.value, null)}
            className="rounded border border-slate-700 bg-slate-950 px-2 py-0.5 font-mono text-slate-100"
          >
            {curveIds.map((curveId) => (
              <option key={curveId}>{curveId}</option>
            ))}
          </select>
        )}
        {setId === null ? <span>The runtime builds no curve.</span> : <span>built from {setId}</span>}
        <span>
          results <StreamBadge status={results.status} />
        </span>
        {live.error && <span className="text-red-400">{failureNotice(live.error)}</span>}
        {results.refusal && <span className="text-amber-300">{results.refusal}</span>}
      </div>
      {groups.map((group) => (
        <GroupStatus key={group.curve_group_id} group={group} />
      ))}
      {shown && drawn && setId !== null && (
        <div className="grid items-start gap-6 xl:grid-cols-[minmax(0,1.15fr)_minmax(0,1fr)]">
          <div className="flex flex-col gap-4">
            <NodeTable
              curve={shown.curve}
              drawn={drawn}
              tried={overridden}
              selectedLabel={node?.label ?? null}
              onSelect={(label) => choose(shown.curve.curve_id, label)}
            />
            {node ? (
              <OverrideTicket
                key={`${shown.curve.curve_id}/${node.label}`}
                setId={setId}
                curveId={shown.curve.curve_id}
                node={node}
                tried={(trial.data && trial.variables) ?? null}
                isTriedBuilt={trial.data !== undefined && trial.data.broken_group === null}
                isTrying={trial.isPending}
                onTry={trial.mutate}
                onProposed={readAgain}
              />
            ) : (
              shown.curve.nodes.length > 0 && <p className="text-xs text-slate-500">Select an instrument to override its value.</p>
            )}
            {trial.error && <Refusal error={trial.error} />}
            {trial.data && (
              <TrialSummary
                trial={trial.data}
                tried={tried}
                isStale={tried !== null && readAt(shown.group) > readAt(tried.before.group)}
                onTryAgain={() => trial.variables && trial.mutate(trial.variables)}
                onClose={trial.reset}
              />
            )}
          </div>
          <RateCharts curve={drawn} tried={overridden} selectedTenor={selectedTenor} />
        </div>
      )}
      {setId !== null && (
        <div className="grid items-start gap-6 rounded border border-slate-800 p-3 xl:grid-cols-[minmax(0,1.15fr)_minmax(0,1fr)]">
          <ProposalList
            proposals={overrides.data?.proposals ?? []}
            onShow={showProposal}
            onApprove={approval.mutate}
            isApproving={approval.isPending}
            approvalError={approval.error}
            onWithdrawn={readAgain}
          />
          <InForceList overrides={overrides.data?.overrides ?? []} onEnded={readAgain} />
          {overrides.error && <Refusal error={overrides.error} />}
        </div>
      )}
      <section className="flex flex-col gap-2 rounded border border-slate-800 p-3">
        <div className="flex flex-wrap items-center gap-4 text-xs text-slate-400">
          <h2 className="font-medium">What the last approval moved</h2>
          <BookPicker books={books} />
        </div>
        {approval.data?.kind === 'compared' ? (
          <ApprovalMoves effect={approval.data.effect} bonds={bonds} />
        ) : (
          <p className="text-xs text-slate-500">
            {approval.isPending ? 'Waiting for the first results on the new curve…' : UNCOMPARED_TEXT[approval.data?.kind ?? 'none']}
          </p>
        )}
      </section>
    </div>
  )
}

/** When the values a group's last build read were read, in milliseconds. */
const readAt = (group: LiveCurveGroup) => Date.parse(group.values_read_at ?? '') || 0

/** Whether results are priced on a group, and why not; the age of its values; its contested curves and late rates. */
function GroupStatus({ group }: { group: LiveCurveGroup }) {
  const { text, tone } = GROUP_STATUS[group.status]
  const quality = group.curves.find((curve) => curve.built)?.built?.quality
  return (
    <div className="flex flex-col gap-1 text-xs text-slate-400">
      <p>
        Group <span className="font-mono text-slate-200">{group.curve_group_id}</span>{' '}
        <span className={tone}>
          {text}
          {group.reason && `: ${group.reason}`}
        </span>
        {group.values_read_at && (
          <>
            {' · values read '}
            <Age of={group.values_read_at} /> ago
          </>
        )}
        {quality && quality !== 'Valid' && <span className="text-amber-300"> · {codeWords(quality).toLowerCase()}</span>}
      </p>
      {group.curves
        .filter((curve) => curve.is_contested)
        .map(({ curve_id }) => (
          <p key={curve_id} className="text-amber-300">
            {curve_id} is defined by another group too, so no result reads it
          </p>
        ))}
      {group.late_fixings.map((fixing) => (
        <p key={`${fixing.index_id}/${fixing.observation_date}`} className="text-amber-300">
          {lateFixingText(fixing)}
        </p>
      ))}
    </div>
  )
}

interface TrialSummaryProps {
  trial: OverrideTrial
  /** The curve shown, without the override and with it; none where the trial does not move it. */
  tried: TriedCurve | null
  /** Whether the curve has been built again on later values since. */
  isStale: boolean
  onTryAgain: () => void
  onClose: () => void
}

/** What the override tried does to the curve shown, in a line or two. */
function TrialSummary({ trial, tried, isStale, onTryAgain, onClose }: TrialSummaryProps) {
  const { text, isBroken } = trialFinding(trial, tried)
  return (
    <div className="flex flex-wrap items-center gap-3 text-xs">
      <span className={isBroken ? 'text-red-400' : 'text-slate-200'}>{text}</span>
      {isStale && (
        <>
          <span className="text-slate-500">the curve has moved since</span>
          <button type="button" className={rowButton} onClick={onTryAgain}>
            Try again
          </button>
        </>
      )}
      <button type="button" className={rowButton} onClick={onClose}>
        Clear
      </button>
    </div>
  )
}
