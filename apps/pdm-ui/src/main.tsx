import { getI18n } from './i18n';
import { Component, StrictMode, type ReactNode } from 'react';
import { createRoot } from 'react-dom/client';
import './styles/tokens.css';
import { App } from './App';

class StartupBoundary extends Component<{ children: ReactNode }> {
  state = { failed: false };
  static getDerivedStateFromError() { return { failed: true }; }
  componentDidCatch() {
    import('@tauri-apps/api/core').then(({ invoke }) => invoke('frontend_ready')).catch(() => {});
  }
  render() {
    const { t } = getI18n(document.documentElement.lang === 'en-US' ? 'en-US' : 'zh-CN');
    return this.state.failed ? (
      <main className="p-8 text-fg">{t('startup')} <button onClick={() => location.reload()}>{t('reload')}</button></main>
    ) : this.props.children;
  }
}

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <StartupBoundary><App /></StartupBoundary>
  </StrictMode>,
);
