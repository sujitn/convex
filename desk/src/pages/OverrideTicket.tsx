import { useMutation } from '@tanstack/react-query'
import { useSession, writeHeaders, type OverrideReason } from '@convex/api-client'
import { useState } from 'react'
import { DecimalInput, Field, inputClass, primaryButton, Refusal } from '../components/form'
import { serverNow } from '../lib/clock'
import { formatNodeChange, formatNodeValue, observedValue, unitHint, type CurveNode } from '../lib/curves'
import { isDecimal } from '../lib/decimal'
import {
  DEFAULT_TERM_MS,
  overrideInForce,
  isSameValue,
  OVERRIDE_REASONS,
  OVERRIDE_TERMS,
  overrideRequest,
  type OverrideRequest,
} from '../lib/overrides'
import { readOverrides } from '../lib/reads'

// A value for one instrument of a Live curve in place of its source's: tried on the curve
// first, then proposed. Approving it is another step, in the proposals beside it.

interface OverrideTicketProps {
  setId: string
  curveId: string
  node: CurveNode
  /** The override last tried, whose trial the charts show; none where none is. */
  tried: OverrideRequest | null
  /** Whether that trial leaves every curve built. */
  isTriedBuilt: boolean
  isTrying: boolean
  onTry: (request: OverrideRequest) => void
  onProposed: () => void
}

/** The ticket for one node; mounted again for each, so it starts from that node's value. */
export function OverrideTicket({ setId, curveId, node, tried, isTriedBuilt, isTrying, onTry, onProposed }: OverrideTicketProps) {
  const { call } = useSession()
  const source = observedValue(node)
  // The value as written, so what is typed is in the form its source sends it.
  const [value, setValue] = useState(node.override?.definition.value.value ?? source ?? '')
  const [reason, setReason] = useState<OverrideReason>('source_error')
  const [note, setNote] = useState('')
  const [termMs, setTermMs] = useState(DEFAULT_TERM_MS)

  const target = { kind: 'curve_node', curve_id: curveId, label: node.label } as const
  const quoted = { set_id: setId, target, value: { value, unit: node.unit ?? '' } }
  /** The request as it stands: its term runs from when it is sent, on the server's clock. */
  const request = () => overrideRequest({ ...quoted, reason, note: note.trim() }, serverNow() + termMs)
  const isReady = node.unit !== null && isDecimal(value)
  const isTried = tried !== null && isSameValue(tried, quoted)

  const propose = useMutation({
    mutationFn: async () => {
      // A change names the version in force when it is sent, and none where that has expired.
      const { overrides } = await readOverrides(call, setId)
      const held = overrideInForce(overrides, target, serverNow())
      await call('/api/v1/market/overrides/propose', {
        method: 'POST',
        body: request(),
        headers: writeHeaders(crypto.randomUUID(), held?.version),
      })
    },
    onSuccess: onProposed,
  })
  const edit = (text: string) => {
    setValue(text)
    propose.reset()
  }

  return (
    <form
      className="flex flex-col gap-3"
      onSubmit={(event) => {
        event.preventDefault()
        if (isReady && !isTrying) onTry(request())
      }}
    >
      <p className="text-xs text-slate-400">
        <span className="font-mono text-sm text-slate-200">{node.label}</span> of {curveId} ·{' '}
        {source === undefined ? (
          'its source holds no value'
        ) : (
          <>
            {node.observed?.source} {formatNodeValue(source, node.unit)} <span className="font-mono text-slate-500">({source})</span>
          </>
        )}
      </p>
      <div className="flex flex-wrap items-end gap-3">
        <Field label={`Value (${unitHint(node.unit)})`}>
          <DecimalInput value={value} onChange={edit} />
        </Field>
        <span className="pb-1.5 font-mono text-xs tabular-nums text-slate-300">
          {isDecimal(value) && formatNodeValue(value, node.unit)}
          {isDecimal(value) && source !== undefined && ` · ${formatNodeChange(source, value, node.unit)} from the source`}
        </span>
      </div>
      <div className="flex flex-wrap items-start gap-3">
        <Field label="Reason">
          <select className={inputClass} value={reason} onChange={(event) => setReason(event.target.value as OverrideReason)}>
            {OVERRIDE_REASONS.map((option) => (
              <option key={option.reason} value={option.reason}>
                {option.label}
              </option>
            ))}
          </select>
        </Field>
        <Field label="Expires after">
          <select className={inputClass} value={termMs} onChange={(event) => setTermMs(Number(event.target.value))}>
            {OVERRIDE_TERMS.map((option) => (
              <option key={option.label} value={option.milliseconds}>
                {option.label}
              </option>
            ))}
          </select>
        </Field>
        <Field label="Note (optional)">
          <input className={`${inputClass} w-56`} value={note} maxLength={1024} onChange={(event) => setNote(event.target.value)} />
        </Field>
      </div>
      <div className="flex flex-wrap items-center gap-3 text-xs text-slate-400">
        <button
          type="submit"
          disabled={!isReady || isTrying}
          className="rounded bg-slate-700 px-3 py-1.5 text-sm font-medium text-white hover:bg-slate-600 disabled:opacity-40"
        >
          {isTrying ? 'Trying…' : 'Try on the curve'}
        </button>
        <button
          type="button"
          disabled={!isReady || !isTried || !isTriedBuilt || propose.isPending}
          onClick={() => propose.mutate()}
          className={primaryButton}
        >
          {propose.isPending ? 'Proposing…' : 'Propose'}
        </button>
        {!isTried && <span>a value is tried before it is proposed</span>}
      </div>
      {propose.error && <Refusal error={propose.error} />}
    </form>
  )
}
