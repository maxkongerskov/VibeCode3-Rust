// Ported from VibeCode2's engine-bridge test, pure surface only: payload/command
// sanitization, the Seatbelt profile builder and SidecarChannel transport failure
// handling. The EngineHost/EngineSessionPool tests that drive the real Swift sidecar
// binary against a scripted model backend are not portable to this repo (no sidecar
// here); VibeCode2 keeps proving those.
import { describe, expect, it } from 'vitest'
import {
  EngineHost,
  SidecarChannel,
  buildSandboxProfile,
  sanitizeCommand,
  sanitizeStartInput
} from '@modules/engine-bridge'
import { validateLocalBackendURL } from '@modules/protocol'

interface ExitRecord {
  code: number | null
  signal: string | null
  stderr: string
  reason?: string
}

describe('sanitizeStartInput', () => {
  const valid = {
    sessionId: 's-1',
    projectRoot: '/tmp/project',
    backend: { kind: 'custom', baseURL: 'http://127.0.0.1:1234/v1' },
    model: { id: 'qwen3-8b' },
    permission: 'build'
  }

  it('accepts a valid payload, trims strings, and keeps optional fields', () => {
    expect(sanitizeStartInput({ ...valid, sessionId: '  s-1  ', effort: 'high' })).toEqual({
      ...valid,
      effort: 'high'
    })
    expect(
      sanitizeStartInput({
        ...valid,
        backend: { kind: 'ollama' },
        model: {
          id: 'glm-5',
          displayName: 'GLM 5',
          contextLength: 256_000,
          parameterCountB: 32,
          supportsTools: true,
          supportsThinking: true,
          supportsVision: false,
          family: 'glm',
          quantization: 'Q4_K_M',
          compatibility: {
            maxTokensField: 'max_completion_tokens',
            streamUsage: false,
            reasoningField: 'reasoning_content',
            requireReasoning: true,
            requireAssistantAfterTool: true,
            requireFinishReason: true
          }
        }
      })
    ).toEqual({
      sessionId: 's-1',
      projectRoot: '/tmp/project',
      backend: { kind: 'ollama' },
      model: {
        id: 'glm-5',
        displayName: 'GLM 5',
        contextLength: 256_000,
        parameterCountB: 32,
        supportsTools: true,
        supportsThinking: true,
        supportsVision: false,
        family: 'glm',
        quantization: 'Q4_K_M',
        compatibility: {
          maxTokensField: 'max_completion_tokens',
          streamUsage: false,
          reasoningField: 'reasoning_content',
          requireReasoning: true,
          requireAssistantAfterTool: true,
          requireFinishReason: true
        }
      },
      permission: 'build'
    })
  })

  it('keeps a per-session sandbox override and refuses non-boolean values', () => {
    expect(sanitizeStartInput({ ...valid, sandbox: false })).toMatchObject({ sandbox: false })
    expect(sanitizeStartInput({ ...valid, sandbox: true })).toMatchObject({ sandbox: true })
    expect(sanitizeStartInput({ ...valid, sandbox: 'no' })).toBeNull()
  })

  it('rejects malformed payloads', () => {
    expect(sanitizeStartInput(null)).toBeNull()
    expect(sanitizeStartInput([])).toBeNull()
    expect(sanitizeStartInput({ ...valid, sessionId: '' })).toBeNull()
    expect(sanitizeStartInput({ ...valid, sessionId: 'x'.repeat(121) })).toBeNull()
    expect(sanitizeStartInput({ ...valid, projectRoot: 'relative/path' })).toBeNull()
    expect(sanitizeStartInput({ ...valid, backend: { kind: 'cloud' } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, backend: { kind: 'custom', baseURL: '' } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, backend: { kind: 'custom', baseURL: 'x'.repeat(401) } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: '' } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: 'm', contextLength: 0 } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: 'm', contextLength: 1.5 } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: 'm', supportsTools: 'yes' } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: 'm', supportsThinking: 'yes' } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: 'm', supportsVision: 1 } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: 'm', family: '' } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: 'm', quantization: '' } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: 'm', quantization: 'x'.repeat(65) } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: 'm', parameterCountB: 0 } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: 'm', parameterCountB: 1e9 } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: 'm', compatibility: { maxTokensField: 'bogus' } } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: 'm', compatibility: { reasoningField: 'role' } } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: 'm', compatibility: { reasoningField: 'bad-key' } } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: 'm', compatibility: { streamUsage: 'yes' } } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, model: { id: 'm', compatibility: [] } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, permission: 'admin' })).toBeNull()
    expect(sanitizeStartInput({ ...valid, effort: 'turbo' })).toBeNull()
  })

  it('keeps chatKey, history and mainCheckout, and refuses public cloud endpoints', () => {
    expect(
      sanitizeStartInput({
        ...valid,
        chatKey: 'chat-1',
        history: '[{"role":"user","content":"hi"}]',
        mainCheckout: '/tmp/project'
      })
    ).toMatchObject({ chatKey: 'chat-1', history: '[{"role":"user","content":"hi"}]', mainCheckout: '/tmp/project' })
    expect(sanitizeStartInput({ ...valid, backend: { kind: 'custom', baseURL: 'https://api.openai.com/v1' } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, backend: { kind: 'custom', baseURL: 'https://example.com/v1' } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, mainCheckout: 'relative' })).toBeNull()
    expect(sanitizeStartInput({ ...valid, history: 42 })).toBeNull()
    // Local-only policy: loopback, LAN names and private addresses stay usable; cloud hosts refuse.
    expect(validateLocalBackendURL('http://127.0.0.1:11434/v1').ok).toBe(true)
    expect(validateLocalBackendURL('http://studio.local:8888').baseURL).toBe('http://studio.local:8888/v1')
    expect(validateLocalBackendURL('http://192.168.1.20:1234/v1').ok).toBe(true)
    expect(validateLocalBackendURL('https://api.openai.com/v1').ok).toBe(false)
    expect(validateLocalBackendURL('https://openrouter.ai/api/v1').ok).toBe(false)
    expect(validateLocalBackendURL('http://example.com/v1').ok).toBe(false)
  })

  it('refuses a backend key from the renderer: only main may attach one', () => {
    // A key arriving on the IPC payload means someone is trying to smuggle one past the
    // store; the whole start is refused rather than stripping the field and carrying on.
    expect(sanitizeStartInput({ ...valid, backend: { ...valid.backend, apiKey: 'smuggled' } })).toBeNull()
    expect(sanitizeStartInput({ ...valid, backend: { kind: 'unslothStudio', apiKey: 'smuggled' } })).toBeNull()
  })
})

