// Whole-tool permission groups — the former composer popover, now a Settings
// decision. Each group covers real engine tools; picking Allow/Ask/Deny writes
// one whole-tool rule per tool in the project's permissions.json (AgentCore
// grammar; the engine enforces, this desk only writes).
import type { PermissionRule, PermissionRuleKind } from './types'

export interface BasicPermissionGroup {
  id: string
  label: string
  tools: string[]
}

export const BASIC_PERMISSION_GROUPS: BasicPermissionGroup[] = [
  {
    id: 'read',
    label: 'Read files',
    tools: ['read_file', 'list_directory', 'glob_files', 'grep_code', 'code_search']
  },
  {
    id: 'edit',
    label: 'Write files',
    tools: ['write_file', 'edit_file', 'apply_patch', 'delete_file', 'move_file']
  },
  { id: 'shell', label: 'Run shell', tools: ['run_shell'] },
  { id: 'web', label: 'Web & browser', tools: ['fetch_url', 'web_search', 'browser_navigate'] }
]

export const BASIC_PERMISSION_OPTIONS: { id: PermissionRuleKind; label: string }[] = [
  { id: 'allow', label: 'Allow' },
  { id: 'ask', label: 'Ask' },
  { id: 'deny', label: 'Deny' }
]

function isWholeToolRule(rule: PermissionRule): boolean {
  return (
    rule.commandContains === undefined &&
    rule.ruleContent === undefined &&
    rule.commandPrefix === undefined &&
    rule.host === undefined &&
    rule.domain === undefined
  )
}

/** The group's current default verdict from whole-tool rules (ask when unset). */
export function basicGroupState(rules: PermissionRule[], group: BasicPermissionGroup): PermissionRuleKind {
  const whole = rules.filter((rule) => rule.tool !== undefined && group.tools.includes(rule.tool) && isWholeToolRule(rule))
  if (whole.some((rule) => rule.kind === 'deny')) return 'deny'
  if (whole.some((rule) => rule.kind === 'ask')) return 'ask'
  if (whole.some((rule) => rule.kind === 'allow')) return 'allow'
  return 'ask'
}

/** Replace the group's whole-tool rules with one rule per tool at `kind`. */
export function setBasicGroup(rules: PermissionRule[], group: BasicPermissionGroup, kind: PermissionRuleKind): PermissionRule[] {
  const kept = rules.filter(
    (rule) => !(rule.tool !== undefined && group.tools.includes(rule.tool) && isWholeToolRule(rule))
  )
  return [...kept, ...group.tools.map((tool) => ({ kind, tool }))]
}
/**
 * Seeded defaults for a fresh project: everything the sandbox + path-confinement
 * already guards runs free; shell — the one axis that reaches outside — asks once.
 * Users flip groups in Settings; this only fills a project with no rules at all.
 */
export function seedBasicRules(): PermissionRule[] {
  const byGroup = new Map<string, PermissionRuleKind>([
    ['read', 'allow'],
    ['edit', 'allow'],
    ['shell', 'ask'],
    ['web', 'allow']
  ])
  return BASIC_PERMISSION_GROUPS.flatMap((group) =>
    group.tools.map((tool) => ({ kind: byGroup.get(group.id) ?? 'ask', tool }))
  )
}