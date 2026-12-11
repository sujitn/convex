import { useQuery } from '@tanstack/react-query'
import { useState } from 'react'
import { type CalendarYear, type MasterRecord, useSession, writeExact } from '@convex/api-client'
import { CalendarRevision } from '../components/CalendarRevision'
import { CalendarProposals } from '../components/Proposals'
import { Button, ErrorNotice, Field, JsonBlock, Pager, Panel, Table, inputClass } from '../components/ui'
import { calendarRules, holidaysByMonth } from '../lib/calendars'
import { useMasterPage } from '../lib/queries'

const PAGE = 50

/** Calendars: each version's rules, coverage and holidays by year, and their open proposals. */
export function CalendarsPage() {
  return (
    <div className="flex flex-col gap-4">
      <Calendars />
      <CalendarProposals />
    </div>
  )
}

function Calendars() {
  const { page, items, selected, setSelected, chosen, exactChosen, first, next } = useMasterPage('calendar', PAGE)
  /** The chosen calendar's definition as exact text, while it is being revised. */
  const [draft, setDraft] = useState<string | null>(null)
  const definitionOf = (record: MasterRecord) => record.definition.definition
  const revise = () => {
    const exact = exactChosen()
    if (exact) setDraft(writeExact(exact.definition.definition))
  }
  return (
    <>
      <Panel title="Calendars">
        <div className="flex flex-col gap-3">
          <ErrorNotice error={page.error} />
          <Table
            columns={['Calendar', 'Rules', 'Coverage', 'Effective from', 'Version', 'Recorded']}
            selected={selected}
            onSelect={(index) => {
              setSelected(index)
              setDraft(null)
            }}
            rows={items.map((item) => {
              const definition = definitionOf(item)
              const effective = definition.effective as { from: string }
              return [
                String(definition.calendar_id),
                calendarRules(definition),
                `${String(definition.coverage_from)} to ${String(definition.coverage_until)}`,
                effective.from,
                item.version,
                item.recorded_at,
              ]
            })}
          />
          <Pager onFirst={first} onNext={next} hasNext={Boolean(page.data?.next)} />
          {chosen && (
            <div className="flex flex-col gap-3">
              <div>
                <Button tone="plain" onClick={revise}>
                  Revise calendar
                </Button>
              </div>
              <Holidays key={`${String(definitionOf(chosen).calendar_id)}/${chosen.version}`} calendar={chosen} />
              <JsonBlock value={definitionOf(chosen)} />
            </div>
          )}
        </div>
      </Panel>
      {chosen && draft !== null && (
        <CalendarRevision
          key={`${String(definitionOf(chosen).calendar_id)}/${chosen.version}`}
          initial={draft}
          version={chosen.version}
          onClose={() => setDraft(null)}
        />
      )}
    </>
  )
}

/** One calendar version's holidays in a chosen year, as pricing reads them. */
function Holidays({ calendar }: { calendar: MasterRecord }) {
  const { call } = useSession()
  const [year, setYear] = useState(new Date().getUTCFullYear())
  const definition = calendar.definition.definition
  const calendarId = String(definition.calendar_id)
  const [coverageFrom, coverageUntil] = [String(definition.coverage_from), String(definition.coverage_until)]
  // A year is read only once typed whole and inside the calendar's coverage.
  const isCovered =
    Number.isInteger(year) && Number(coverageFrom.slice(0, 4)) <= year && year <= Number(coverageUntil.slice(0, 4))
  const holidays = useQuery({
    queryKey: ['calendar-holidays', calendarId, calendar.version, year],
    enabled: isCovered,
    queryFn: async ({ signal }) => {
      const query = `calendar_id=${encodeURIComponent(calendarId)}&version=${calendar.version}&year=${year}`
      return (await call<CalendarYear>(`/api/v1/reference/calendars/holidays?${query}`, { signal })).data
    },
  })
  const days = holidays.data
  return (
    <div className="flex flex-col gap-2">
      <div className="flex items-end gap-3">
        <Field label="Year">
          <input
            type="number"
            value={year}
            onChange={(event) => setYear(Number(event.target.value))}
            className={`${inputClass} w-28`}
          />
        </Field>
        {!isCovered && (
          <p className="text-sm text-slate-500">
            The calendar covers {coverageFrom} to {coverageUntil}.
          </p>
        )}
        {isCovered && days && (
          <p className="text-sm text-slate-600">
            {days.from} to {days.until} · weekend {days.weekend_days.join(', ') || 'none'} · {days.holidays.length}{' '}
            holidays
          </p>
        )}
      </div>
      <ErrorNotice error={holidays.error} />
      {isCovered && days && (
        <Table
          columns={['Month', 'Holidays']}
          rows={holidaysByMonth(days.holidays).map(({ month, days: dates }) => [month, dates.join(', ')])}
        />
      )}
    </div>
  )
}
