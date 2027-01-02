// Context sidebar — the OpenCode-style right dock. Everything about "how full is
// my window and what's in it": the ring, used/limit, per-category rows anchored to
// server totals, and an index of the conversation's turns. Review/Checkpoints live
// in its header so the desk bar stays icon-only.
import { Fragment } from 'react'
import { Icon } from '@modules/design-system'
import { formatContextCount, type ContextView } from '@modules/instrument'

export interface SidebarTurn {
  id: string
  /** First user message preview, trimmed. */
  label: string
}

export interface ContextSidebarProps {
  open: boolean
  view: ContextView
  turns: SidebarTurn[]
  onJumpToTurn(turnId: string): void
  /** Optional header actions (worktree chats). */
  onReview?(): void
  onCheckpoints?(): void
}

export function ContextSidebar({ open, view, turns, onJumpToTurn, onReview, onCheckpoints }: ContextSidebarProps) {
  if (!open) return null
  const percent = view.percent === null ? '—' : `${view.percent}%`
  return (
    <aside className="vc-context-sidebar" data-testid="context-sidebar" aria-label="Context overview">
      <div className="vc-context-sidebar__head">
        <span className="vc-context-sidebar__title">Context</span>
        {onReview ? (
          <button type="button" className="vc-context-sidebar__action" onClick={onReview}>
            Review
          </button>
        ) : null}
        {onCheckpoints ? (
          <button type="button" className="vc-context-sidebar__action" onClick={onCheckpoints}>
            Checkpoints
          </button>
        ) : null}
      </div>

      <div className="vc-context-sidebar__summary">
        <span className="vc-context-sidebar__pct">{percent}</span>
        <span className="vc-context-sidebar__count">
          {view.windowTokens !== null
            ? `${formatContextCount(view.usedTokens)} / ${formatContextCount(view.windowTokens)}`
            : view.usedTokens > 0
              ? `${formatContextCount(view.usedTokens)} tokens`
              : 'No prompt yet'}
        </span>
      </div>

      <div className="vc-context-sidebar__section-title">Session</div>
      <div className="vc-context-rows">
        {view.categories.length === 0 ? (
          <div className="vc-context-sidebar__empty">Nothing measured yet — send a message.</div>
        ) : (
          view.categories.map((category) => (
            <Fragment key={category.id}>
              <div className="vc-context-row" data-category={category.id}>
                <span className={`vc-context-swatch vc-context-swatch--${category.id}`} aria-hidden="true" />
                <span className="vc-context-row__body">
                  <span className="vc-context-row__label">{category.label}</span>
                </span>
                <span className="vc-context-row__tokens">{formatContextCount(category.tokens)}</span>
              </div>
            </Fragment>
          ))
        )}
      </div>

      <div className="vc-context-sidebar__section-title">Index</div>
      {turns.length === 0 ? (
        <div className="vc-context-sidebar__empty">No turns yet.</div>
      ) : (
        <ol className="vc-context-sidebar__index">
          {turns.map((turn, index) => (
            <li key={turn.id}>
              <button type="button" onClick={() => onJumpToTurn(turn.id)} title={`Jump to turn ${index + 1}`}>
                <span className="vc-context-sidebar__turn-no">{index + 1}</span>
                {turn.label}
              </button>
            </li>
          ))}
        </ol>
      )}
    </aside>
  )
}