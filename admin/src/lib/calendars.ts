import { type MasterRecord, writeExact } from '@convex/api-client'

type Json = Record<string, unknown>

/** A calendar being revised: its definition as exact text, and the version it replaces. */
export interface CalendarDraft {
  calendarId: string
  version: number
  definition: string
}

/**
 * The draft revising `exact`, a calendar read with `readExact`, at `version`, the plain
 * number the same record lists. The version stays as read, so a refresh never moves a draft
 * onto a version it was not written against.
 */
export function calendarDraft(exact: MasterRecord, version: number): CalendarDraft {
  const definition = exact.definition.definition
  return { calendarId: String(definition.calendar_id), version, definition: writeExact(definition) }
}

/** How a calendar version decides its business days: rules this build compiles in, or a stored table. */
export function calendarRules(definition: Json): string {
  if (typeof definition.code === 'string') return `compiled ${definition.code}, rules ${String(definition.rule_version)}`
  const weekend = Array.isArray(definition.weekend_days) ? definition.weekend_days.join(', ') : ''
  const holidays = Array.isArray(definition.holidays) ? definition.holidays.length : 0
  return `stored table: weekend ${weekend || 'none'}, ${holidays} holidays`
}

/** A year's holidays by month, as `YYYY-MM`, each month's days in date order. */
export function holidaysByMonth(holidays: string[]): { month: string; days: string[] }[] {
  const months = new Map<string, string[]>()
  for (const day of [...holidays].sort()) {
    const month = day.slice(0, 7)
    months.set(month, [...(months.get(month) ?? []), day])
  }
  return [...months].map(([month, days]) => ({ month, days }))
}
