import { beforeEach, expect, it, vi } from 'vitest';
import type { ScheduledTask } from '../../types/scheduler';

const h = vi.hoisted(() => ({ current: null as any, remove: vi.fn(), toggle: vi.fn(), markRead: vi.fn(), update: vi.fn(), load: vi.fn(), refresh: vi.fn() }));
vi.mock('react', () => ({
  useState(initial: any) {
    const c = h.current, i = c.pos++;
    if (!(i in c.slots)) c.slots[i] = typeof initial === 'function' ? initial() : initial;
    return [c.slots[i], (v: any) => { c.slots[i] = typeof v === 'function' ? v(c.slots[i]) : v; }];
  },
  useEffect(fn: any, deps: any[]) {
    const c = h.current, i = c.pos++, previous = c.slots[i];
    if (!previous || deps.some((v, n) => v !== previous.deps[n])) {
      c.effects.push(() => { previous?.cleanup?.(); c.slots[i] = { deps, cleanup: fn() }; });
    }
  },
}));
vi.mock('../../components/ui', () => ({ PageContainer: 'page', Badge: 'badge', Button: 'button', Input: 'input', Modal: 'modal', ConfirmDialog: 'confirm' }));
vi.mock('../../components/features/chat', () => ({ MessageList: 'messages' }));
vi.mock('../../components/features/chat/useChatStore', () => ({ loadTaskMessages: (...a: any[]) => h.load(...a) }));
const task: ScheduledTask = {
  id: 'task-synthetic', source: 'user', name: '测试任务', prompt: '合成输入',
  schedule: { type: 'once', at: '2020-01-01 10:00' }, enabled: true,
  created_at: '2026-12-24', last_run_at: null,
  runs: [{ triggered_at: 'old', status: 'succeeded', read: false }], notify_channel: 'qq', notify_target: 'synthetic-user',
};
vi.mock('../../hooks/useSchedulerStore', () => ({
  useScheduler: () => ({ tasks: [task], unread: 1, loaded: true, error: null, create: vi.fn(), remove: h.remove, toggle: h.toggle, update: h.update, markRead: h.markRead }),
  refreshScheduler: (...a: any[]) => h.refresh(...a),
}));
vi.mock('../../lib/schedulerApi', () => ({ retryInterruptedTask: vi.fn(), reloadScheduledTasks: vi.fn() }));
import { SchedulePage, TaskHistoryModal, TaskFormModal } from './SchedulePage';

function instance() {
  const c = { pos: 0, slots: [] as any[], effects: [] as (() => void)[] };
  return { render(fn: () => any) { c.pos = 0; h.current = c; const out = fn(); h.current = null; c.effects.splice(0).forEach(fn => fn()); return out; }, dispose() { c.slots.forEach(s => s?.cleanup?.()); } };
}
function walk(x: any): any[] { return Array.isArray(x) ? x.flatMap(walk) : x?.props ? [x, ...walk(x.props.children), ...walk(x.props.description), ...walk(x.props.footer)] : [x]; }
function find(x: any, text: string) { return walk(x).find(e => e?.props?.children === text); }
const tick = () => new Promise(resolve => setTimeout(resolve, 0));
beforeEach(() => { vi.resetAllMocks(); h.remove.mockResolvedValue(undefined); h.toggle.mockResolvedValue(undefined); h.markRead.mockResolvedValue(undefined); h.refresh.mockResolvedValue(undefined); h.load.mockResolvedValue([]); });

it('F19 历史读取失败保留未读并显示可重试错误', async () => {
  h.load.mockRejectedValueOnce(new Error('合成历史读取失败'));
  const inst = instance();
  const render = () => inst.render(() => TaskHistoryModal({ task, onClose() {}, markRead: h.markRead }));
  render(); await tick(); const view = render();
  expect(h.markRead).not.toHaveBeenCalled();
  expect(walk(view).some(e => e?.props?.role === 'alert')).toBe(true);
  expect(find(view, '重新读取')).toBeTruthy();
  expect(walk(view).filter(e => typeof e === 'string').join('')).not.toContain('已压缩进');
  inst.dispose();
});

it('F19 打开历史不抢先标记，成功呈现后只传展示快照且不会抹后来运行', async () => {
  let resolve!: (v: any[]) => void;
  h.load.mockImplementationOnce(() => new Promise(r => { resolve = r; }));
  const page = instance(); const view = page.render(SchedulePage);
  find(view, '历史').props.onClick();
  expect(h.markRead).not.toHaveBeenCalled();
  const opened = walk(page.render(SchedulePage)).find(e => e?.type === TaskHistoryModal);
  const modal = instance(); const render = () => modal.render(() => TaskHistoryModal(opened.props));
  render(); expect(h.markRead).not.toHaveBeenCalled();
  resolve([{ id: 'synthetic-message', role: 'assistant', content: '合成结果' }]); await tick();
  expect(h.markRead).not.toHaveBeenCalled();
  render(); await tick();
  expect(h.markRead).toHaveBeenCalledWith(task.id, [{ index: 0, id: '', triggered_at: 'old', status: 'succeeded' }]);
  modal.dispose();
});

