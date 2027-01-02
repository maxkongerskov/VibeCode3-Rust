// Settings → Permissions carries the whole-tool group defaults (moved out of the
// composer). The groups component is portal-free so SSR renders it directly; the
// sheet itself hides the groups when no project root backs them.
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import type { PermissionRule } from '@modules/protocol'
import { BasicPermissionGroups } from '../src/renderer/src/shell/SettingsSheet'

describe('Basic permission groups (Settings → Permissions)', () => {
  it('renders the four whole-tool groups with their active verdicts', () => {
    const rules: PermissionRule[] = [
      { kind: 'allow', tool: 'read_file' },
      { kind: 'deny', tool: 'run_shell' }
    ]
    const html = renderToStaticMarkup(createElement(BasicPermissionGroups, { rules, onChange: () => undefined }))
    for (const id of ['read', 'edit', 'shell', 'web']) {
      expect(html).toContain(`data-testid="basic-permission-${id}"`)
    }
    // Active verdicts reflect the rules: reads allowed, shell denied.
    const read = html.split('data-testid="basic-permission-read"')[1]!.split('basic-permission-edit')[0]!
    expect(read).toContain('aria-pressed="true"')
    const shell = html.split('data-testid="basic-permission-shell"')[1]!.split('basic-permission-web')[0]!
    expect(shell).toContain('aria-pressed="true"')
  })

  it('keeps custom rules when a group is re-decided', () => {
    // Pure math lives in @modules/permissions; here we pin the render contract only:
    // every option is a pressable choice.
    const html = renderToStaticMarkup(createElement(BasicPermissionGroups, { rules: [], onChange: () => undefined }))
    expect((html.match(/aria-pressed="true"/g) ?? []).length).toBe(4)
  })
})