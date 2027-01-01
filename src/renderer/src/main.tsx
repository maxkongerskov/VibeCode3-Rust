import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { ToastProvider } from '@modules/design-system'
import '@modules/design-system'
import { App } from './App'
import { installTauriBridge } from './tauri-bridge'
import { installDragRegions } from './shell/dragRegion'

installTauriBridge()
installDragRegions()

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <ToastProvider>
      <App />
    </ToastProvider>
  </StrictMode>
)
