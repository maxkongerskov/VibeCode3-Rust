// Window dragging for the custom titlebar (port gap found live: with
// `titleBarStyle: Overlay` + `hiddenTitle` the webview owns the whole titlebar
// area and nothing made the window draggable — the ported Electron CSS
// `-webkit-app-region: drag` is a Chromium-only property, dead in WKWebView).
//
// Tauri's own `data-tauri-drag-region` attribute only fires when the mousedown
// target IS the attributed element, so any child text or container kills the
// drag. Electron's model — drag inherits to children unless no-drag — is what
// this shell was designed against, so this module restores it: a left press
// anywhere inside a `[data-drag-region]` subtree that is not on an interactive
// element starts a window drag; double-click zooms (native titlebar behavior).
// The custom attribute name keeps Tauri's injected handler out of the path so
// `startDragging` is invoked exactly once.

import { getCurrentWindow } from '@tauri-apps/api/window'

const INTERACTIVE_SELECTOR =
  'button, a, input, textarea, select, option, label, summary, [role="button"], [role="option"], [role="tab"], [contenteditable="true"], [data-no-drag]'

export type DragAction = 'drag' | 'maximize' | 'none'

/** Pure decision core (unit-tested without a DOM): what a press inside a drag region should do. */
export function dragAction(input: {
  kind: 'press' | 'double-press'
  button: number
  insideRegion: boolean
  onInteractive: boolean
}): DragAction {
  if (input.button !== 0) return 'none'
  if (!input.insideRegion) return 'none'
  if (input.onInteractive) return 'none'
  return input.kind === 'press' ? 'drag' : 'maximize'
}

/** Install the window-level listeners; returns the uninstaller. */
export function installDragRegions(target: Document = document): () => void {
  const appWindow = getCurrentWindow()
  const decide = (event: MouseEvent, kind: 'press' | 'double-press'): DragAction => {
    const node = event.target
    if (!(node instanceof Element)) return 'none'
    return dragAction({
      kind,
      button: event.button,
      insideRegion: node.closest('[data-drag-region]') !== null,
      onInteractive: node.closest(INTERACTIVE_SELECTOR) !== null,
    })
  }
  const onPress = (event: MouseEvent): void => {
    if (decide(event, 'press') !== 'drag') return
    event.preventDefault()
    void appWindow.startDragging()
  }
  const onDoublePress = (event: MouseEvent): void => {
    if (decide(event, 'double-press') !== 'maximize') return
    event.preventDefault()
    void appWindow.toggleMaximize()
  }
  target.addEventListener('mousedown', onPress, true)
  target.addEventListener('dblclick', onDoublePress, true)
  return () => {
    target.removeEventListener('mousedown', onPress, true)
    target.removeEventListener('dblclick', onDoublePress, true)
  }
}
