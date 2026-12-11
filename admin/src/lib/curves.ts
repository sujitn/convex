/** One node of a direct curve recipe: its pillar and its quote. */
export interface CurveNode {
  pillar: unknown
  quote: { unit: string; value: number }
}

/** A curve record's nodes where its recipe is direct; a calibrated recipe lists none. */
export function curveNodes(record: { recipe?: unknown } | undefined): CurveNode[] {
  const recipe = record?.recipe as { source?: { Nodes?: CurveNode[] } } | undefined
  return recipe?.source?.Nodes ?? []
}

/** A pillar as an operator reads it, such as `Tenor 5`. */
export function pillarLabel(pillar: unknown): string {
  if (typeof pillar !== 'object' || pillar === null) return String(pillar)
  return Object.entries(pillar)
    .map(([kind, at]) => `${kind} ${typeof at === 'object' ? JSON.stringify(at) : String(at)}`)
    .join(' ')
}