describe('sanitizeCommand', () => {
  it('accepts every engine command shape', () => {
    expect(sanitizeCommand({ type: 'user.message', text: '  hi  ' })).toEqual({ type: 'user.message', text: 'hi' })
    expect(sanitizeCommand({ type: 'user.message', text: 'expanded', displayText: '/review @file:src/a.ts' })).toEqual({
      type: 'user.message',
      text: 'expanded',
      displayText: '/review @file:src/a.ts'
    })
    expect(sanitizeCommand({ type: 'user.message', text: 'expanded', displayText: 42 })).toBeNull()
    expect(
      sanitizeCommand({ type: 'user.message', text: 'look', images: [' /tmp/a.png ', '/tmp/b.png'] })
    ).toEqual({ type: 'user.message', text: 'look', images: ['/tmp/a.png', '/tmp/b.png'] })
    expect(sanitizeCommand({ type: 'user.message', text: 'look', images: ['a', 'b', 'c', 'd', 'e'] })).toBeNull()
    expect(sanitizeCommand({ type: 'user.message', text: 'look', images: [''] })).toBeNull()
    expect(
      sanitizeCommand({
        type: 'user.message',
        text: 'expanded',
        displayText: 'inspect this',
        attachments: [{ kind: 'folder', name: ' Notes ', path: ' /Users/me/Desktop/Notes ' }]
      })
    ).toEqual({
      type: 'user.message',
      text: 'expanded',
      displayText: 'inspect this',
      attachments: [{ kind: 'folder', name: 'Notes', path: '/Users/me/Desktop/Notes' }]
    })
    expect(sanitizeCommand({ type: 'user.message', text: 'look', attachments: 'folder' })).toBeNull()
    expect(sanitizeCommand({ type: 'user.message', text: 'look', attachments: [{ kind: 'folder' }] })).toBeNull()
    expect(sanitizeCommand({ type: 'user.message', text: 'look', attachments: [{ kind: 'archive', name: 'x' }] })).toBeNull()
    expect(sanitizeCommand({ type: 'mode.set', permission: 'plan' })).toEqual({ type: 'mode.set', permission: 'plan' })
    expect(sanitizeCommand({ type: 'mode.set', effort: 'max', permission: 'yolo' })).toEqual({
      type: 'mode.set',
      permission: 'yolo',
      effort: 'max'
    })
    expect(sanitizeCommand({ type: 'model.set', model: { id: 'm', contextLength: 8192 } })).toEqual({
      type: 'model.set',
      model: { id: 'm', contextLength: 8192 }
    })
    expect(sanitizeCommand({ type: 'model.set', backend: { kind: 'lmStudio' } })).toEqual({
      type: 'model.set',
      backend: { kind: 'lmStudio' }
    })
    expect(sanitizeCommand({ type: 'approval.decision', requestId: 'r1', decision: 'always' })).toEqual({
      type: 'approval.decision',
      requestId: 'r1',
      decision: 'always'
    })
    expect(sanitizeCommand({ type: 'question.answer', requestId: 'q1', answer: 'Blue' })).toEqual({
      type: 'question.answer',
      requestId: 'q1',
      answer: 'Blue'
    })
    expect(sanitizeCommand({ type: 'context.compact' })).toEqual({ type: 'context.compact' })
    expect(sanitizeCommand({ type: 'context.compact', focus: '  keep auth  ' })).toEqual({
      type: 'context.compact',
      focus: 'keep auth'
    })
    expect(sanitizeCommand({ type: 'checkpoint.list' })).toEqual({ type: 'checkpoint.list' })
    const resume = { type: 'turn.resume', chatKey: 'chat', turnId: '622e45de-fdf8-465b-bd45-ea30d6b19fc4' }
    expect(sanitizeCommand({ ...resume, text: 'do something else' })).toEqual(resume)
    expect(sanitizeCommand({ ...resume, chatKey: undefined })).toBeNull()
    for (const turnId of [undefined, '', 't-1', `../${resume.turnId}`]) expect(sanitizeCommand({ ...resume, turnId })).toBeNull()
    expect(sanitizeCommand({ type: 'checkpoint.restore' })).toEqual({ type: 'checkpoint.restore' })
    expect(sanitizeCommand({ type: 'checkpoint.restore', turnId: 't-1' })).toEqual({ type: 'checkpoint.restore', turnId: 't-1' })
    expect(sanitizeCommand({ type: 'checkpoint.restore', turnId: '  ' })).toBeNull()
    expect(sanitizeCommand({ type: 'checkpoint.restore', rewind: true })).toEqual({ type: 'checkpoint.restore', rewind: true })
    expect(sanitizeCommand({ type: 'checkpoint.restore', turnId: 't-1', rewind: true })).toEqual({
      type: 'checkpoint.restore',
      turnId: 't-1',
      rewind: true
    })
    expect(sanitizeCommand({ type: 'checkpoint.restore', rewind: 'yes' })).toBeNull()
    expect(sanitizeCommand({ type: 'jobs.list' })).toEqual({ type: 'jobs.list' })
    expect(sanitizeCommand({ type: 'jobs.kill', taskId: 't-1' })).toEqual({ type: 'jobs.kill', taskId: 't-1' })
    expect(sanitizeCommand({ type: 'jobs.kill', taskId: '  ' })).toBeNull()
    expect(sanitizeCommand({ type: 'cancel' })).toEqual({ type: 'cancel' })
    expect(sanitizeCommand({ type: 'close' })).toEqual({ type: 'close' })
  })

  it('rejects malformed commands', () => {
    expect(sanitizeCommand(null)).toBeNull()
    expect(sanitizeCommand({ type: 'shell.exec', command: 'rm -rf /' })).toBeNull()
    expect(sanitizeCommand({ type: 'user.message', text: '   ' })).toBeNull()
    expect(sanitizeCommand({ type: 'user.steer', text: '  focus now  ' })).toEqual({ type: 'user.steer', text: 'focus now' })
    expect(sanitizeCommand({ type: 'user.steer', text: '   ' })).toBeNull()
    expect(sanitizeCommand({ type: 'mode.set' })).toBeNull()
    expect(sanitizeCommand({ type: 'mode.set', permission: 'god' })).toBeNull()
    expect(sanitizeCommand({ type: 'mode.set', effort: 'none' })).toBeNull()
    expect(sanitizeCommand({ type: 'model.set' })).toBeNull()
    expect(sanitizeCommand({ type: 'model.set', model: { id: '' } })).toBeNull()
    expect(sanitizeCommand({ type: 'model.set', backend: { kind: 'not-a-backend' } })).toBeNull()
    expect(sanitizeCommand({ type: 'approval.decision', requestId: 'r1', decision: 'maybe' })).toBeNull()
    expect(sanitizeCommand({ type: 'approval.decision', decision: 'once' })).toBeNull()
    expect(sanitizeCommand({ type: 'question.answer', requestId: 'q1', answer: '' })).toBeNull()
    expect(sanitizeCommand({ type: 'context.compact', focus: '   ' })).toBeNull()
    expect(sanitizeCommand({ type: 'context.compact', focus: 'x'.repeat(4001) })).toBeNull()
  })
})

