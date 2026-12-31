import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { expect, it, vi } from 'vitest';
import type { AppConfig } from '../../../types/config';
import { ConfigRecoveryPanel } from './ConfigRecoveryPanel';
import { CONTACTS, STRUCTURE } from '../../../types/maintenance';
import { MaintenancePanel } from './MaintenancePanel';

function renderRecovery(
  tab: string,
  status: Partial<NonNullable<AppConfig['runtime_status']>> = {},
  channels = { feishu: true, qq: false },
) {
  const config = { feishu: { enabled: channels.feishu }, qq: { enabled: channels.qq }, runtime_status: {
    message: '', environment_credentials: [],
    recovery_required: false, restart_required: false, inbound_storage_error: null,
    ...status,
  }, vector: { backend: 'memory' } } as unknown as AppConfig;
  return renderToStaticMarkup(createElement(ConfigRecoveryPanel, {
    config, tab, dirty: false, saving: false, onReload: vi.fn(), requestConfirm: vi.fn(),
  }));
}

it.each([null, undefined, ''])('正常或无旧记录时没有渠道去重提示（%s）', inbound_storage_error => {
  expect(renderRecovery('channel', { inbound_storage_error })).toBe('');
});

it.each([
  { feishu: true, qq: false },
  { feishu: false, qq: true },
])('实际去重异常仅在已启用渠道的渠道页展示（%o）', channels => {
  const status = { inbound_storage_error: '无法读取 D:/Avalon/data/inbound：访问被拒绝' };
  for (const tab of ['model', 'maintenance', 'storage', 'tools']) {
    expect(renderRecovery(tab, status, channels)).toBe('');
  }
  const html = renderRecovery('channel', status, channels);
  expect(html).toContain('渠道消息去重记录暂不可用');
  expect(html).toContain('渠道收信已暂停');
  expect(html).toContain('桌面对话可正常使用');
  expect(html).toContain('恢复记录目录的访问权限后重启渠道');
  expect(html).toContain(status.inbound_storage_error);
  expect(html).not.toMatch(/<textarea\b|<input\b|<button\b|旧启动目录|确认领取位置|重新读取主配置/);
});

it('渠道全部关闭时不展示去重异常', () => {
  expect(renderRecovery('channel', { inbound_storage_error: '去重记录损坏' }, {
    feishu: false, qq: false,
  })).toBe('');
});

it('配置恢复、隔离重启和普通路径变更分别展示', () => {
  expect(renderRecovery('model', { recovery_required: true })).toContain('重新读取主配置');
  const isolated = renderRecovery('model', { isolated_boot: true, restart_required: true });
  expect(isolated).toContain('重启应用');
  expect(isolated).not.toContain('重新读取主配置');
  expect(renderRecovery('model', { restart_required: true })).toBe('');
});

it('保留会话原件供查阅，不再提供旧结构恢复入口', () => {
  const html = renderToStaticMarkup(createElement(MaintenancePanel, {
    dirty: false, maintenance: {
      busy: null, backups: [{ run_id: 'original-1', files: 4 }], runs: [], loadHistory: vi.fn(),
    } as never,
  }));
  expect(html).toContain('original-1');
  expect(html).toContain('4 个文件');
  expect(html.match(/<button\b/g)).toHaveLength(5);
  expect(html).not.toContain('恢复');
});

it('数据维护初始动作包含会话与通讯录，记录默认收起', () => {
  const html = renderToStaticMarkup(createElement(MaintenancePanel, {
    dirty: false, maintenance: { busy: null, backups: [], runs: [], loadHistory: vi.fn() } as never,
  }));
  expect(html.match(/<button\b/g)).toHaveLength(5);
  for (const label of ['重建向量记忆库', '检查会话结构', '重构会话结构', '检查通讯录结构', '转换通讯录结构', '备份与记录']) expect(html).toContain(label);
  expect(html).not.toMatch(/<details[^>]* open|体检|推荐组合|高级操作|待处理/);
});

it.each([CONTACTS, STRUCTURE])('检查结果只显示在对应的维护卡片 %s', action => {
  const html = renderToStaticMarkup(createElement(MaintenancePanel, {
    dirty: false, maintenance: {
      busy: null, backups: [], runs: [], loadHistory: vi.fn(),
      check: { action_ids: [action], items: 0, notes: ['专项检查结果'] },
    } as never,
  }));
  expect(html.match(/专项检查结果/g)).toHaveLength(1);
  expect(html).toContain(action === CONTACTS ? '无需转换。专项检查结果' : '无需重构。专项检查结果');
  expect(html.indexOf('专项检查结果') < html.indexOf('检查会话结构')).toBe(action === CONTACTS);
});
