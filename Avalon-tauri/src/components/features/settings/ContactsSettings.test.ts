import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { createHookHarness, flushHooks } from '../../../test/hookHarness';
import type { ChannelView, Contact, ContactChannel } from '../../../types/contact';

const hooks = vi.hoisted(() => ({ current: null as unknown as ReturnType<typeof createHookHarness> }));
vi.mock('react', async () => ({ ...await vi.importActual('react'),
  useState: (...args: unknown[]) => (hooks.current.react.useState as Function)(...args),
  useEffect: (...args: unknown[]) => (hooks.current.react.useEffect as Function)(...args),
}));
vi.mock('../../ui', () => ({
  Badge: 'badge', Button: 'button', Card: 'card', ConfirmDialog: 'confirm',
  Input: 'input', Modal: 'modal', Tabs: 'tabs',
}));
vi.mock('../../../lib/contactApi', () => ({
  listContacts: vi.fn(), reloadContacts: vi.fn(), updateContact: vi.fn(), deleteContact: vi.fn(),
}));
import { deleteContact, listContacts, reloadContacts, updateContact } from '../../../lib/contactApi';
import { ContactsSettings } from './ContactsSettings';

const contact = (id: string, name: string, remark = ''): Contact => ({ id, name, remark });
const base: ChannelView = {
  channel: 'feishu', bound: true,
  owner_user: contact('ou_owner', '主人账号', '灵魂维护者'),
  owner_private: contact('oc_owner', '主人私聊'),
  users: [contact('ou_bob', '张三', '同事，负责发布')],
  private_chats: [contact('oc_friend', '李四私聊')],
  groups: [contact('oc_group', '项目群', '核心研发群')],
  status: { recovery_required: false, file_path: 'C:/synthetic/contacts.json' },
};
const qqView: ChannelView = {
  ...base, channel: 'qq', bot_id: 'qq-bot', bound: false,
  owner_user: null, owner_private: null, users: [], private_chats: [], groups: [],
};
function walk(node: any): any[] {
  return Array.isArray(node) ? node.flatMap(walk) : node?.props ? [node, ...walk(node.props.children), ...walk(node.props.footer)] : [node];
}
const text = (view: any) => walk(view).filter(node => typeof node === 'string' || typeof node === 'number').join('');
const button = (view: any, label: string) => walk(view).find(node => node?.type === 'button' && node.props.children === label);
const input = (view: any, label?: string) => walk(view).find(node => node?.type === 'input' && (!label || node.props.label === label));
const render = () => hooks.current.render(() => ContactsSettings());
async function mounted() {
  render(); await flushHooks();
  return render();
}
const tab = (view: any, option: string) => walk(view).find(node => node?.type === 'tabs' && node.props.options?.some((item: any) => item.value === option))!;

beforeEach(() => {
  vi.resetAllMocks();
  hooks.current = createHookHarness();
  vi.mocked(listContacts).mockImplementation(async (channel: ContactChannel) => (channel === 'qq' ? qqView : base));
  vi.mocked(reloadContacts).mockResolvedValue();
  vi.mocked(deleteContact).mockResolvedValue();
  vi.mocked(updateContact).mockImplementation(async (_channel, kind, id, fields) => ({
    ...contact(id, fields.name ?? '原名', fields.remark ?? ''),
    name: fields.name ?? (kind === 'group' ? '项目群' : '原名'),
  }));
});
afterEach(() => hooks.current.dispose());

