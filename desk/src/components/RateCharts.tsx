import { memo, useMemo, useState, type KeyboardEvent, type PointerEvent } from 'react'
import { formatRate, formatRateChange, formatTenor, RATE_MEASURES, rateChange, ratesAt, type LiveCurve, type RateMeasure } from '../lib/curves'
import { tenorAt, tenorPosition, tenorTicks, valueAxis } from '../lib/plot'

// A curve's three-month forward, zero rate and discount factor by tenor, and the same with an
// override tried on it. The charts share one tenor axis and one crosshair, which starts at
// the instrument selected.

/** The chart's own units, which the page scales to its width. */
const CHART = { width: 640, height: 150, left: 46, right: 10, top: 8, bottom: 20 }
const PLOT = { width: CHART.width - CHART.left - CHART.right, height: CHART.height - CHART.top - CHART.bottom }

/** Each curve's colour on the page's background: told apart under each common colour blindness. */
const LINE = { live: '#338ced', tried: '#e76624' }
/** The page's background, which rings a marker so it reads where two lines cross. */
const SURFACE = '#020617'

interface RateChartsProps {
  /** The curve results are priced on, or the one an override was tried on. */
  curve: LiveCurve
  /** The same curve with the override tried; none where none is. */
  tried: LiveCurve | null
  /** The tenor of the instrument selected, where the crosshair rests. */
  selectedTenor: number | null
}

/** Drawn again only for another build, another override tried or another instrument. */
export const RateCharts = memo(function RateCharts({ curve, tried, selectedTenor }: RateChartsProps) {
  const [pointed, setPointed] = useState<number | null>(null)
  const tenors = useMemo(() => (curve.built ?? tried?.built)?.rates.map((rates) => rates.tenor) ?? [], [curve, tried])
  const at = pointed ?? selectedTenor
  return (
    <div className="flex max-w-3xl flex-col gap-2">
      <div className="flex flex-wrap items-center gap-4 text-xs text-slate-400">
        {curve.built && <LineKey color={LINE.live} label={tried ? 'Live when tried' : 'Live'} />}
        {tried?.built && <LineKey color={LINE.tried} label="With the override" />}
        <span className="text-slate-500">
          {at === null ? 'point at a chart for its values' : `values at ${formatTenor(at)}`} · short tenors drawn wider
        </span>
      </div>
      {RATE_MEASURES.map((measure) => (
        <RateChart key={measure.key} measure={measure} curve={curve} tried={tried} tenors={tenors} at={at} onPoint={setPointed} />
      ))}
    </div>
  )
})

function LineKey({ color, label }: { color: string; label: string }) {
  return (
    <span className="flex items-center gap-1.5">
      <svg width="16" height="4" aria-hidden="true">
        <line x1="0" y1="2" x2="16" y2="2" stroke={color} strokeWidth="2" />
      </svg>
      {label}
    </span>
  )
}

interface RateChartProps {
  measure: RateMeasure
  curve: LiveCurve
  tried: LiveCurve | null
  /** The tenors the curves are drawn at, in order. */
  tenors: readonly number[]
  /** The tenor whose values are read out. */
  at: number | null
  onPoint: (tenor: number | null) => void
}

