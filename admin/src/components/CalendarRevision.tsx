import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useRef, useState } from 'react'
import { type MasterRecord, useSession } from '@convex/api-client'
import { newIdempotencyKey, writeHeaders } from '../lib/admin'
import type { CalendarDraft } from '../lib/calendars'
import { CALENDAR_READS } from '../lib/proposals'
import { Button, ErrorNotice, Field, JsonBlock, JsonEditor, Panel, parseJson } from './ui'

/**
 * Revise one calendar: its whole definition, sent to the calendar route at the version it
 * replaces. The route commits it where the calendar's rule needs no second writer, and
 * otherwise proposes it for another writer to approve.
 */
export function CalendarRevision({ draft, onClose }: { draft: CalendarDraft; onClose: () => void }) {
  const { version } = draft
  const { call } = useSession()
  const client = useQueryClient()
  const [text, setText] = useState(draft.definition)
  // A retry of the same definition reuses its key; a changed definition is a new request.
  const submitted = useRef<{ text: string; key: string } | null>(null)
  const submit = useMutation({
    mutationFn: async () => {
      const parsed = parseJson(text)
      if (parsed.error) throw parsed.error
      if (submitted.current?.text !== text) submitted.current = { text, key: newIdempotencyKey('calendar') }
      const headers = writeHeaders(submitted.current.key, version)
      const reply = await call<MasterRecord>('/api/v1/reference/calendars', { method: 'PUT', raw: text, headers })
      // A write the calendar's rule leaves to a second writer answers 202 with the proposal.
      return { record: reply.data, isProposed: reply.status === 202 }
    },
    onSuccess: () => Promise.all(CALENDAR_READS.map((queryKey) => client.invalidateQueries({ queryKey }))),
  })
  return (
    <Panel
      title={`Revise calendar (replaces version ${version})`}
      actions={
        <Button tone="plain" onClick={onClose}>
          Close
        </Button>
      }
    >
      <div className="flex flex-col gap-3">
        <p className="text-sm text-slate-600">
          The definition replaces the calendar whole. A revision is open-ended and covers every date the version it
          replaces covers; the server checks every field.
        </p>
        <Field label="Calendar definition">
          <JsonEditor value={text} onChange={setText} rows={20} />
        </Field>
        <div>
          <Button onClick={() => submit.mutate()} disabled={submit.isPending}>
            Submit revision
          </Button>
        </div>
        <ErrorNotice error={submit.error} />
        {submit.data && (
          <div className="flex flex-col gap-1">
            <p className="text-sm font-medium text-emerald-800">
              {submit.data.isProposed
                ? 'Proposed: another reference writer approves it on the Calendars or Approvals screen.'
                : 'Committed.'}
            </p>
            <JsonBlock value={submit.data.record} />
          </div>
        )}
      </div>
    </Panel>
  )
}