it('按渠道加载并切换渠道与类型，主人置顶标记且不重复请求', async () => {
  let view = await mounted();
  expect(listContacts).toHaveBeenCalledExactlyOnceWith('feishu');
  expect(text(view)).toContain('飞书 · 用户，共 2 条');
  const items = walk(view).filter(node => node?.type === 'li');
  expect(walk(items[0]).some(node => node?.type === 'badge' && node.props.children === '主人')).toBe(true);
  expect(walk(items[1]).some(node => node?.type === 'badge')).toBe(false);
  expect(button(items[0], '删除')).toBeUndefined();
  expect(button(items[1], '删除')).toBeTruthy();

  tab(view, 'user').props.onChange('private');
  view = render();
  expect(text(view)).toContain('飞书 · 私聊，共 2 条');
  expect(text(view)).toContain('主人私聊');
  expect(button(walk(view).find(node => node?.type === 'li' && text(node).includes('李四私聊')), '删除')).toBeTruthy();
  expect(button(walk(view).find(node => node?.type === 'li' && text(node).includes('主人私聊')), '删除')).toBeUndefined();

  tab(view, 'user').props.onChange('user');
  view = render();
  const channelTab = walk(view).find(node => node?.type === 'tabs' && node.props.options?.some((item: any) => item.value === 'feishu'))!;
  channelTab.props.onChange('qq');
  view = render(); await flushHooks(); view = render();
  expect(listContacts).toHaveBeenCalledWith('qq');
  expect(listContacts).toHaveBeenCalledTimes(2);
  expect(text(view)).toContain('当前机器人范围：qq-bot');
  expect(text(view)).toContain('该渠道尚未绑定主人');
  expect(text(view)).not.toContain('ou_owner');
  tab(view, 'user').props.onChange('group');
  view = render();
  expect(text(view)).toContain('QQ · 群聊，共 0 条');
  expect(listContacts).toHaveBeenCalledTimes(2);
});

it('在当前分类内按名称、原始 ID 和备注搜索', async () => {
  let view = await mounted();
  input(view).props.onChange({ currentTarget: { value: '发布' } });
  view = render();
  expect(text(view)).toContain('匹配 1 条');
  expect(text(view)).not.toContain('李四私聊');
  input(view).props.onChange({ currentTarget: { value: 'ou_bob' } });
  view = render();
  expect(text(view)).toContain('张三');
  input(view).props.onChange({ currentTarget: { value: 'oc_group' } });
  view = render();
  expect(text(view)).toContain('当前分类没有匹配');
  input(view).props.onChange({ currentTarget: { value: 'oc_owner' } });
  view = render();
  expect(text(view)).toContain('主人账号');
});

it('编辑名称和备注调用局部更新并替换列表，关闭脏草稿需确认', async () => {
  let view = await mounted();
  const bob = walk(view).find(node => node?.type === 'li' && text(node).includes('张三'))!;
  button(bob, '编辑').props.onClick();
  view = render();
  const modal = walk(view).find(node => node?.type === 'modal')!;
  expect(modal.props.title).toContain('编辑用户：张三');
  expect(text(modal)).toContain('渠道：飞书');
  expect(modal.props.description).toBe('飞书 · ou_bob');
  input(view, '名称 name').props.onChange({ currentTarget: { value: '张三丰' } });
  view = render();
  const textarea = walk(view).find(node => node?.type === 'textarea')!;
  textarea.props.onChange({ currentTarget: { value: '新的备注' } });
  view = render();
  button(view, '保存').props.onClick(); await flushHooks();
  view = render();
  expect(updateContact).toHaveBeenCalledExactlyOnceWith('feishu', 'user', 'ou_bob', { name: '张三丰', remark: '新的备注' });
  expect(text(view)).toContain('张三丰');
  expect(text(view)).toContain('新的备注');
  expect(text(view)).toContain('已保存：张三丰');

  const alice = walk(view).find(node => node?.type === 'li' && text(node).includes('主人账号'))!;
  button(alice, '编辑').props.onClick();
  view = render();
  input(view, '名称 name').props.onChange({ currentTarget: { value: '改了一半' } });
  view = render();
  walk(view).find(node => node?.type === 'modal')!.props.onClose();
  view = render();
  const discard = walk(view).find(node => node?.type === 'confirm' && node.props.title === '放弃未保存的修改？')!;
  expect(discard.props.open).toBe(true);
  discard.props.onConfirm();
  view = render();
  expect(walk(view).some(node => node?.type === 'modal' && node.props.open)).toBe(false);
  expect(updateContact).toHaveBeenCalledTimes(1);
});