describe('sandbox profile', () => {
  it('builds a Seatbelt profile that hides untrusted config files and fences the main checkout', () => {
    const profile = buildSandboxProfile({
      workdir: '/tmp/vc2-worktree',
      mainCheckout: '/tmp/vc2-main',
      engineHome: '/tmp/vc2-store/engine',
      storeDir: '/tmp/vc2-store'
    })
    expect(profile).toContain('(deny file-read-data file-read-metadata')
    expect(profile).toContain('\\\\.mcp\\\\.json$')
    expect(profile).toContain('\\\\.claude/settings\\\\.json$')
    expect(profile).toContain('\\\\.agentos/permissions\\\\.json$')
    expect(profile).toContain('(subpath "/tmp/vc2-worktree")')
    expect(profile).toContain('(deny file-write* file-write-create (subpath "/tmp/vc2-main"))')
  })
})

describe('EngineHost without a sidecar binary', () => {
  it('a missing sidecar binary fails with a transport error instead of throwing', async () => {
    const exits: ExitRecord[] = []
    const host = new EngineHost({
      binaryPath: '/nonexistent/vibecode2-headless',
      clientVersion: '0.0.1',
      onEvent: () => undefined,
      onExit: (info) => exits.push(info)
    })
    try {
      const started = await host.start({
        sessionId: 's-bad',
        projectRoot: '/tmp',
        backend: { kind: 'custom', baseURL: 'http://127.0.0.1:1/v1' },
        model: { id: 'm' },
        permission: 'build'
      })
      expect(started.ok).toBe(false)
      expect(started.code).toBe('transport')
    } finally {
      host.dispose()
    }
  })
})

