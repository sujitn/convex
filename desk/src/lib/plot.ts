// The curve charts' scales. Pure, so the ticks and the tenor under the pointer are tested
// apart from the drawing.

/** The tenors an axis names, in years, where they fall on the curve. */
const TENOR_TICKS = [0.5, 1, 2, 3, 5, 7, 10, 15, 20, 30, 40, 50]

/** The tenors an axis to `longest` years names. */
export function tenorTicks(longest: number): number[] {
  return TENOR_TICKS.filter((tenor) => tenor <= longest)
}

/**
 * How far along the axis `tenor` is, from 0 to 1 at `longest`. The square root gives the
 * first three years, where a strip of futures sits, a third of a thirty-year axis.
 */
export function tenorPosition(tenor: number, longest: number): number {
  return Math.sqrt(tenor / longest)
}

/** The one of `tenors`, in order, nearest `position` on the axis. */
export function tenorAt(position: number, tenors: readonly number[]): number | null {
  const longest = tenors.at(-1)
  if (longest === undefined) return null
  const distance = (tenor: number) => Math.abs(tenorPosition(tenor, longest) - position)
  return tenors.reduce((nearest, tenor) => (distance(tenor) < distance(nearest) ? tenor : nearest))
}

/** A value axis: from `low` to `high`, and its round ticks at `places` decimals. */
export interface ValueAxis {
  low: number
  high: number
  ticks: number[]
  places: number
}

/** About how many steps a value axis is ruled in. */
const VALUE_STEPS = 4

/** An axis over `values` with round ticks, no finer than the `places` decimals the values are shown to. */
export function valueAxis(values: readonly number[], places: number): ValueAxis {
  const least = Math.min(...values)
  const most = Math.max(...values)
  const rough = Math.max((most - least) / VALUE_STEPS, 10 ** -places)
  const power = 10 ** Math.floor(Math.log10(rough))
  const step = [1, 2, 5, 10].map((factor) => factor * power).find((candidate) => candidate >= rough) ?? rough
  const first = Math.floor(least / step)
  // A flat curve still has a height to be drawn in.
  const last = Math.max(Math.ceil(most / step), first + 1)
  const ticks = Array.from({ length: last - first + 1 }, (_, index) => (first + index) * step)
  return { low: first * step, high: last * step, ticks, places: Math.max(0, -Math.floor(Math.log10(step) + 1e-9)) }
}
