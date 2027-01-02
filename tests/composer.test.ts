// Phase 5: the Composer surface rendered without a browser — mode chips in their real
// states (Think hidden for unknown models), model menu capability summaries, the
// connection test readout, the queue bar, and busy → Stop.
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import {
  Composer,
  composerModelDescription,
  contextLabel,
  modelDescription,
  type ComposerModel,
  type ComposerProps
} from '@modules/composer'
import { basicGroupState, setBasicGroup } from '@modules/permissions'
import { DEFAULT_MODES, detectThinking, type ModesState } from '@modules/modes'

const html = (props: Partial<ComposerProps> = {}): string =>
  renderToStaticMarkup(
    createElement(Composer, {
      value: '',
      onChange: () => undefined,
      onSubmit: () => undefined,
      busy: false,
      modes: DEFAULT_MODES,
      onModesChange: () => undefined,
      capability: detectThinking('qwen3-8b'),
      models: [],
      activeModelId: null,
      ...props
    })
  )

describe('contextLabel / modelDescription', () => {
  it('never invents a window', () => {
    expect(contextLabel(8192)).toBe('8K context')
    expect(contextLabel(131_072)).toBe('128K context')
    expect(contextLabel(1_048_576)).toBe('1M context')
    expect(contextLabel(3000)).toBe('3000 context')
    expect(contextLabel(undefined)).toBe('Context unknown')
    expect(contextLabel(0)).toBe('Context unknown')
  })

  it('summarises context + thinking for the model menu', () => {
    const qwen: ComposerModel = { id: 'qwen3-8b', contextLength: 32_768, thinking: detectThinking('qwen3-8b') }
    expect(modelDescription(qwen)).toBe('32K context · Thinking')
    expect(modelDescription({ id: 'mock-model', thinking: null })).toBe('Context unknown · No thinking')
    expect(
      composerModelDescription({
        ...qwen,
        provider: { kind: 'lmStudio', label: 'LM Studio', baseURL: 'http://127.0.0.1:1234/v1' },
        loaded: true
      })
    ).toBe('LM Studio · Loaded · 32K context · Thinking')
  })

  it('shows a folder attachment tile with its name, parent location and own kind', () => {
    const markup = html({
      attachments: [{ path: '/Users/me/Desktop/Notes', name: 'Notes', kind: 'folder' }],
      onRemoveAttachment: () => undefined
    })
    expect(markup).toContain('data-kind="folder"')
    expect(markup).toContain('vc-attachment--folder')
    expect(markup).toContain('Notes')
    expect(markup).toContain('vc-attachment__location')
    expect(markup).toContain('>Desktop<')
    expect(markup).toContain('aria-label="Remove Notes"')
  })

  it('gives each attachment type its own glyph: folder, image, pdf and plain file', () => {
    const markup = html({
      attachments: [
        { path: '/tmp/Notes', name: 'Notes', kind: 'folder' },
        { path: '/tmp/photo.png', name: 'photo.png', kind: 'image' },
        { path: '/tmp/report.pdf', name: 'report.pdf', kind: 'file' },
        { path: '/tmp/main.ts', name: 'main.ts', kind: 'file' }
      ]
    })
    // Distinct glyph classes, not a paperclip for everything.
    expect(markup).toContain('vc-atticon--folder')
    expect(markup).toContain('vc-atticon--image')
    expect(markup).toContain('vc-atticon--pdf')
    expect(markup).toContain('vc-atticon--file')
  })
})

describe('Composer chips', () => {
  it('keeps the composer clean: no Behavior menu, no rules surface — Settings owns those', () => {
    const markup = html()
    expect(markup).not.toContain('data-testid="composer-behavior"')
    expect(markup).not.toContain('aria-label="Agent behavior"')
    // Tools, rules and agent behavior live in Settings, never on the composer.
    expect(markup).not.toContain('>Guardrails<')
    expect(markup).not.toContain('aria-label="Rules"')
    expect(markup).not.toContain('data-testid="composer-more"')
  })

  it('no longer renders Think or Focus chips — Settings owns them', () => {
    const thinking = html()
    expect(thinking).not.toContain('aria-label="Think"')
    expect(thinking).not.toContain('aria-label="Focus"')
  })

  it('shows the permission-mode value for the current modes', () => {
    const modes: ModesState = { think: 'high', verbose: 'quiet', focus: true, permission: 'plan' }
    const markup = html({ modes })
    expect(markup).not.toContain('aria-label="Verbose"')
    expect(markup).toContain('vc-mode-pill--plan')
  })

  it('shows a Build/Plan mode pill — Bypass only when set in Settings', () => {
    expect(html()).toContain('data-testid="mode-toggle"')
    expect(html().replace(/<[^>]+>/g, '')).toContain('Build')
    const planning = html({ modes: { ...DEFAULT_MODES, permission: 'plan' } })
    expect(planning).toContain('vc-mode-pill--plan')
    expect(planning.replace(/<[^>]+>/g, '')).toContain('Plan')
    const bypassed = html({ modes: { ...DEFAULT_MODES, permission: 'full' } })
    expect(bypassed).toContain('vc-mode-pill--bypass')
    expect(bypassed.replace(/<[^>]+>/g, '')).toContain('Bypass')
    // No permission popover anywhere on the card.
    expect(html()).not.toContain('data-testid="permission-menu"')
  })

  it('does not render the Model chip when the stage hides it', () => {
    expect(html()).toContain('aria-label="Model"')
    expect(html({ showModel: false })).not.toContain('aria-label="Model"')
  })
})

