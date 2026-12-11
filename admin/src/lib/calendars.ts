type Json = Record<string, unknown>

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