it('F27 删除失败保留确认对象，显示错误且不泄漏 rejection', async () => {
  h.remove.mockRejectedValueOnce(new Error('合成删除失败'));
  const inst = instance(); const render = () => inst.render(SchedulePage);
  find(render(), '删除').props.onClick();
  const dialog = () => walk(render()).find(e => e?.props?.title === '删除定时任务');
  await expect(dialog().props.onConfirm()).resolves.toBeUndefined();
  expect(dialog().props.open).toBe(true);
  expect(walk(render()).some(e => e?.props?.role === 'alert')).toBe(true);
  expect(h.remove).toHaveBeenCalledTimes(1);
});

it('F27 停用失败逐操作显示错误且不泄漏 rejection', async () => {
  h.toggle.mockRejectedValueOnce(new Error('合成停用失败'));
  const inst = instance(); const render = () => inst.render(SchedulePage);
  await expect(find(render(), '停用').props.onClick()).resolves.toBeUndefined();
  expect(walk(render()).filter(e => e?.props?.role === 'alert').some(e => String(e.props.children).includes('停用'))).toBe(true);
});

it('F7 编辑提交携带打开时版本，失败仍保留草稿', async () => {
  h.update.mockRejectedValueOnce({ message: '定义冲突，请重新核对', latest: { ...task, name: '后台改名', definition_revision: 5 } });
  const page = instance(); const renderPage = () => page.render(SchedulePage);
  find(renderPage(), '编辑').props.onClick();
  const opened = walk(renderPage()).find(e => e?.type === TaskFormModal);
  const form = instance(); const render = () => form.render(() => TaskFormModal(opened.props));
  const initial = render();
  walk(initial).find(e => e?.props?.label === '任务名称').props.onChange({ currentTarget: { value: '保留草稿' } });
  const submit = walk(render()).find(e => e?.props?.footer)?.props.footer;
  await find(submit, '保存').props.onClick();
  const next = render();
  expect(h.update).toHaveBeenCalledWith(task.id, '保留草稿', task.prompt, 'once', '2020-01-01 10:00', 'qq', 'synthetic-user', 0);
  expect(walk(next).find(e => e?.props?.label === '任务名称').props.value).toBe('保留草稿');
  expect(walk(next).filter(e => typeof e === 'string').join('')).toContain('定义冲突');
});

it('F19 已读失败保留展示，重读后人工重试且每次只提交一次', async () => {
  h.load.mockResolvedValue([{ id: 'synthetic-message', role: 'assistant', content: '合成结果' }]);
  h.markRead.mockRejectedValueOnce(new Error('合成已读失败'));
  const inst = instance(); const render = () => inst.render(() => TaskHistoryModal({ task, onClose() {}, markRead: h.markRead }));
  render(); await tick(); render(); await tick();
  const failed = render();
  expect(walk(failed).some(e => e?.props?.role === 'alert')).toBe(true);
  expect(walk(failed).some(e => e?.type === 'messages')).toBe(true);
  expect(h.markRead).toHaveBeenCalledTimes(1);
  find(failed, '重新读取').props.onClick(); render(); await tick(); render(); await tick();
  expect(h.load).toHaveBeenCalledTimes(2);
  expect(h.markRead).toHaveBeenCalledTimes(2);
  expect(walk(render()).some(e => e?.props?.role === 'alert')).toBe(false);
});

it('F19 空结果及卸载前迟到结果均不推进已读', async () => {
  const empty = instance(); const render = () => empty.render(() => TaskHistoryModal({ task, onClose() {}, markRead: h.markRead }));
  render(); await tick(); render(); await tick(); expect(h.markRead).not.toHaveBeenCalled(); empty.dispose();
  let resolve!: (v: any[]) => void;
  h.load.mockImplementationOnce(() => new Promise(r => { resolve = r; }));
  const closed = instance(); closed.render(() => TaskHistoryModal({ task, onClose() {}, markRead: h.markRead }));
  closed.dispose(); resolve([{ id: 'late', role: 'assistant', content: '迟到合成结果' }]); await tick();
  expect(h.markRead).not.toHaveBeenCalled();
});

it('F20 表单切渠道清空旧目标', () => {
  const inst = instance(); const render = () => inst.render(() => TaskFormModal({ title: '编辑', initial: task, onSubmit: vi.fn(), onClose() {} }));
  const view = render();
  walk(view).find(e => e?.type === 'select' && e.props.value === 'qq').props.onChange({ currentTarget: { value: 'feishu' } });
  expect(walk(render()).find(e => e?.type === 'input' && String(e.props.placeholder).includes('chat_id')).props.value).toBe('');
});
