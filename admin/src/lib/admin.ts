import type { MasterRecord } from '@convex/api-client'

type Json = Record<string, unknown>

// Pure helpers the admin screens share. Nothing here validates domain data: the
// server's strict decoders are the only validators.

/** A fresh idempotency key; the server accepts up to 128 of `[A-Za-z0-9_.:/-]`. */
export function newIdempotencyKey(purpose: string): string {
  return `admin-${purpose}-${crypto.randomUUID()}`
}

/** A reference record's version from its quoted ETag, as `GET /api/v1/bonds/:id` sends it. */
export function etagVersion(etag: string | null): number | null {
  const match = etag?.match(/^"([1-9][0-9]*)"$/)
  return match?.[1] ? Number(match[1]) : null
}

/** The runtime fields that say which activation the running work accepted. */
export interface RuntimeSelection {
  activation_revision: number | null
  desired_activation_revision: number | null
}

export type RestartState = 'unknown' | 'current' | 'applying' | 'pending_restart'

/**
 * Compare the configuration's active revision with what the runtime accepted. A
 * restart-required activation commits while the runtime runs and applies at the
 * next start, so a mismatch the runtime is not applying is a pending restart.
 */
export function restartState(health: RuntimeSelection, active: number | null): RestartState {
  if (active === null) return 'unknown'
  if (health.activation_revision === active) return 'current'
  if (health.desired_activation_revision === active) return 'applying'
  return 'pending_restart'
}


/** The master kinds `GET /api/v1/reference/masters/:kind` lists; the others have screens of their own. */
export const LISTED_KINDS = [
  'entity',
  'calendar',
  'convention',
  'rate_index',
  'inflation_index',
  'inflation_index_level',
  'identifier',
  'issuer_scope',
  'calculation',
  'futures',
  'basket',
  'cash_universe',
  'pricing_rule',
  'benchmark_set',
  'observable',
  'source_binding',
  'curve_definition',
  'curve_group',
  'market_data_set',
  'market_data_rule',
] as const

export type ListedKind = (typeof LISTED_KINDS)[number]

/** A complete replacement of one master resource at its current version. */
export function masterEditCommand(record: MasterRecord, key: string): Json {
  return {
    idempotency_key: key,
    changes: [],
    master_changes: [{ expected_version: record.version, definition: record.definition }],
  }
}

/** A complete replacement of one bond at its current version. */
export function bondEditCommand(bond: Json, version: number, key: string): Json {
  return { idempotency_key: key, changes: [{ kind: 'update', expected_version: version, bond }] }
}

/** A master resource's own identity field, such as `calendar_id` or `mapping_id`. */
export function masterLabel(record: MasterRecord): string {
  const definition = record.definition.definition
  // A rule's identity is its selector, and a part it leaves out selects every one.
  if (record.definition.kind === 'market_data_rule') {
    const selector = definition.selector as { market_data_key?: string; source?: string }
    return `${selector.market_data_key ?? 'every observable'} · ${selector.source ?? 'every source'}`
  }
  // An inflation index has a level for each month.
  if (record.definition.kind === 'inflation_index_level') {
    const { year, month } = definition.month as { year: number; month: number }
    return `${definition.index_id} · ${year}-${String(month).padStart(2, '0')}`
  }
  // A market data key names an observable; a binding is that key on one source.
  if (typeof definition.market_data_key === 'string') {
    return typeof definition.source === 'string'
      ? `${definition.market_data_key} · ${definition.source}`
      : definition.market_data_key
  }
  const field = Object.keys(definition).find((name) => name.endsWith('_id'))
  return field ? String(definition[field]) : record.definition.kind
}

/** Headers for a write: always a key, and If-Match where the route names the version it replaces. */
export function writeHeaders(key: string, expectedVersion?: number): Record<string, string> {
  const headers: Record<string, string> = { 'Idempotency-Key': key }
  if (expectedVersion !== undefined) headers['If-Match'] = String(expectedVersion)
  return headers
}

/** The uploaded import is refused above this size, as the server does. */
export const MAX_IMPORT_BYTES = 8 * 1024 * 1024

/** A published measure, `{value, unit}`. Decimal strings are shown exactly as sent. */
export function formatMeasure(measure: { value: number | string; unit: string }): string {
  const value =
    typeof measure.value === 'number' ? String(Number(measure.value.toPrecision(8))) : measure.value
  return `${value} ${measure.unit}`
}
