import { lazy, type ComponentType } from 'react';
import type { MenuItemData } from '../types';
import {
  DashboardIcon,
  ChatIcon,
  ClockIcon,
  BookIcon,
  ZapIcon,
  SettingsIcon,
  InfoIcon,
} from '../components/icons';
import { DashboardPage } from './DashboardPage';

// 首屏只需要仪表盘；其余页面按路由懒加载，避免启动时解析整份应用代码
// （对话页携带 Markdown / KaTeX，是主包里最大的一块）。
const DreamPage = lazy(() => import('./DreamPage/DreamPage'));
const ChatPage = lazy(() => import('./ChatPage').then((m) => ({ default: m.ChatPage })));
const SchedulePage = lazy(() =>
  import('./SchedulePage').then((m) => ({ default: m.SchedulePage })),
);
const SoulPage = lazy(() => import('./SoulPage').then((m) => ({ default: m.SoulPage })));
const SkillPage = lazy(() => import('./SkillPage').then((m) => ({ default: m.SkillPage })));
const SettingsPage = lazy(() =>
  import('./SettingsPage').then((m) => ({ default: m.SettingsPage })),
);
const AboutPage = lazy(() => import('./AboutPage').then((m) => ({ default: m.AboutPage })));

export interface PageConfig extends MenuItemData {
  component: ComponentType<{ initialTab?: string; openSettings?: (tab: string) => void }>;
}

export const pages: PageConfig[] = [
  { id: 'dashboard', label: '仪表盘', icon: <DashboardIcon />, component: DashboardPage },
  { id: 'chat', label: '对话', icon: <ChatIcon />, component: ChatPage },
  { id: 'schedule', label: '定时任务', icon: <ClockIcon />, component: SchedulePage },
  { id: 'dream', label: '梦境', icon: <span aria-hidden="true">☾</span>, component: DreamPage },
  { id: 'soul', label: '灵魂', icon: <BookIcon />, component: SoulPage },
  { id: 'skill', label: '技能', icon: <ZapIcon />, component: SkillPage },
  { id: 'settings', label: '设置', icon: <SettingsIcon />, component: SettingsPage, position: 'bottom' },
  { id: 'about', label: '关于', icon: <InfoIcon />, component: AboutPage, position: 'bottom' },
];
