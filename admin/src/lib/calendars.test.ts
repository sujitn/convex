import { describe, expect, it } from 'vitest'
import { calendarRules, holidaysByMonth } from './calendars'

describe('calendars', () => {
  it('describe compiled rules and a stored table', () => {
    expect(calendarRules({ code: 'sifma', rule_version: 'convex-calendar-v1' })).toBe(
      'compiled sifma, rules convex-calendar-v1',
    )
    expect(calendarRules({ weekend_days: ['saturday', 'sunday'], holidays: ['2026-01-01', '2026-12-25'] })).toBe(
      'stored table: weekend saturday, sunday, 2 holidays',
    )
    expect(calendarRules({ weekend_days: [], holidays: [] })).toBe('stored table: weekend none, 0 holidays')
  })
  it('group a year by month in date order', () => {
    expect(holidaysByMonth(['2026-12-25', '2026-01-19', '2026-01-01'])).toEqual([
      { month: '2026-01', days: ['2026-01-01', '2026-01-19'] },
      { month: '2026-12', days: ['2026-12-25'] },
    ])
    expect(holidaysByMonth([])).toEqual([])
  })
})
