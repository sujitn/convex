import { type MasterRecord } from '@convex/api-client'
import { useMarketDataSets } from '../lib/queries'
import { setIdOf } from '../lib/sets'
import { Button, ErrorNotice, Field, inputClass } from './ui'

/** Choose a market data set from its definitions, a page at a time. */
export function SetPicker({
  setId,
  onChange,
}: {
  setId: string | null
  /** The chosen set's ID and its definition. */
  onChange: (setId: string, definition: MasterRecord) => void
}) {
  const { page, items, first, next } = useMarketDataSets()
  return (
    <div className="flex flex-col gap-2">
      <div className="flex items-end gap-2">
        <Field label="Market data set">
          <select
            value={setId ?? ''}
            onChange={(event) => {
              const item = items.find((candidate) => setIdOf(candidate) === event.target.value)
              if (item) onChange(setIdOf(item), item)
            }}
            className={inputClass}
          >
            <option value="" disabled>
              Choose a set
            </option>
            {setId !== null && !items.some((item) => setIdOf(item) === setId) && <option value={setId}>{setId}</option>}
            {items.map((item) => (
              <option key={setIdOf(item)} value={setIdOf(item)}>
                {setIdOf(item)} ({String(item.definition.definition.purpose)})
              </option>
            ))}
          </select>
        </Field>
        <Button tone="plain" onClick={first}>
          First sets
        </Button>
        <Button tone="plain" onClick={next} disabled={!page.data?.next}>
          More sets
        </Button>
      </div>
      <ErrorNotice error={page.error} />
    </div>
  )
}
