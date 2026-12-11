import { useState } from 'react'

/**
 * A table's selected row, held by its identity so it stays on that row as rows move or go:
 * reads answer in any order, and a refresh may add or drop rows before it.
 */
export function useSelectionBy<Row>(rows: Row[], identityOf: (row: Row) => string) {
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const selected = selectedId === null ? -1 : rows.findIndex((row) => identityOf(row) === selectedId)
  return {
    /** The selected row's index, or -1. */
    selected,
    chosen: rows[selected],
    select: (index: number) => {
      const row = rows[index]
      setSelectedId(row === undefined ? null : identityOf(row))
    },
    clear: () => setSelectedId(null),
  }
}
