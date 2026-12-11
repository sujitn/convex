import { exactNumberText } from '@convex/api-client'

type Json = Record<string, unknown>

/** One difference between two versions of a definition. */
export interface DefinitionChange {
  /** Fields and indices from the definition's root, such as `holidays` or `nodes[2].label`. */
  path: string
  change: 'added' | 'removed' | 'changed'
  before?: unknown
  after?: unknown
}

/**
 * The differences between two definitions read with `readExact`. A number compares by its
 * written text, so `1.0` against `1` is a change. An array of texts, such as a calendar's
 * holidays, diffs as members added and removed, not by index; one whose shared members change
 * order, such as a fallback's sources in preference order, is changed whole.
 */
export function definitionChanges(before: unknown, after: unknown, path = ''): DefinitionChange[] {
  const [beforeNumber, afterNumber] = [exactNumberText(before), exactNumberText(after)]
  if (beforeNumber !== undefined || afterNumber !== undefined) {
    return beforeNumber === afterNumber ? [] : [{ path, change: 'changed', before, after }]
  }
  if (Array.isArray(before) && Array.isArray(after)) {
    return isTexts(before) && isTexts(after) ? memberChanges(before, after, path) : elementChanges(before, after, path)
  }
  if (isObject(before) && isObject(after)) {
    const names = [...new Set([...Object.keys(before), ...Object.keys(after)])].sort()
    return names.flatMap((name): DefinitionChange[] => {
      const at = path ? `${path}.${name}` : name
      if (!Object.hasOwn(after, name)) return [{ path: at, change: 'removed', before: before[name] }]
      if (!Object.hasOwn(before, name)) return [{ path: at, change: 'added', after: after[name] }]
      return definitionChanges(before[name], after[name], at)
    })
  }
  return before === after ? [] : [{ path, change: 'changed', before, after }]
}

function elementChanges(before: unknown[], after: unknown[], path: string): DefinitionChange[] {
  const changes: DefinitionChange[] = []
  for (let index = 0; index < Math.max(before.length, after.length); index += 1) {
    const at = `${path}[${index}]`
    if (index >= after.length) changes.push({ path: at, change: 'removed', before: before[index] })
    else if (index >= before.length) changes.push({ path: at, change: 'added', after: after[index] })
    else changes.push(...definitionChanges(before[index], after[index], at))
  }
  return changes
}

function memberChanges(before: string[], after: string[], path: string): DefinitionChange[] {
  const [had, has] = [new Set(before), new Set(after)]
  // The members both hold, in another order or repeated another number of times.
  const shared = (values: string[], other: Set<string>) => JSON.stringify(values.filter((member) => other.has(member)))
  if (shared(before, has) !== shared(after, had)) return [{ path, change: 'changed', before, after }]
  return [
    ...before.filter((member) => !has.has(member)).map((member) => ({ path, change: 'removed' as const, before: member })),
    ...after.filter((member) => !had.has(member)).map((member) => ({ path, change: 'added' as const, after: member })),
  ]
}

function isTexts(values: unknown[]): values is string[] {
  return values.every((value) => typeof value === 'string')
}

function isObject(value: unknown): value is Json {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}
