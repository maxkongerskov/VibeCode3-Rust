// Tauri bridge: installs the same `window.vibe` structural contract the
// Electron preload exposed, but every call goes to the in-process Rust backend
// through one validated Tauri command (`vibe_invoke`). The renderer never
// spawns a process or touches the filesystem directly.

import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import type {
  AttachmentResult,
  BackendKind,
  EngineReport,
  ServerMessage
} from '@modules/protocol'
import type {
  EngineExitInfo,
  McpTaskView,
  RemoteMessageView,
  UpdateProgressView,
  UpdateStatusView,
  UpdaterBridge,
  VibeBridge,
  WorkspaceBridge
} from '../../preload/api'

function call<T>(method: string, args: unknown[] = []): Promise<T> {
  return invoke<T>('vibe_invoke', { method, args })
}

function subscribe<T>(event: string, listener: (payload: T) => void): () => void {
  let disposed = false
  let unlisten: (() => void) | null = null
  void listen<T>(event, (message) => {
    if (!disposed) listener(message.payload)
  }).then((stop) => {
    if (disposed) stop()
    else unlisten = stop
  })
  return () => {
    disposed = true
    unlisten?.()
  }
}

function dataUrlBase64(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader()
    reader.onerror = () => reject(new Error('Could not read the dropped or pasted file.'))
    reader.onload = () => {
      const text = String(reader.result ?? '')
      const comma = text.indexOf(',')
      resolve(comma >= 0 ? text.slice(comma + 1) : '')
    }
    reader.readAsDataURL(file)
  })
}

function createEngine() {
  return {
    chatKeyRouting: true,
    probe: (baseURL: string, kind?: BackendKind) => call('engine:probe', [{ baseURL, kind }]),
    start: (input: unknown) => call('engine:start', [input]),
    setKey: (kind: BackendKind, key: string | null) => call('engine:set-key', [kind, key]),
    keyKinds: () => call('engine:key-kinds'),
    command: (command: unknown) => call('engine:command', [command]),
    onEvent: (listener: (message: ServerMessage, chatKey?: string) => void) =>
      subscribe<{ chatKey?: string; message?: ServerMessage } | ServerMessage>('engine:event', (payload) => {
        if (payload && typeof payload === 'object' && 'chatKey' in payload && 'message' in payload) {
          const wrapped = payload as { chatKey?: string; message?: ServerMessage }
          if (wrapped.message) listener(wrapped.message, wrapped.chatKey)
        } else {
          listener(payload as ServerMessage)
        }
      }),
    onExit: (listener: (info: EngineExitInfo, chatKey?: string) => void) =>
      subscribe<EngineExitInfo & { chatKey?: string }>('engine:exit', (payload) => {
        const { chatKey, ...info } = payload
        listener(info, chatKey)
      })
  }
}

