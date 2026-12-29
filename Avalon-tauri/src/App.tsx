import { Suspense, useEffect, useState } from 'react';
import { MainLayout, Sidebar, Header } from './components/layout';
import { PageContainer, Skeleton } from './components/ui';
import { ThemeToggle } from './components/ui/ThemeToggle';
import { useTheme } from './hooks/useTheme';
import { pages } from './pages';
import { ensureSessionInitialized } from './lib/chatApi';
import { ChannelDeliveryNotice } from './components/features/chat/ChannelDeliveryNotice';

function App() {
  const { mode, setMode } = useTheme();
  const [activeId, setActiveId] = useState('dashboard');

  const [settingsTab, setSettingsTab] = useState('model');
  function openSettings(tab: string) {
    setSettingsTab(tab);
    setActiveId('settings');
  }

  const active = pages.find((page) => page.id === activeId) ?? pages[0];
  const ActivePage = active.component;

  // 应用启动时初始化会话（复用 active / 否则新建），会话为应用级资源，启动即就绪。
  // 页面侧通过 ensureSessionInitialized 共享同一 Promise，不依赖这里的执行顺序。
  useEffect(() => {
    ensureSessionInitialized().catch((e) => console.error('init_session 失败:', e));
  }, []);

  const sidebar = (
    <Sidebar
      title="Avalon"
      items={pages}
      activeId={activeId}
      onSelect={id => id === 'settings' ? openSettings('model') : setActiveId(id)}
    />
  );

  const header = (
    <Header
      title={active.label}
      actions={<ThemeToggle mode={mode} onChange={setMode} />}
    />
  );

  return (
    <MainLayout sidebar={sidebar} header={header}>
      <ChannelDeliveryNotice onOpenChat={() => setActiveId('chat')} />
      {/* 懒加载页面首次进入时占位；仪表盘是同步导入，启动路径不会经过这里 */}
      <Suspense
        fallback={
          <PageContainer title={active.label} description="加载中…">
            <Skeleton style={{ height: 240 }} />
          </PageContainer>
        }
      >
        <ActivePage initialTab={settingsTab} openSettings={openSettings} />
      </Suspense>
    </MainLayout>
  );
}

export default App;
