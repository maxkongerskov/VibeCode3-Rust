// instrument — renderer-only. The HUD state machine derived from protocol events
// (DIRECTION §5): state line above the composer, HUD pill in the title bar, token
// odometer, tok/s, context meter; plus the #/instrument gate stage.

import './instrument.css'
import './stream-dots.css'

export {
  activeToolDetail,
  applyInstrumentEvent,
  applyInstrumentEvents,
  beginSend,
  configureInstrument,
  contextFraction,
  createInstrument,
  elapsedMs,
  formatContextPercent,
  formatContextUsage,
  PROMPT_SAMPLE_CAP,
  formatTimer,
  hudTotals,
  isInstrumentActive,
  phaseWord,
  requestCancel,
  stateLineView,
  tokensPerSecond,
  turnCompletionTokens,
  type HudTotals,
  type InstrumentContext,
  type InstrumentPhase,
  type InstrumentState,
  type StateLineView
} from './instrument'
export { HudPill, StateLine, TokenOdometer, type HudPillProps, type StateLineProps, type TokenOdometerProps } from './components'
export {
  contextCategories,
  contextMessageCount,
  contextView,
  estimateTokens,
  formatCompactedAgo,
  formatContextCount,
  type ContextCategory,
  type ContextCategoryId,
  type ContextSource,
  type ContextView
} from './context'
export {
  filterInspectorRows,
  inspectorRows,
  type InspectorRow,
  type RawInspectorTab
} from './inspector'
export {
  InstrumentStage,
  snapshotScenario,
  type InstrumentFixture,
  type InstrumentStageProps,
  type ScenarioOptions,
  type ScenarioSnapshot
} from './stage'