function RateChart({ measure, curve, tried, tenors, at, onPoint }: RateChartProps) {
  const longest = tenors.at(-1) ?? 1
  const lines = useMemo(() => {
    const points = (drawn: LiveCurve | null) =>
      (drawn?.built?.rates ?? []).flatMap((rates) => {
        const value = rates[measure.key]
        return value === null ? [] : [{ tenor: rates.tenor, value: value * measure.scale }]
      })
    return { live: points(curve), tried: points(tried) }
  }, [curve, tried, measure])
  const values = [...lines.live, ...lines.tried].map((point) => point.value)
  if (values.length === 0) return null
  const axis = valueAxis(values)
  const x = (tenor: number) => CHART.left + tenorPosition(tenor, longest) * PLOT.width
  const y = (value: number) => CHART.top + ((axis.high - value) / (axis.high - axis.low)) * PLOT.height
  const path = (points: typeof lines.live) => points.map(({ tenor, value }) => `${x(tenor).toFixed(1)},${y(value).toFixed(1)}`).join(' ')
  const read = { live: ratesAt(curve, at)?.[measure.key] ?? null, tried: ratesAt(tried, at)?.[measure.key] ?? null }
  const change = rateChange(curve, tried, at, measure.key)

  const onPointerMove = (event: PointerEvent<SVGSVGElement>) => {
    const box = event.currentTarget.getBoundingClientRect()
    const across = ((event.clientX - box.left) / box.width) * CHART.width
    onPoint(tenorAt((across - CHART.left) / PLOT.width, tenors))
  }
  const onKeyDown = (event: KeyboardEvent<SVGSVGElement>) => {
    const step = event.key === 'ArrowRight' ? 1 : event.key === 'ArrowLeft' ? -1 : 0
    if (step === 0) return
    event.preventDefault()
    const index = at === null ? -1 : tenors.indexOf(tenorAt(tenorPosition(at, longest), tenors) ?? at)
    onPoint(tenors[Math.max(0, Math.min(tenors.length - 1, index + step))] ?? null)
  }

  return (
    <figure className="m-0">
      <figcaption className="flex flex-wrap items-baseline gap-3 text-xs">
        <span className="text-slate-300">
          {measure.label}
          {measure.unit && <span className="text-slate-500"> {measure.unit}</span>}
        </span>
        <span className="flex gap-3 font-mono tabular-nums text-slate-200">
          {read.live !== null && <span>{formatRate(measure, read.live)}</span>}
          {read.tried !== null && <span>→ {formatRate(measure, read.tried)}</span>}
          {change !== null && <span>{formatRateChange(measure, change)}</span>}
        </span>
      </figcaption>
      <svg
        viewBox={`0 0 ${CHART.width} ${CHART.height}`}
        className="block w-full focus:outline-none focus-visible:ring-1 focus-visible:ring-sky-700"
        role="img"
        tabIndex={0}
        aria-label={`${measure.label} by tenor, ${curve.curve_id}`}
        onPointerMove={onPointerMove}
        onPointerLeave={() => onPoint(null)}
        onKeyDown={onKeyDown}
        onBlur={() => onPoint(null)}
      >
        {axis.ticks.map((tick) => (
          <g key={tick}>
            <line x1={CHART.left} x2={CHART.left + PLOT.width} y1={y(tick)} y2={y(tick)} className="stroke-slate-800" />
            <text x={CHART.left - 6} y={y(tick) + 3.5} textAnchor="end" className="fill-slate-400 text-[10px] tabular-nums">
              {tick.toFixed(axis.places)}
            </text>
          </g>
        ))}
        {tenorTicks(longest).map((tenor) => (
          <text key={tenor} x={x(tenor)} y={CHART.height - 5} textAnchor="middle" className="fill-slate-400 text-[10px]">
            {formatTenor(tenor)}
          </text>
        ))}
        {at !== null && (
          <line x1={x(at)} x2={x(at)} y1={CHART.top} y2={CHART.top + PLOT.height} className="stroke-slate-500" />
        )}
        <Line points={path(lines.live)} color={LINE.live} />
        <Line points={path(lines.tried)} color={LINE.tried} />
        {at !== null && read.live !== null && <Marker x={x(at)} y={y(read.live * measure.scale)} color={LINE.live} />}
        {at !== null && read.tried !== null && <Marker x={x(at)} y={y(read.tried * measure.scale)} color={LINE.tried} />}
      </svg>
    </figure>
  )
}

function Line({ points, color }: { points: string; color: string }) {
  return <polyline points={points} fill="none" stroke={color} strokeWidth="2" strokeLinejoin="round" strokeLinecap="round" />
}

function Marker({ x, y, color }: { x: number; y: number; color: string }) {
  return <circle cx={x} cy={y} r="4" fill={color} stroke={SURFACE} strokeWidth="2" />
}
