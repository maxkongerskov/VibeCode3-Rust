// Raw context inspector (Phase 3): per-wire-message rows over the exact engine
// ChatMessage history — what the model actually sees, not the UI transcript.
// Unknown/garbage histories yield zero rows; estimates are always marked ~.
import { describe, expect, it } from 'vitest'
import {
  estimateTokens,
  filterInspectorRows,
  inspectorRows
} from '@modules/instrument'

const FULL = JSON.stringify([
  { role: 'system', content: 'You are a coding agent. '.repeat(4) },
  { role: 'user', content: 'x'.repeat(40) },
  {
    role: 'assistant',
    content: '',
    reasoningContent: 'z'.repeat(8),
    toolCalls: [{ id: 'c1', name: 'read_file', arguments: '{"path":"a.ts"}' }]
  },
  { role: 'tool', content: 't'.repeat(12) }
])

describe('raw inspector rows', () => {
  it('numbers every wire message with kind, estimate and preview', () => {
    const rows = inspectorRows(FULL)
    expect(rows.map((row) => row.index)).toEqual([0, 1, 2, 3])
    expect(rows.map((row) => row.kind)).toEqual(['system', 'user', 'assistant', 'tool'])
    // ceil(chars ÷ 4), matching the context breakdown math.
    expect(rows[0]!.tokens).toBe(estimateTokens('You are a coding agent. '.repeat(4)))
    // Assistant row: empty content, reasoning + tool-call name/args all count.
    const assistant = rows[2]!
    expect(assistant.hasToolCalls).toBe(true)
    expect(assistant.tokens).toBe(
      estimateTokens('z'.repeat(8)) +
        estimateTokens('read_file') +
        estimateTokens('{"path":"a.ts"}')
    )
    expect(assistant.preview).toContain('read_file')
    expect(rows[1]!.preview.startsWith('xxx')).toBe(true)
  })

  it('reads only the active suffix after a compaction boundary', () => {
    const compacted = JSON.stringify([
      { role: 'user', content: 'old '.repeat(200) },
      { role: 'assistant', content: 'old answer' },
      { role: 'system', content: '[Compacted: earlier work]' },
      { role: 'user', content: 'fresh question' }
    ])
    const rows = inspectorRows(compacted)
    expect(rows.map((row) => row.index)).toEqual([0, 1])
    expect(rows[0]!.preview).toContain('[Compacted:')
    expect(rows[1]!.preview).toContain('fresh question')
  })

  it('yields zero rows for absent or malformed histories', () => {
    expect(inspectorRows(null)).toEqual([])
    expect(inspectorRows(undefined)).toEqual([])
    expect(inspectorRows('not json')).toEqual([])
    expect(inspectorRows(JSON.stringify({ role: 'user' }))).toEqual([])
  })

  it('filters by tab without losing the wire positions', () => {
    const rows = inspectorRows(FULL)
    expect(filterInspectorRows(rows, 'all')).toHaveLength(4)
    expect(filterInspectorRows(rows, 'system').map((row) => row.kind)).toEqual(['system'])
    // Tools tab: tool results plus assistant turns that carried calls.
    expect(filterInspectorRows(rows, 'tools').map((row) => row.kind)).toEqual(['assistant', 'tool'])
    expect(filterInspectorRows(rows, 'messages').map((row) => row.kind)).toEqual(['user', 'assistant'])
  })
})