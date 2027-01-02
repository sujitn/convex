import { useQueries } from '@tanstack/react-query'
import { useSession } from '@convex/api-client'
import { memo } from 'react'
import { NUMBER_CELL, TableHead, type Column } from '../components/TableHead'
import { changeOf, type ApprovalEffect, type BondMove, type LimitMove, type Move, type Moved } from '../lib/curveMoves'
import { formatAmount, formatMeasure, formatBasisPointChange, formatSigned, formatSignedAmount } from '../lib/format'
import { formatLimitChange, formatLimitValue, LIMIT_TONE, measureLabel } from '../lib/limits'
import { limitStatusQuery } from '../lib/reads'
import { isQuotedInThirtySeconds, type Bond } from '../lib/sheet'

// What an approval moved, by bond, by book and by limit: each value just before it and once
// priced on the new curve. The feed moves values between the two as well, and the screen says
// so; what the curve itself moved by is the trial's, which is exact.

const BOND_COLUMNS: Column[] = [
  { heading: 'Bond' },
  { heading: 'Clean before', isNumeric: true },
  { heading: 'After', isNumeric: true },
  { heading: 'Change', isNumeric: true, title: 'Points per 100' },
  { heading: 'Yield, bp', isNumeric: true },
]

const BOOK_COLUMNS: Column[] = [
  { heading: 'Book' },
  { heading: 'Value before', isNumeric: true },
  { heading: 'After', isNumeric: true },
  { heading: 'Change', isNumeric: true },
  { heading: 'DV01', isNumeric: true },
]

const LIMIT_COLUMNS: Column[] = [
  { heading: 'Book' },
  { heading: 'Limit' },
  { heading: 'Measure' },
  { heading: 'Before', isNumeric: true },
  { heading: 'After', isNumeric: true },
  { heading: 'Change', isNumeric: true },
  { heading: 'Status' },
]

/** A value on one side of a move; `none` where it had none. */
function SideCell({ value, format, none }: { value: number | null; format: (value: number) => string; none: string }) {
  if (value === null) return <td className="px-2 py-0.5 text-right text-amber-300">{none}</td>
  return <td className={`${NUMBER_CELL} text-slate-300`}>{format(value)}</td>
}

/** How far a value moved; blank where it had none on a side. */
function ChangeCell({ move, format }: { move: Move; format: (change: number) => string }) {
  const change = changeOf(move)
  return <td className={`${NUMBER_CELL} text-slate-100`}>{change === null ? '' : format(change)}</td>
}

/** A bond's clean price, a Treasury's in 32nds as on the sheet, and how far it and the yield moved. */
function BondRow({ move, bond }: { move: BondMove; bond: Bond | null }) {
  const isThirtySeconds = isQuotedInThirtySeconds(bond)
  const price = (value: number) => formatMeasure(value, 'price_per_100', isThirtySeconds)
  return (
    <tr className="border-t border-slate-800">
      <td className="px-2 py-0.5 text-slate-200">{bond?.description ?? move.instrumentId}</td>
      <SideCell value={move.cleanPrice.before} format={price} none={move.status.before.toLowerCase()} />
      <SideCell value={move.cleanPrice.after} format={price} none={move.status.after.toLowerCase()} />
      <ChangeCell move={move.cleanPrice} format={(change) => formatSigned(change, 3)} />
      <ChangeCell move={move.yield} format={formatBasisPointChange} />
    </tr>
  )
}

/** How many rows did not move, under those that did. */
function Unmoved({ moved, unmovedCount }: Moved<unknown>) {
  return (
    <p className="px-2 py-1 text-slate-500">
      {moved.length === 0 ? 'None moved.' : unmovedCount > 0 && `${unmovedCount} more did not move.`}
    </p>
  )
}

interface ApprovalMovesProps {
  effect: ApprovalEffect
  bonds: ReadonlyMap<string, Bond>
}

