import { useServerNow } from '../lib/clock'
import { formatAge } from '../lib/format'

/** How long ago `of` was on the server's clock; it alone is drawn again each second. */
export function Age({ of }: { of: string }) {
  return <>{formatAge(of, useServerNow())}</>
}