function createWorkspace(): WorkspaceBridge {
  return {
    load: () => call('workspace:load'),
    pickFolder: () => call('workspace:pick-folder'),
    addProject: (root: string) => call('workspace:project:add', [root]),
    updateProject: (id: string, patch: { isolateByDefault?: boolean }) => call('workspace:project:update', [id, patch]),
    removeProject: (id: string) => call('workspace:project:remove', [id]),
    moveSession: (sessionId: string, projectId: string) => call('workspace:session:move', [sessionId, projectId]),
    putSession: (record: unknown, conversation?: unknown) =>
      call('workspace:session:put', [{ record, conversation }]),
    // Tauri IPC is async-only, so putSessionSync is deliberately absent: the
    // renderer's flushSync falls back to the async putSession path, which the
    // workspace controller already reports honestly (saveError on failure).
    // Never fake a synchronous boolean over an async transport.
    deleteSession: (id: string) => call('workspace:session:delete', [id]),
    getConversation: (id: string) => call('workspace:conversation:get', [id]),
    copyConversation: (fromId: string, toId: string) => call('workspace:session:copy', [fromId, toId]),
    exportSession: (id: string, path?: string) => call('workspace:session:export', [id, path ?? null]),
    copySessionText: (id: string) => call('workspace:session:clipboard', [id]),
    setModes: (projectRoot: string, serialized: string) => call('workspace:modes:set', [projectRoot, serialized]),
    putSettings: (settings: unknown) => call('workspace:settings:put', [settings]),
    createWorktree: (projectId: string, sessionId: string) => call('workspace:worktree:create', [projectId, sessionId]),
    reviewWorktree: (sessionId: string) => call('workspace:worktree:review', [sessionId]),
    mergeWorktree: (sessionId: string, message?: string) => call('workspace:worktree:merge', [sessionId, message ?? null]),
    discardWorktree: (sessionId: string) => call('workspace:worktree:discard', [sessionId]),
    revertWorktreeFile: (sessionId: string, path: string) => call('workspace:worktree:revert-file', [sessionId, path]),
    setPermissionRules: (projectRoot: string, rules: unknown) => call('workspace:permissions:set', [projectRoot, rules]),
    recordBlocked: (entry: unknown) => call('workspace:blocked:record', [entry]),
    clearBlocked: () => call('workspace:blocked:clear'),
    setEngineSettings: (projectRoot: string, settings: unknown) => call('workspace:engine:set', [projectRoot, settings]),
    recordBrowse: (entry: unknown) => call('workspace:browse:record', [entry]),
    clearBrowse: (projectRoot: string) => call('workspace:browse:clear', [projectRoot]),
    listCommands: (root: string) => call('workspace:commands', [root]),
    listFiles: (root: string) => call('workspace:files', [root]),
    expandContext: (root: string, ref: string) => call('workspace:context', [root, ref]),
    expandDroppedFolder: (path: string) => call('workspace:folder-context', [path]),
    pickAttachments: (root: string) => call('workspace:pick-attachments', [root]),
    attachFile: async (root: string, file: File): Promise<AttachmentResult> => {
      try {
        if (file.size > 12 * 1024 * 1024) return { error: 'Clipboard file exceeds 12 MB.' }
        const base64 = await dataUrlBase64(file)
        if (!base64) return { error: 'Could not read the dropped or pasted file.' }
        return await call<AttachmentResult>('workspace:dropped-attachment', [root, { name: file.name, base64 }])
      } catch {
        return { error: 'Could not read the dropped or pasted file.' }
      }
    },
    readDoc: (root: string, kind: string) => call('workspace:doc:read', [root, kind]),
    writeDoc: (root: string, kind: string, content: string) => call('workspace:doc:write', [root, kind, content]),
    search: (query: string) => call('workspace:search', [query]),
    listAutomations: () => call('workspace:automations:list'),
    saveAutomations: (automations: unknown) => call('workspace:automations:save', [automations]),
    runAutomationNow: (id: string) => call('workspace:automations:run-now', [id]),
    completeAutomation: (payload: unknown) => call('workspace:automations:complete', [payload]),
    onAutomationDue: (listener: (payload: never) => void) =>
      subscribe('workspace:automation:due', (payload) => listener(payload as never)),
    listAgents: (root: string) => call('workspace:agents:list', [root]),
    writeAgent: (root: string, name: string, content: string) => call('workspace:agent:write', [root, name, content]),
    saveAttachment: (root: string, dataUrl: string, name?: string) =>
      call('workspace:save-attachment', [root, dataUrl, name ?? null]),
    createSkill: (root: string, name: string, description?: string) =>
      call('workspace:skill:create', [root, name, description ?? null]),
    computerUseProbe: () => call('workspace:computer-use:probe'),
    computerUseOpen: () => call('workspace:computer-use:open'),
    fullDiskAccessStatus: () => call('workspace:system:fda-status'),
    fullDiskAccessOpen: () => call('workspace:system:fda-open'),
    relaunchApp: () => call('workspace:app:relaunch'),
    runDiagnostics: (root: string) => call('workspace:diagnostics', [root]),
    probeMcp: (server: unknown) => call('workspace:mcp:probe', [server]),
    mcpOAuthStatus: (id: string, url?: string) => call('mcp:oauth:status', [id, url ?? null]),
    mcpOAuthBegin: (id: string, url?: string) => call('mcp:oauth:begin', [id, url ?? null]),
    startMcpTask: (server: unknown, tool: string, args: Record<string, unknown>) =>
      call('mcp:task:start', [server, tool, args]),
    cancelMcpTask: (id: string) => call('mcp:task:cancel', [id]),
    listMcpTasks: () => call('mcp:task:list'),
    clearMcpTasks: () => call('mcp:task:clear'),
    onMcpTaskUpdate: (listener: (task: McpTaskView) => void) =>
      subscribe<McpTaskView>('mcp:task:update', listener),
    remoteStatus: () => call('remote:status'),
    remoteConfigure: (patch: Record<string, unknown>) => call('remote:configure', [patch]),
    remoteReply: (id: string, text: string, stopReason?: string) =>
      call('remote:reply', [id, text, stopReason ?? null]),
    remoteEvent: (id: string, event: Record<string, unknown>) => call('remote:event', [id, event]),
    remoteControlReply: (requestId: string, result: unknown) =>
      call('remote:control-reply', [requestId, result]),
    onRemoteMessage: (listener: (message: RemoteMessageView) => void) =>
      subscribe<RemoteMessageView>('workspace:remote:message', listener),
    onRemoteCancel: (listener: (id: string) => void) =>
      subscribe<{ id: string }>('workspace:remote:cancel', (payload) => listener(payload.id)),
    onRemoteSelect: (listener: (payload: never) => void) =>
      subscribe('workspace:remote:select', (payload) => listener(payload as never)),
    onRemoteNew: (listener: (payload: never) => void) =>
      subscribe('workspace:remote:new', (payload) => listener(payload as never)),
    onRemoteClose: (listener: (payload: never) => void) =>
      subscribe('workspace:remote:close', (payload) => listener(payload as never)),
    onRemoteDecision: (listener: (payload: never) => void) =>
      subscribe('workspace:remote:decision', (payload) => listener(payload as never)),
    listPlugins: (root: string) => call('workspace:plugins:list', [root])
  }
}

function createUpdater(): UpdaterBridge {
  return {
    // Direct Tauri commands (not `vibe_invoke`): the updater owns its own
    // status shape and must resolve even when the workspace state is gone.
    check: () => invoke<UpdateStatusView>('check_for_updates'),
    // Never resolves on success — the backend relaunches into the new build.
    install: () => invoke<void>('install_update'),
    onProgress: (listener: (progress: UpdateProgressView) => void) =>
      subscribe<UpdateProgressView>('updater:progress', listener)
  }
}

export function createTauriBridge(): VibeBridge {
  return Object.freeze({
    platform: 'darwin',
    engine: createEngine(),
    workspace: createWorkspace(),
    updater: createUpdater(),
    pathForFile: () => ''
  }) as unknown as VibeBridge
}

export function installTauriBridge(): void {
  if (typeof window === 'undefined') return
  const internals = (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__
  if (!internals) return
  if (!window.vibe) {
    window.vibe = createTauriBridge()
  }
}
