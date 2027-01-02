import { describe, expect, it } from 'vitest'
import {
  applyEvent,
  buildChatView,
  emptyTranscript,
  isNearBottom,
  pinToBottom,
  summarizeToolRun
} from '@modules/transcript'

function toolStarted(state: ReturnType<typeof emptyTranscript>, id: string, name: string, label = name) {
  return applyEvent(state, { type: 'tool.started', id, name, label }, 1)
}

describe('chat render model', () => {
  it('hides settled-turn thinking and tool runs in Standard; the live turn keeps them', () => {
    let state = emptyTranscript()
    state = applyEvent(state, { type: 'turn.started', turnId: 't1' }, 0)
    state = toolStarted(state, 'c1', 'read_file', 'Read notes.txt')
    state = applyEvent(state, {
      type: 'tool.result',
      invocation: { id: 'c1', name: 'read_file', arguments: JSON.stringify({ path: 'notes.txt' }) },
      result: { content: 'old', isError: false, mutatedPaths: [] }
    }, 2)
    state = applyEvent(state, { type: 'thinking.delta', text: 'Now edit.' }, 3)
    state = applyEvent(state, { type: 'turn.finished', reason: 'stop' }, 4)
    // Turn settled and nothing else is running: Claude-clean — the machinery vanishes.
    const settled = buildChatView(state, { verbose: 'standard', focus: false })
    expect(settled.turns[0]!.items).toEqual([])

    // Same stream while the turn is still live: the work card stays visible.
    let live = emptyTranscript()
    live = applyEvent(live, { type: 'turn.started', turnId: 't1' }, 0)
    live = toolStarted(live, 'c1', 'read_file', 'Read notes.txt')
    live = applyEvent(live, { type: 'thinking.delta', text: 'Now edit.' }, 3)
    const liveView = buildChatView(live, { verbose: 'standard', focus: false })
    expect(liveView.turns[0]!.items.some((item) => item.kind === 'work')).toBe(true)
    expect(liveView.turns[0]!.items.some((item) => item.kind === 'block' && item.block.kind === 'thinking')).toBe(true)

    // Verbose always keeps the full trail, settled or not.
    const verbose = buildChatView(state, { verbose: 'verbose', focus: false })
    expect(verbose.turns[0]!.items.some((item) => item.kind === 'tool-run' || (item.kind === 'block' && item.block.kind === 'thinking'))).toBe(true)
  })

  it('folds the live turn into ONE work card (thinking + tools), Claude-style', () => {
    let state = emptyTranscript()
    state = applyEvent(state, { type: 'turn.started', turnId: 't1' }, 0)
    state = toolStarted(state, 'c1', 'read_file', 'Read notes.txt')
    state = applyEvent(state, {
      type: 'tool.result',
      invocation: { id: 'c1', name: 'read_file', arguments: JSON.stringify({ path: 'notes.txt' }) },
      result: { content: 'old', isError: false, mutatedPaths: [] }
    }, 2)
    state = applyEvent(state, { type: 'thinking.delta', text: 'Now edit.' }, 3)
    state = toolStarted(state, 'c2', 'edit_file', 'Edit notes.txt')
    const live = buildChatView(state, { verbose: 'standard', focus: false })
    expect(live.turns[0]!.items.map((item) => item.kind)).toEqual(['work'])
    const work = live.turns[0]!.items[0]!
    expect(work.kind).toBe('work')
    if (work.kind === 'work') {
      // Wire order preserved inside the card; both tools and the thought are members.
      expect(work.tools.map((tool) => tool.callId)).toEqual(['c1', 'c2'])
      expect(work.members.map((member) => member.kind)).toEqual(['tool', 'thinking', 'tool'])
    }
  })

  it('builds turns with stable tool runs (across hidden thinking), file cards before footers', () => {
    let state = emptyTranscript()
    state = applyEvent(state, { type: 'turn.started', turnId: 't1' }, 0)
    state = applyEvent(state, { type: 'message.user', id: 'u1', content: 'Edit notes', timestamp: '2026-12-30T10:00:00Z' }, 1)
    state = toolStarted(state, 'c1', 'read_file', 'Read notes.txt')
    state = applyEvent(state, {
      type: 'tool.result',
      invocation: { id: 'c1', name: 'read_file', arguments: JSON.stringify({ path: 'notes.txt' }) },
      result: { content: 'old', isError: false, mutatedPaths: [] }
    }, 2)
    state = applyEvent(state, { type: 'thinking.delta', text: 'Now edit.' }, 3)
    state = toolStarted(state, 'c2', 'edit_file', 'Edit notes.txt')
    state = applyEvent(state, {
      type: 'tool.result',
      invocation: { id: 'c2', name: 'edit_file', arguments: JSON.stringify({ path: 'notes.txt', edits: '<<<<<<< SEARCH\nold\n=======\nnew\n>>>>>>> REPLACE' }) },
      result: { content: 'edited', isError: false, mutatedPaths: ['notes.txt'] }
    }, 4)
    state = applyEvent(state, { type: 'message.assistant', id: 'a1', content: 'Updated.', toolCalls: [], timestamp: '2026-12-30T10:00:02Z' }, 5)

    // While the turn is live, Standard groups the work run (thinking folded in).
    const view = buildChatView(state, { verbose: 'standard', focus: false })
    expect(view.verbosity).toBe('standard')
    expect(view.turns).toHaveLength(1)
    const turn = view.turns[0]!
    expect(turn.items.map((item) => item.kind)).toEqual(['block', 'work', 'block'])
    const run = turn.items[1]!
    expect(run.kind).toBe('work')
    if (run.kind === 'work') {
      expect(run.tools.map((tool) => tool.callId)).toEqual(['c1', 'c2'])
      expect(run.members.some((member) => member.kind === 'thinking')).toBe(true)
    }

    // Settled: the machinery vanishes in Standard; artifacts and metadata remain.
    state = applyEvent(state, { type: 'turn.finished', reason: 'stop' }, 6)
    const settled = buildChatView(state, { verbose: 'standard', focus: false })
    expect(settled.turns).toHaveLength(1)
    const settledTurn = settled.turns[0]!
    expect(settledTurn.items.map((item) => item.kind)).toEqual(['block', 'block'])
    expect(settledTurn.fileChanges).toHaveLength(1)
    expect(settledTurn.fileChanges[0]).toMatchObject({ path: 'notes.txt', additions: 1, deletions: 1 })
    expect(settledTurn.footers).toHaveLength(1)
    expect(settledTurn.copyText).toBe('Updated.')
    expect(settledTurn.answerTimestamp).toBe('2026-12-30T10:00:02Z')
  })

  it('folds separate tool runs in one turn into one work summary even across a build notice', () => {
    let state = emptyTranscript()
    state = applyEvent(state, { type: 'turn.started', turnId: 't1' }, 0)
    state = toolStarted(state, 'w1', 'write_file', 'Write notes.txt')
    state = applyEvent(state, {
      type: 'tool.result',
      invocation: { id: 'w1', name: 'write_file', arguments: JSON.stringify({ path: 'notes.txt', content: 'a\n' }) },
      result: { content: 'ok', isError: false, mutatedPaths: ['notes.txt'] }
    }, 1)
    state = applyEvent(state, { type: 'build.skipped', reason: 'No build manifest' }, 2)
    state = toolStarted(state, 'r1', 'read_file', 'Read notes.txt')
    state = applyEvent(state, {
      type: 'tool.result',
      invocation: { id: 'r1', name: 'read_file', arguments: JSON.stringify({ path: 'notes.txt' }) },
      result: { content: 'a', isError: false, mutatedPaths: [] }
    }, 3)
    const view = buildChatView(state, { verbose: 'standard', focus: false })
    const runs = view.turns[0]!.items.filter((item) => item.kind === 'work')
    expect(runs).toHaveLength(1)
    if (runs[0]?.kind === 'work') {
      expect(summarizeToolRun([runs[0].tools[0]!, runs[0].tools[1]!]).text).toBe('Created notes.txt, read notes.txt')
    }
    // Skipped build guards are developer detail; hidden in Standard/Quiet, visible in Verbose.
    expect(view.turns[0]!.items.some((item) => item.kind === 'block' && item.block.kind === 'build-guard')).toBe(false)
    const verbose = buildChatView(state, { verbose: 'verbose', focus: false })
    expect(verbose.turns[0]!.items.some((item) => item.kind === 'block' && item.block.kind === 'build-guard')).toBe(true)
  })

  it('quiet mode keeps tool receipts as blocks and hides file cards/footers cancelled', () => {
    let state = emptyTranscript()
    state = applyEvent(state, { type: 'turn.started', turnId: 't1' }, 0)
    state = toolStarted(state, 'c1', 'write_file', 'Write notes.txt')
    state = applyEvent(state, {
      type: 'tool.result',
      invocation: { id: 'c1', name: 'write_file', arguments: JSON.stringify({ path: 'notes.txt', content: 'a\nb' }) },
      result: { content: 'ok', isError: false, mutatedPaths: ['notes.txt'] }
    }, 1)
    const quiet = buildChatView(state, { verbose: 'quiet', focus: false })
    expect(quiet.turns[0]!.fileChanges).toEqual([])
    expect(quiet.turns[0]!.items[0]).toMatchObject({ kind: 'block' })
    const standard = buildChatView(state, { verbose: 'standard', focus: false })
    expect(standard.turns[0]!.fileChanges).toHaveLength(1)
    expect(summarizeToolRun(
      standard.turns[0]!.items[0]!.kind === 'tool-run' || standard.turns[0]!.items[0]!.kind === 'work'
        ? [standard.turns[0]!.items[0]!.tools[0]!]
        : []
    )).toMatchObject({
      text: 'Created notes.txt',
      additions: 2,
      deletions: 0
    })
  })
})

describe('scroll follow policy', () => {
  it('detects near-bottom and pins the scroller', () => {
    expect(isNearBottom({ scrollHeight: 1000, scrollTop: 700, clientHeight: 300 })).toBe(true)
    expect(isNearBottom({ scrollHeight: 1000, scrollTop: 500, clientHeight: 300 })).toBe(false)
    const scroller = { scrollHeight: 1000, scrollTop: 0 }
    pinToBottom(scroller)
    expect(scroller.scrollTop).toBe(1000)
  })
})
