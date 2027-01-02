/** A table column: its heading, whether it holds numbers, which are right-aligned, and what it holds, on hover. */
export interface Column {
  heading: string
  isNumeric?: boolean
  title?: string
}

/** A cell of numbers: right-aligned, each digit one width. */
export const NUMBER_CELL = 'px-2 py-0.5 text-right font-mono tabular-nums'

/** A table's heading row. */
export function TableHead({ columns }: { columns: readonly Column[] }) {
  return (
    <thead className="sticky top-0 bg-slate-900 text-slate-400">
      <tr>
        {columns.map(({ heading, isNumeric, title }) => (
          <th key={heading} title={title} className={`px-2 py-1 font-medium ${isNumeric ? 'text-right' : 'text-left'}`}>
            {heading}
          </th>
        ))}
      </tr>
    </thead>
  )
}