it('删除普通记录前确认，确认后调用删除并刷新列表', async () => {
  let view = await mounted();
  const bob = walk(view).find(node => node?.type === 'li' && text(node).includes('张三'))!;
  button(bob, '删除').props.onClick();
  view = render();
  const confirm = walk(view).find(node => node?.type === 'confirm' && node.props.title === '删除用户？')!;
  expect(confirm.props.open).toBe(true);
  expect(confirm.props.description).toContain('ou_bob');
  vi.mocked(listContacts).mockResolvedValue({ ...base, users: [] });
  confirm.props.onConfirm(); await flushHooks();
  render(); await flushHooks();
  view = render();
  expect(deleteContact).toHaveBeenCalledExactlyOnceWith('feishu', 'user', 'ou_bob');
  expect(listContacts).toHaveBeenCalledTimes(2);
  expect(text(view)).toContain('已删除：张三');
  expect(text(view)).toContain('飞书 · 用户，共 1 条');
});

it('旧版通讯录优先展示转换引导，不显示损坏待恢复文案，可重新读取', async () => {
  vi.mocked(listContacts).mockResolvedValue({
    ...base,
    status: { recovery_required: true, legacy_version: 1, file_path: 'C:/synthetic/old-contacts.json' },
  });
  let view = await mounted();
  expect(text(view)).toContain('通讯录仍是旧版结构（version=1）');
  expect(text(view)).toContain('数据维护');
  expect(text(view)).not.toContain('通讯录待恢复');
  expect(text(view)).toContain('C:/synthetic/old-contacts.json');
  button(view, '重新读取').props.onClick(); await flushHooks();
  view = render(); await flushHooks(); view = render();
  expect(reloadContacts).toHaveBeenCalledTimes(1);
  expect(listContacts).toHaveBeenCalledTimes(2);
  expect(text(view)).toContain('已重新读取通讯录');
});

it('待恢复时禁止编辑删除并展示原件路径与重新读取入口', async () => {
  vi.mocked(listContacts).mockResolvedValue({
    ...base,
    status: { recovery_required: true, file_path: 'C:/synthetic/bad-contacts.json' },
  });
  let view = await mounted();
  expect(text(view)).toContain('通讯录待恢复');
  expect(text(view)).toContain('C:/synthetic/bad-contacts.json');
  expect(text(view)).toContain('不会自动选择备份');
  expect(button(view, '删除')).toBeUndefined();
  expect(button(view, '编辑')).toBeUndefined();
  expect(text(view)).toContain('待恢复或待转换期间暂不显示和修改原通讯录内容');
  button(view, '重新读取修复文件').props.onClick(); await flushHooks();
  view = render(); await flushHooks(); view = render();
  expect(reloadContacts).toHaveBeenCalledTimes(1);
  expect(listContacts).toHaveBeenCalledTimes(2);
});

it.each([{ remark: '补充说明' }, { remark: '' }, { name: '新名称' }])('自动代称只提交修改字段 %o', async fields => {
  const name = '用户-20261230-01';
  vi.mocked(listContacts).mockResolvedValue({ ...base, users: [contact('ou_bob', name, '旧备注')] });
  const row = walk(await mounted()).find(node => node?.type === 'li' && text(node).includes(name));
  button(row, '编辑').props.onClick();
  const view = render();
  expect(button(view, '保存').props.disabled).toBe(true);
  input(view, '名称 name').props.onChange({ currentTarget: { value: ` ${name} ` } });
  expect(button(render(), '保存').props.disabled).toBe(true);
  if (fields.name) input(view, '名称 name').props.onChange({ currentTarget: { value: fields.name } });
  else walk(view).find(node => node?.type === 'textarea').props.onChange({ currentTarget: { value: fields.remark } });
  button(render(), '保存').props.onClick(); await flushHooks();
  expect(updateContact).toHaveBeenCalledExactlyOnceWith('feishu', 'user', 'ou_bob', fields);
});

it('保存失败时在编辑弹窗内保留草稿和错误提示', async () => {
  vi.mocked(updateContact).mockRejectedValueOnce(new Error('名称不可用'));
  button(await mounted(), '编辑').props.onClick();
  input(render(), '名称 name').props.onChange({ currentTarget: { value: '待修正' } });
  button(render(), '保存').props.onClick(); await flushHooks();
  const modal = walk(render()).find(node => node?.type === 'modal' && node.props.open);
  expect(text(walk(modal).find(node => node?.props?.role === 'alert'))).toContain('名称不可用');
  expect(input(modal, '名称 name').props.value).toBe('待修正');
});