describe('basic permission groups', () => {
  const shell = { id: 'shell', label: 'Run shell', tools: ['run_shell'] }

  it('sets and reads whole-tool permission groups while preserving custom rules', () => {
    const custom = { kind: 'allow' as const, tool: 'run_shell', ruleContent: 'git status' }
    const allowed = setBasicGroup([custom], shell, 'allow')
    expect(allowed).toEqual([custom, { kind: 'allow', tool: 'run_shell' }])
    expect(basicGroupState(allowed, shell)).toBe('allow')

    const denied = setBasicGroup(allowed, shell, 'deny')
    expect(denied).toEqual([custom, { kind: 'deny', tool: 'run_shell' }])
    expect(basicGroupState(denied, shell)).toBe('deny')

    const asked = setBasicGroup(denied, shell, 'ask')
    expect(asked).toEqual([custom, { kind: 'ask', tool: 'run_shell' }])
    expect(basicGroupState(asked, shell)).toBe('ask')
  })
})



describe('Composer actions and readouts', () => {
  it('turns the send button into a stop square while busy', () => {
    const idle = html({ value: 'hello' })
    expect(idle).toContain('data-testid="composer-send"')
    expect(idle).toContain('data-busy="false"')
    expect(idle).not.toContain('data-testid="composer-stop"')

    const busy = html({ busy: true, value: 'follow up', onStop: () => undefined })
    expect(busy).not.toContain('data-testid="composer-send"')
    expect(busy).toContain('data-testid="composer-stop"')
    expect(busy).toContain('aria-label="Stop"')
    expect(busy).toContain('vc-composer__send--stop')
    expect(busy).toContain('data-busy="true"')
  })

  it('keeps Steer actions out of the input card', () => {
    const markup = html({ busy: true, value: 'change course', onStop: () => undefined })
    expect(markup).not.toContain('data-testid="composer-steer"')
    expect(markup).not.toContain('data-testid="steer-bar"')
    expect(markup).not.toContain('data-testid="queue-bar"')
    const empty = html({ busy: true, value: '   ', onStop: () => undefined })
    expect(empty).not.toContain('data-testid="composer-send"')
    expect(empty).toContain('data-testid="composer-stop"')
  })

  it('shows the connection readout in each state with a test button', () => {
    const probing = html({ connection: { state: 'probing' }, onTestConnection: () => undefined })
    expect(probing).toContain('data-testid="connection-status"')
    expect(probing).toContain('data-state="probing"')
    expect(probing).toContain('Connecting…')
    expect(probing).toContain('data-testid="connection-test"')
    expect(probing).toContain('disabled=""') // cannot test while probing

    const models: ComposerModel[] = [
      { id: 'qwen3-8b', contextLength: 32_768, thinking: detectThinking('qwen3-8b') },
      { id: 'mock-model', thinking: null }
    ]
    const ok = html({
      connection: { state: 'ok', latencyMs: 14 },
      onTestConnection: () => undefined,
      models,
      activeModelId: 'qwen3-8b'
    })
    expect(ok).toContain('data-state="ok"')
    expect(ok).toContain('Connected · 2 models · 14 ms')
    expect(ok).toContain('qwen3-8b')

    const error = html({ connection: { state: 'error', error: 'ECONNREFUSED' } })
    expect(error).toContain('data-state="error"')
    expect(error).toContain('Unreachable · ECONNREFUSED')
  })

  it('hides the connection readout when the model chip is hidden', () => {
    expect(html({ showModel: false, connection: { state: 'ok' } })).not.toContain('data-testid="connection-status"')
  })
})
