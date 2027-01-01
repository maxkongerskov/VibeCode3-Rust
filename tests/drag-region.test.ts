import { describe, expect, it } from 'vitest'
import { dragAction } from '../src/renderer/src/shell/dragRegion'

// Regression for the live bug: the window could not be dragged at all. The
// ported Electron CSS `-webkit-app-region: drag` is Chromium-only and dead in
// Tauri's WKWebView; dragging is now attribute-driven via dragRegion.ts. The
// decision core is pure so these tests run in the node environment.

describe('drag region decision core', () => {
  it('a plain left press inside a region starts a drag', () => {
    expect(dragAction({ kind: 'press', button: 0, insideRegion: true, onInteractive: false })).toBe('drag')
  })

  it('presses on interactive children never drag (buttons stay clickable)', () => {
    expect(dragAction({ kind: 'press', button: 0, insideRegion: true, onInteractive: true })).toBe('none')
  })

  it('presses outside every region do nothing', () => {
    expect(dragAction({ kind: 'press', button: 0, insideRegion: false, onInteractive: false })).toBe('none')
  })

  it('non-primary buttons do not drag', () => {
    expect(dragAction({ kind: 'press', button: 2, insideRegion: true, onInteractive: false })).toBe('none')
    expect(dragAction({ kind: 'press', button: 1, insideRegion: true, onInteractive: false })).toBe('none')
  })

  it('a double press inside a region zooms, matching the native titlebar', () => {
    expect(dragAction({ kind: 'double-press', button: 0, insideRegion: true, onInteractive: false })).toBe('maximize')
    expect(dragAction({ kind: 'double-press', button: 0, insideRegion: true, onInteractive: true })).toBe('none')
  })
})