describe('SidecarChannel transport failures', () => {
  it.each(['loss', 'close'])('settles every outstanding request on process %s without waiting for a timeout', async mode => {
    const exits: ExitRecord[] = []
    const channel = new SidecarChannel({
      binaryPath: process.execPath, args: ['-e', 'process.stdin.resume()'],
      clientName: 'tests', clientVersion: '0.0.1', onEvent: () => undefined, onExit: info => exits.push(info)
    })
    channel.start()
    try {
      const first = channel.hello()
      const second = channel.request(id => ({ type: 'cancel', id, sessionId: 's' }))
      if (mode === 'loss') channel.interruptForTest()
      else await channel.close()
      expect(await Promise.all([first, second])).toMatchObject([
        { ok: false, code: 'transport' }, { ok: false, code: 'transport' }
      ])
      expect(exits).toHaveLength(mode === 'loss' ? 1 : 0)
      expect(channel.running).toBe(false)
    } finally {
      channel.kill()
    }
  }, 3000)

  it('hello on a missing binary resolves with a transport error and reports the exit', async () => {
    const exits: ExitRecord[] = []
    const channel = new SidecarChannel({
      binaryPath: '/nonexistent/vibecode2-headless',
      clientName: 'tests',
      clientVersion: '0.0.1',
      onEvent: () => undefined,
      onExit: (info) => exits.push(info)
    })
    channel.start()
    const ready = await channel.hello()
    expect(ready).toMatchObject({ ok: false, code: 'transport' })
    expect(await channel.request((id) => ({ type: 'cancel', id, sessionId: 's' }))).toMatchObject({ ok: false, code: 'transport' })
    await new Promise((resolve) => setTimeout(resolve, 50))
    expect(exits.length).toBeGreaterThan(0)
  })
})
