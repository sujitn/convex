import { Age } from '../components/Age'
import { NUMBER_CELL, TableHead, type Column } from '../components/TableHead'
import {
  formatNodeValue,
  formatRate,
  formatTenor,
  FORWARD_RATE,
  nodeTenor,
  observedValue,
  omissionText,
  rateChange,
  ratesAt,
  ZERO_RATE,
  type CurveNode,
  type LiveCurve,
  type RateMeasure,
} from '../lib/curves'
import { codeWords } from '../lib/format'

// A curve's instruments: what each source holds, any override in its place, the value the
// curve is built on and the quote it gives back, and the rates at each pillar.

const NODE_COLUMNS: Column[] = [
  { heading: 'Instrument' },
  { heading: 'Source', isNumeric: true, title: "The source's own value, an overridden instrument's included" },
  { heading: 'Age', isNumeric: true, title: 'How long ago the source observed it' },
  { heading: 'Override', isNumeric: true },
  { heading: 'Used', isNumeric: true, title: "The value the curve is built on, with any spread of the instrument's and shift of the curve's" },
  { heading: 'Fitted', isNumeric: true, title: 'The quote the curve gives back' },
  { heading: 'Pillar' },
  { heading: 'Zero', isNumeric: true, title: 'The continuously compounded zero rate at the pillar, %' },
  { heading: '3M fwd', isNumeric: true, title: 'The simple rate over the three months from the pillar, %' },
]

const CHANGE_COLUMNS: Column[] = [
  { heading: 'Zero Δ', isNumeric: true, title: 'What the override tried moves the zero rate by, in basis points' },
  { heading: 'Fwd Δ', isNumeric: true, title: 'What the override tried moves the three-month forward by, in basis points' },
]

interface NodeTableProps {
  curve: LiveCurve
  /** The build whose rates are shown: the curve's, or the one an override was tried on. */
  drawn: LiveCurve
  tried: LiveCurve | null
  selectedLabel: string | null
  onSelect: (label: string) => void
}

/** The curve's instruments, each selected for an override; with one tried, what it moves at each pillar. */
export function NodeTable({ curve, drawn, tried, selectedLabel, onSelect }: NodeTableProps) {
  if (curve.nodes.length === 0) {
    return <p className="text-xs text-slate-500">{curve.curve_id} has no instruments of its own: it is built on another curve.</p>
  }
  return (
    <div className="overflow-auto rounded border border-slate-800">
      <table className="w-full border-collapse text-xs">
        <TableHead columns={tried ? [...NODE_COLUMNS, ...CHANGE_COLUMNS] : NODE_COLUMNS} />
        <tbody>
          {curve.nodes.map((node) => (
            <NodeRow
              key={node.label}
              node={node}
              tenor={nodeTenor(node.label, [drawn, tried])}
              drawn={drawn}
              tried={tried}
              isSelected={node.label === selectedLabel}
              onSelect={onSelect}
            />
          ))}
        </tbody>
      </table>
    </div>
  )
}

interface NodeRowProps {
  node: CurveNode
  tenor: number | null
  drawn: LiveCurve
  tried: LiveCurve | null
  isSelected: boolean
  onSelect: (label: string) => void
}

function NodeRow({ node, tenor, drawn, tried, isSelected, onSelect }: NodeRowProps) {
  const { observed, override, omission, unit } = node
  const source = observedValue(node)
  const value = (written: string | number | null | undefined) => (written === null || written === undefined ? '' : formatNodeValue(written, unit))
  const rates = ratesAt(drawn, tenor)
  const rate = (measure: RateMeasure) => {
    const read = rates?.[measure.key]
    return read === null || read === undefined ? '' : formatRate(measure, read)
  }
  const change = (measure: RateMeasure) => {
    const moved = rateChange(drawn, tried, tenor, measure.key)
    const text = moved === null ? '' : measure.formatChange(moved)
    return <td className={`${NUMBER_CELL} ${Number(text) === 0 ? 'text-slate-600' : 'text-slate-100'}`}>{text}</td>
  }
  return (
    <tr
      onClick={() => onSelect(node.label)}
      className={`cursor-pointer border-t border-slate-800 ${isSelected ? 'bg-sky-950' : 'hover:bg-slate-900'}`}
      title={node.market_data_key}
    >
      <td className="px-2 py-0.5 font-mono">
        <button type="button" className="text-slate-200">
          {node.label}
        </button>
      </td>
      <td
        className={`${NUMBER_CELL} ${observed && observed.quality !== 'Valid' ? 'text-amber-300' : 'text-slate-300'} ${override ? 'line-through decoration-slate-500' : ''}`}
        title={observed ? `${source} from ${observed.source}, ${codeWords(observed.quality).toLowerCase()}` : undefined}
      >
        {source === undefined ? '—' : value(source)}
      </td>
      <td className={`${NUMBER_CELL} text-slate-500`}>{observed && <Age of={observed.source_time} />}</td>
      <td className={`${NUMBER_CELL} text-amber-300`}>{value(override?.definition.value.value)}</td>
      {omission ? (
        <td colSpan={2} className="px-2 py-0.5 text-right text-amber-300">
          {omissionText(omission)}
        </td>
      ) : (
        <>
          <td className={`${NUMBER_CELL} text-slate-200`}>{value(node.quote)}</td>
          <td className={`${NUMBER_CELL} text-slate-500`}>{value(node.repriced_quote)}</td>
        </>
      )}
      <td className="px-2 py-0.5 font-mono text-slate-500">{node.pillar_date ?? (tenor === null ? '' : formatTenor(tenor))}</td>
      <td className={`${NUMBER_CELL} text-slate-200`}>{rate(ZERO_RATE)}</td>
      <td className={`${NUMBER_CELL} text-slate-200`}>{rate(FORWARD_RATE)}</td>
      {tried && (
        <>
          {change(ZERO_RATE)}
          {change(FORWARD_RATE)}
        </>
      )}
    </tr>
  )
}
