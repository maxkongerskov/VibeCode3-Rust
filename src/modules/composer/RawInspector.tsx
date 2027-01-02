// Raw context inspector (Phase 3): every wire message the model actually sees, in a
// Sheet. Rows show position (`messages[i]`), role, ~token estimate and preview; clicking
// a row expands the exact JSON payload with copy. Estimates are always marked ~ — they
// are chars÷4, not server-reported truth.
import { useState } from 'react'
import { Sheet } from '@modules/design-system'
import { formatContextCount, filterInspectorRows, inspectorRows, type RawInspectorTab } from '@modules/instrument'

const TABS: { id: RawInspectorTab; label: string }[] = [
  { id: 'all', label: 'All' },
  { id: 'system', label: 'System' },
  { id: 'tools', label: 'Tools' },
  { id: 'messages', label: 'Messages' }
]

export interface RawInspectorProps {
  open: boolean
  onClose(): void
  /** The session's exact engine ChatMessage history JSON. */
  history: string | null
  /** Test/SSR hook: pre-select a row. */
  initialSelected?: number | null
}

/** The rows/tabs/payload surface alone — portal-free so SSR tests can render it. */
export function RawInspectorContent({ history, initialSelected = null }: Omit<RawInspectorProps, 'open' | 'onClose'>) {
  const [tab, setTab] = useState<RawInspectorTab>('all')
  const [selected, setSelected] = useState<number | null>(initialSelected)
  const [copied, setCopied] = useState(false)

  const allRows = inspectorRows(history)
  const rows = filterInspectorRows(allRows, tab)
  // A selected row only counts while it survives the active tab filter.
  const selectedIndex = selected !== null && rows.some((row) => row.index === selected) ? selected : null
  const payloads = (() => {
    if (!history || selectedIndex === null) return null
    try {
      const parsed = JSON.parse(history) as unknown[]
      return Array.isArray(parsed) ? (parsed[selectedIndex] ?? null) : null
    } catch {
      return null
    }
  })()
  const selectedPayload = selectedIndex !== null ? payloads : null

  const copy = () => {
    if (selectedPayload === null) return
    try {
      void navigator.clipboard?.writeText(JSON.stringify(selectedPayload, null, 2))
      setCopied(true)
      setTimeout(() => setCopied(false), 1600)
    } catch {
      // Clipboard unavailable — the payload is still readable on screen.
    }
  }

  return (
    <div className="vc-rawinspector" data-testid="raw-inspector">
      <div className="vc-rawinspector__tabs" role="tablist" aria-label="Filter wire messages">
        {TABS.map((entry) => (
          <button
            key={entry.id}
            type="button"
            role="tab"
            aria-selected={tab === entry.id}
            className={`vc-rawinspector__tab${tab === entry.id ? ' is-active' : ''}`}
            onClick={() => setTab(entry.id)}
          >
            {entry.label}
          </button>
        ))}
      </div>
      <div className="vc-rawinspector__rows">
        {rows.length === 0 ? (
          <div className="vc-rawinspector__empty">No wire messages on this tab yet.</div>
        ) : (
          rows.map((row) => {
            const isSelected = row.index === selectedIndex
            return (
              <div className="vc-rawinspector__item" key={row.index}>
                <button
                  type="button"
                  className={`vc-rawinspector__row${isSelected ? ' is-selected' : ''}`}
                  data-role={row.role}
                  onClick={() => setSelected(isSelected ? null : row.index)}
                >
                  <span className="vc-rawinspector__pos">messages[{row.index}]</span>
                  <span className="vc-rawinspector__preview">{row.preview || `(${row.role})`}</span>
                  <span className="vc-rawinspector__tokens">~{formatContextCount(row.tokens)}</span>
                </button>
                {isSelected ? (
                  <div className="vc-rawinspector__payload">
                    <pre>{JSON.stringify(selectedPayload ?? {}, null, 2)}</pre>
                    {selectedPayload !== null ? (
                      <button type="button" className="vc-rawinspector__copy" onClick={copy}>
                        {copied ? 'Copied' : 'Copy'}
                      </button>
                    ) : null}
                  </div>
                ) : null}
              </div>
            )
          })
        )}
      </div>
    </div>
  )
}

export function RawInspector({ open, onClose, history, initialSelected }: RawInspectorProps) {
  if (!open) return null
  const allRows = inspectorRows(history)
  return (
    <Sheet
      open={open}
      onClose={onClose}
      width={680}
      title="Raw context"
      subtitle={`~${formatContextCount(allRows.reduce((sum, row) => sum + row.tokens, 0))} tokens · ${allRows.length} messages the model sees`}
    >
      <RawInspectorContent history={history} initialSelected={initialSelected} />
    </Sheet>
  )
}