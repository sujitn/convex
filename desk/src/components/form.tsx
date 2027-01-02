import type { KeyboardEvent, ReactNode } from 'react'
import { isDecimal } from '../lib/decimal'
import { failureNotice } from '../lib/failure'

export const inputClass =
  'rounded border border-slate-700 bg-slate-950 px-2 py-1 font-mono text-sm text-slate-100 focus:border-sky-600 focus:outline-none'

/** The button a form sends with, and a smaller one beside a row. */
export const primaryButton = 'rounded bg-sky-700 px-3 py-1.5 text-sm font-medium text-white hover:bg-sky-600 disabled:opacity-40'
export const rowButton = 'rounded bg-slate-800 px-2 py-0.5 text-slate-200 hover:bg-slate-700 disabled:opacity-40'

/** An input under its label. */
export function Field({ label, children }: { label: string; children: ReactNode }) {
  return (
    <label className="flex flex-col gap-1 text-xs text-slate-400">
      {label}
      {children}
    </label>
  )
}

interface DecimalInputProps {
  value: string
  onChange: (text: string) => void
  onKeyDown?: (event: KeyboardEvent<HTMLInputElement>) => void
}

/** An exact decimal, kept as typed; bordered in red while it is not one. */
export function DecimalInput({ value, onChange, onKeyDown }: DecimalInputProps) {
  return (
    <input
      className={`${inputClass} ${value === '' || isDecimal(value) ? '' : 'border-red-700'}`}
      value={value}
      onChange={(event) => onChange(event.target.value.trim())}
      onKeyDown={onKeyDown}
    />
  )
}

/** Why a request was refused. */
export function Refusal({ error }: { error: unknown }) {
  return <p className="rounded border border-red-900 bg-red-950 px-3 py-2 text-sm text-red-300">{failureNotice(error)}</p>
}