/** Drawn again only for another approval: up to a row a bond, on a page that reads its curves every few seconds. */
export const ApprovalMoves = memo(function ApprovalMoves({ effect, bonds }: ApprovalMovesProps) {
  const { bondsBehind, booksBehind } = effect
  return (
    <div className="flex flex-col gap-3">
      <p className="text-xs text-slate-400">
        Each value just before the approval and {effect.seconds.toFixed(1)} s later, on the new curve. What the feed moved in between is
        counted too; the curve’s own change is the trial’s.
        {!effect.hasLanded && <span className="text-amber-300"> Some results had not moved to the new curve by then.</span>}
      </p>
      <div className="grid items-start gap-6 text-xs xl:grid-cols-2">
        <section>
          <h3 className="mb-1 font-medium text-slate-400">Bonds on the curve: {effect.bonds.moved.length} moved</h3>
          <div className="max-h-[28rem] overflow-auto">
            <table className="w-full border-collapse">
              <TableHead columns={BOND_COLUMNS} />
              <tbody>
                {effect.bonds.moved.map((move) => (
                  <BondRow key={move.instrumentId} move={move} bond={bonds.get(move.instrumentId) ?? null} />
                ))}
              </tbody>
            </table>
          </div>
          <Unmoved {...effect.bonds} />
          {bondsBehind.length > 0 && (
            <p className="px-2 text-amber-300">
              Failed before, and not calculated since: {bondsBehind.map((id) => bonds.get(id)?.description ?? id).join(', ')}.
            </p>
          )}
        </section>
        <div className="flex flex-col gap-4">
          <section>
            <h3 className="mb-1 font-medium text-slate-400">Books</h3>
            <table className="w-full border-collapse">
              <TableHead columns={BOOK_COLUMNS} />
              <tbody>
                {effect.books.map((book) => (
                  <tr key={book.bookId} className="border-t border-slate-800">
                    <td className="px-2 py-0.5 font-mono text-slate-200">
                      {book.bookId} <span className="text-slate-500">{book.currency}</span>
                    </td>
                    <SideCell value={book.marketValue.before} format={formatAmount} none="unknown" />
                    <SideCell value={book.marketValue.after} format={formatAmount} none="unknown" />
                    <ChangeCell move={book.marketValue} format={formatSignedAmount} />
                    <ChangeCell move={book.dv01} format={formatSignedAmount} />
                  </tr>
                ))}
              </tbody>
            </table>
            <p className="px-2 py-1 text-slate-500">
              {effect.books.length === 0 && 'No followed book moved. '}
              {booksBehind.length > 0 && `Not evaluated since: ${booksBehind.join(', ')}.`}
            </p>
          </section>
          <LimitMoves limits={effect.limits} />
        </div>
      </div>
    </div>
  )
})

function LimitMoves({ limits }: { limits: Moved<LimitMove> }) {
  const { call } = useSession()
  const { moved } = limits
  // A summary gives a limit's value and status only; the status route says what it bounds.
  const setVersions = new Map(moved.map((limit) => [limit.bookId, limit.setVersion]))
  const bookIds = [...setVersions.keys()]
  const evaluations = useQueries({ queries: [...setVersions].map(([bookId, version]) => limitStatusQuery(call, bookId, version)) })
  const measureOf = (bookId: string, limitId: string) =>
    evaluations[bookIds.indexOf(bookId)]?.data?.find((limit) => limit.limit_id === limitId)?.measure
  return (
    <section>
      <h3 className="mb-1 font-medium text-slate-400">Limits</h3>
      <table className="w-full border-collapse">
        <TableHead columns={LIMIT_COLUMNS} />
        <tbody>
          {moved.map(({ bookId, limitId, value, status }) => {
            const measure = measureOf(bookId, limitId)
            const shown = (side: string | undefined) => (side === undefined ? '—' : measure ? formatLimitValue(measure, side) : side)
            return (
              <tr key={`${bookId}/${limitId}`} className="border-t border-slate-800">
                <td className="px-2 py-0.5 font-mono text-slate-400">{bookId}</td>
                <td className="px-2 py-0.5 font-mono text-slate-200">{limitId}</td>
                <td className="px-2 py-0.5 text-slate-400">{measure ? measureLabel(measure) : '—'}</td>
                <td className={`${NUMBER_CELL} text-slate-300`}>{shown(value.before)}</td>
                <td className={`${NUMBER_CELL} text-slate-300`}>{shown(value.after)}</td>
                <td className={`${NUMBER_CELL} text-slate-100`}>
                  {measure && value.before !== undefined && value.after !== undefined && formatLimitChange(measure, value.before, value.after)}
                </td>
                <td className="px-2 py-0.5">
                  {status.before !== status.after && <span className={LIMIT_TONE[status.before]}>{status.before} → </span>}
                  <span className={LIMIT_TONE[status.after]}>{status.after}</span>
                </td>
              </tr>
            )
          })}
        </tbody>
      </table>
      <Unmoved {...limits} />
    </section>
  )
}
