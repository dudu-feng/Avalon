import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { expect, it, vi } from 'vitest';
import type { AppConfig } from '../../../types/config';
import { ConfigRecoveryPanel } from './ConfigRecoveryPanel';
import { MaintenancePanel } from './MaintenancePanel';

function renderRecovery(tab: string, status = {}) {
  const config = { feishu: { enabled: true }, qq: { enabled: false }, runtime_status: {
    message: '旧版入站领取位置待核对', environment_credentials: [],
    recovery_required: false, restart_required: false, inbound_confirmation_required: true,
    ...status,
  }, vector: { backend: 'memory' } } as unknown as AppConfig;
  return renderToStaticMarkup(createElement(ConfigRecoveryPanel, {
    config, tab, dirty: false, saving: false, onReload: vi.fn(), requestConfirm: vi.fn(),
  }));
}

it('单独的旧渠道确认只出现在渠道页，没有重读主配置按钮', () => {
  expect(renderRecovery('model')).toBe('');
  expect(renderRecovery('maintenance')).toBe('');
  const html = renderRecovery('channel');
  expect(html).toContain('确认旧版消息领取位置');
  expect(html).not.toContain('重新读取主配置');
});

it('配置恢复、隔离重启和普通路径变更分别展示', () => {
  expect(renderRecovery('model', { recovery_required: true })).toContain('重新读取主配置');
  const isolated = renderRecovery('model', { isolated_boot: true, restart_required: true });
  expect(isolated).toContain('重启应用');
  expect(isolated).not.toContain('重新读取主配置');
  expect(renderRecovery('model', { restart_required: true })).toBe('');
});

it('数据维护初始只有三个动作，记录默认收起', () => {
  const html = renderToStaticMarkup(createElement(MaintenancePanel, {
    dirty: false, maintenance: { busy: null, backups: [], runs: [], loadHistory: vi.fn() } as never,
  }));
  expect(html.match(/<button\b/g)).toHaveLength(3);
  for (const label of ['重建向量记忆库', '检查会话结构', '重构会话结构', '备份与记录']) expect(html).toContain(label);
  expect(html).not.toMatch(/<details[^>]* open|体检|推荐组合|高级操作|待处理/);
});
