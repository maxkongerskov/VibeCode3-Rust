// Raw context inspector model (Phase 3): the exact wire messages the engine holds,
// one row each, with a ~chars÷4 estimate and a preview. This is what the model
// actually sees — read from the active suffix after any manual compaction boundary,
// exactly like the context breakdown. Nothing here invents content: absent or
// malformed histories simply have no rows.
import { estimateTokens, type ContextCategoryId } from './context'

export type RawInspectorTab = 'all' | 'system' | 'tools' | 'messages'

export interface InspectorRow {
  /** Position in the active wire history — rendered as `messages[i]`. */
  index: number
  role: string
  kind: ContextCategoryId | 'tool'
  tokens: number
  hasToolCalls: boolean
  /** Short one-line summary of the message (content head or tool-call digest). */
  preview: string
}

interface RawChatMessage {
  role?: unknown
  content?: unknown
  reasoningContent?: unknown
  toolCalls?: unknown
}

function parseHistory(engineHistory: string | null | undefined): RawChatMessage[] {
  if (!engineHistory) return []
  try {
    const parsed = JSON.parse(engineHistory) as unknown
    if (!Array.isArray(parsed)) return []
    return parsed.filter((entry): entry is RawChatMessage => typeof entry === 'object' && entry !== null)
  } catch {
    return []
  }
}

/**
 * The messages the model actually sees. Manual compaction marks the active suffix with a
 * `[Compacted: …]` system boundary — rows start there, renumbered from zero.
 */
function activeHistoryMessages(engineHistory: string | null | undefined): RawChatMessage[] {
  const messages = parseHistory(engineHistory)
  let start = 0
  for (let index = 0; index < messages.length; index += 1) {
    const message = messages[index]!
    if (
      message.role === 'system' &&
      typeof message.content === 'string' &&
      message.content.startsWith('[Compacted:')
    ) {
      start = index
    }
  }
  return start === 0 ? messages : messages.slice(start)
}

const PREVIEW_LENGTH = 96

function head(text: string): string {
  const collapsed = text.replace(/\s+/g, ' ').trim()
  return collapsed.length > PREVIEW_LENGTH ? `${collapsed.slice(0, PREVIEW_LENGTH)}…` : collapsed
}

function previewFor(message: RawChatMessage): string {
  const role = typeof message.role === 'string' ? message.role : ''
  if (role === 'tool') return head(typeof message.content === 'string' ? message.content : '')
  const calls = Array.isArray(message.toolCalls) ? message.toolCalls : []
  if (calls.length > 0) {
    const names: string[] = []
    for (const call of calls) {
      if (typeof call === 'object' && call !== null && typeof (call as { name?: unknown }).name === 'string') {
        names.push((call as { name: string }).name)
      }
    }
    const label = names.length > 0 ? names.join(', ') : 'tool call'
    return `→ ${label}`
  }
  return head(typeof message.content === 'string' ? message.content : '')
}

function tokensFor(message: RawChatMessage): number {
  let total = estimateTokens(typeof message.content === 'string' ? message.content : '')
  if (typeof message.reasoningContent === 'string') total += estimateTokens(message.reasoningContent)
  const calls = Array.isArray(message.toolCalls) ? message.toolCalls : []
  for (const call of calls) {
    if (typeof call !== 'object' || call === null) continue
    const entry = call as { name?: unknown; arguments?: unknown }
    total +=
      estimateTokens(typeof entry.name === 'string' ? entry.name : '') +
      estimateTokens(typeof entry.arguments === 'string' ? entry.arguments : '')
  }
  return total
}

function kindFor(role: string, message: RawChatMessage): InspectorRow['kind'] {
  if (role === 'tool') return 'tool'
  if (role === 'system' || role === 'user' || role === 'assistant') return role
  // Unknown roles stay visible under All rather than disappearing.
  return 'system'
}

/** One row per wire message the model sees, oldest first. */
export function inspectorRows(engineHistory: string | null | undefined): InspectorRow[] {
  return activeHistoryMessages(engineHistory).map((message, index) => {
    const role = typeof message.role === 'string' ? message.role : ''
    return {
      index,
      role,
      kind: kindFor(role, message),
      tokens: tokensFor(message),
      hasToolCalls: Array.isArray(message.toolCalls) && message.toolCalls.length > 0,
      preview: previewFor(message)
    }
  })
}

export function filterInspectorRows(rows: InspectorRow[], tab: RawInspectorTab): InspectorRow[] {
  switch (tab) {
    case 'all':
      return rows
    case 'system':
      return rows.filter((row) => row.kind === 'system')
    case 'tools':
      return rows.filter((row) => row.kind === 'tool' || (row.kind === 'assistant' && row.hasToolCalls))
    case 'messages':
      return rows.filter((row) => row.kind === 'user' || row.kind === 'assistant')
  }
}