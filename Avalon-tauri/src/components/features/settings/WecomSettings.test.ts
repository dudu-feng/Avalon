import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { createHookHarness, deferred, flushHooks } from '../../../test/hookHarness';
import type { AppConfig, ChannelStatus, WecomBinding, WecomConfig } from '../../../types/config';
import type { ContactList } from '../../../types/contact';

const hooks = vi.hoisted(() => ({ current: null as unknown as ReturnType<typeof createHookHarness> }));
vi.mock('react', async () => ({ ...await vi.importActual('react'),
  useState: (...args: unknown[]) => (hooks.current.react.useState as Function)(...args),
  useEffect: (...args: unknown[]) => (hooks.current.react.useEffect as Function)(...args),
  useRef: (...args: unknown[]) => (hooks.current.react.useRef as Function)(...args),
  useCallback: (...args: unknown[]) => (hooks.current.react.useCallback as Function)(...args),
}));
vi.mock('../../ui', () => ({ Badge: 'badge', Button: 'button', Card: 'card', ConfirmDialog: 'confirm', Dropdown: 'dropdown', Input: 'input', Modal: 'modal' }));
vi.mock('../../../lib/channelApi', () => ({ getWecomStatus: vi.fn(), getWecomBinding: vi.fn(), startWecom: vi.fn(), stopWecom: vi.fn(), pairWecom: vi.fn(), unbindWecom: vi.fn() }));
vi.mock('../../../lib/contactApi', () => ({ listContacts: vi.fn(), deleteContact: vi.fn(), reloadContacts: vi.fn(), updateContact: vi.fn(), updateOwner: vi.fn() }));
import { getWecomBinding, getWecomStatus, pairWecom, startWecom, stopWecom, unbindWecom } from '../../../lib/channelApi';
import { listContacts, updateOwner } from '../../../lib/contactApi';
import { WecomSettings } from './WecomSettings';
import { ContactsSettings } from './ContactsSettings';
import { ChannelPanel } from '../../../pages/SettingsPage/panels/ChannelPanel';

const config: WecomConfig = { enabled: true, bot_id: 'synthetic-bot', secret: 'synthetic-secret', show_thinking: false, reply_attachments: false };
const empty: WecomBinding = { bound: false, owner_id: null, code: null, expires_in: 0 };
const paired: WecomBinding = { ...empty, code: 'SYNTHETIC-CODE', expires_in: 300 };
const contacts: ContactList = { total: 0, users: [], owners: {
  wecom: { id: 'wecom:13:synthetic-bot:USER:with:colon', name: '真实企微昵称', bot_id: 'synthetic-bot' },
  qq: { id: 'qq:QQ-OWNER', name: 'QQ 主人' },
  feishu: { id: 'feishu:FS-OWNER', name: '飞书主人' },
}, status: { recovery_required: false, file_path: 'synthetic' } };
function walk(node: any): any[] {
  return Array.isArray(node) ? node.flatMap(walk) : node?.props ? [node, ...walk(node.props.children), ...walk(node.props.footer)] : [node];
}
const text = (view: any) => walk(view).filter(node => typeof node === 'string' || typeof node === 'number').join('');
const button = (view: any, label: string) => walk(view).find(node => node?.type === 'button' && node.props.children === label)!;
const render = (dirty = false, value = config) => hooks.current.render(() => WecomSettings({ config: value, dirty, onChange: vi.fn() }));
const renderContacts = () => hooks.current.render(ContactsSettings);
const ownerRow = (view: any, label = '企业微信') => walk(view).find(node => node?.type === 'div' && node.props.children?.[0]?.props?.children === label);
const input = (view: any, label: string) => walk(view).find(node => node?.type === 'input' && node.props.label === label);
async function loadContacts() {
  renderContacts();
  await vi.advanceTimersByTimeAsync(0);
  await flushHooks();
  return renderContacts();
}

beforeEach(() => {
  vi.resetAllMocks();
  vi.useFakeTimers();
  vi.setSystemTime(new Date('2026-12-29T12:00:00Z'));
  vi.stubGlobal('window', globalThis);
  hooks.current = createHookHarness();
  vi.mocked(getWecomStatus).mockResolvedValue({ state: 'running' });
  vi.mocked(getWecomBinding).mockResolvedValue(empty);
  vi.mocked(startWecom).mockResolvedValue();
  vi.mocked(stopWecom).mockResolvedValue();
  vi.mocked(pairWecom).mockResolvedValue(paired);
  vi.mocked(unbindWecom).mockResolvedValue();
  vi.mocked(listContacts).mockResolvedValue(contacts);
  vi.mocked(updateOwner).mockResolvedValue(contacts.owners.wecom);
});
afterEach(() => { hooks.current.dispose(); vi.useRealTimers(); vi.unstubAllGlobals(); });

it('挂载和轮询只查询状态，不连接、不停止、不生成配对码；卸载清理轮询', async () => {
  render(false, { enabled: false, bot_id: '', secret: '', show_thinking: false, reply_attachments: false }); await flushHooks();
  expect(getWecomStatus).toHaveBeenCalledTimes(1);
  expect(getWecomBinding).toHaveBeenCalledTimes(1);
  await vi.advanceTimersByTimeAsync(3000);
  expect(getWecomStatus).toHaveBeenCalledTimes(2);
  for (const action of [startWecom, stopWecom, pairWecom, unbindWecom]) expect(action).not.toHaveBeenCalled();
  hooks.current.dispose();
  await vi.advanceTimersByTimeAsync(6000);
  expect(getWecomStatus).toHaveBeenCalledTimes(2);
});

it('旧配置缺少企微时默认禁用，修改透传 wecom 配置并注册渠道组件', () => {
  const update = vi.fn();
  const panel = ChannelPanel({ config: {} as AppConfig, update, dirty: false });
  const settings = walk(panel).find(node => node?.type === WecomSettings);
  expect(settings.props.config).toEqual({ enabled: false, bot_id: '', secret: '', show_thinking: false, reply_attachments: false });
  settings.props.onChange(config);
  expect(update).toHaveBeenCalledWith('wecom', config);
});

it('旧企微配置缺少 show_thinking 时补默认关闭，保留已有凭据和启用状态', () => {
  const legacy = { enabled: true, bot_id: 'legacy-bot', secret: 'synthetic-secret' };
  const panel = ChannelPanel({ config: { wecom: legacy } as AppConfig, update: vi.fn(), dirty: false });
  const settings = walk(panel).find(node => node?.type === WecomSettings);
  expect(settings.props.config).toEqual({ ...legacy, show_thinking: false, reply_attachments: false });
});

it('不提供开放范围配置，说明私聊群聊共享主会话并跟随思考设置', () => {
  const change = vi.fn();
  const view = (value: WecomConfig) => hooks.current.render(() => WecomSettings({ config: value, dirty: false, onChange: change }));
  const copy = text(view(config));
  expect(copy).toContain('私聊与群聊均可使用，群聊需 @ 机器人');
  expect(copy).toContain('群聊和成员私聊与桌面共享主会话');
  expect(copy).toContain('主人在群聊中保留主人身份，思考过程展示跟随设置');
  expect(copy).toContain('省略目标时发给已绑定的主人');
  expect(copy).toContain('目标会话需先给机器人发过消息');
  for (const removed of ['开放范围', 'allowed_users', 'allowed_groups', 'access_bot_id', '添加成员', '添加群聊']) {
    expect(copy).not.toContain(removed);
  }
  input(view(config), 'Bot ID bot_id').props.onChange({ currentTarget: { value: 'new-bot' } });
  expect(change).toHaveBeenLastCalledWith({ ...config, bot_id: 'new-bot' });
  expect(startWecom).not.toHaveBeenCalled();
  expect(stopWecom).not.toHaveBeenCalled();
});

it.each([false, true])('展示思考过程开关当前为 %s 时透传相反布尔值并保留其他配置', current => {
  const change = vi.fn();
  const value = { ...config, show_thinking: current };
  const view = hooks.current.render(() => WecomSettings({ config: value, dirty: false, onChange: change }));
  const toggle = walk(view).find(node => node?.type === 'dropdown' && node.props.label === '展示思考过程 show_thinking');
  expect(toggle.props.value).toBe(String(current));
  expect(toggle.props.options).toContainEqual({ value: 'false', label: '关闭（默认）' });
  expect(text(view)).toContain('展示思考过程默认关闭');
  expect(text(view)).toContain('已绑定主人在私聊和群聊中均按轮次展示模型返回的思考和工具调用状态');
  expect(text(view)).toContain('最多保留最近 8 轮，每轮最多 8 次调用');
  expect(text(view)).toContain('工具记录不含参数和返回原文');
  expect(text(view)).toContain('关闭时仅显示通用等待提示和回复正文');
  toggle.props.onChange(String(!current));
  expect(change).toHaveBeenCalledExactlyOnceWith({ ...value, show_thinking: !current });
  expect(startWecom).not.toHaveBeenCalled();
});

it('渠道面板将开启后的 show_thinking 完整透传给配置更新', () => {
  const update = vi.fn();
  const value = { ...config, show_thinking: true };
  const panel = ChannelPanel({ config: { wecom: value } as AppConfig, update, dirty: true });
  const settings = walk(panel).find(node => node?.type === WecomSettings);
  expect(settings.props.config).toEqual(value);
  settings.props.onChange(value);
  expect(update).toHaveBeenCalledExactlyOnceWith('wecom', value);
});

it.each([
  ['running', '运行中'], ['connecting', '连接中…'], ['reconnecting', '重连中…'],
  ['stopped', '已停止'], ['disabled', '未启用'], ['error', '连接错误'],
])('展示 %s 状态，不创建额外测试连接', async (state, label) => {
  vi.mocked(getWecomStatus).mockResolvedValue({ state, message: '合成错误' } as ChannelStatus);
  render(); await flushHooks();
  const view = render();
  expect(text(view)).toContain(label);
  expect(text(view)).not.toContain('测试连接');
  expect(!!button(view, '停止')).toBe(['running', 'connecting', 'reconnecting'].includes(state));
});

it('在线显示检查连接，说明企微配置保存后自动更新且相同配置不主动重连', async () => {
  render(); await flushHooks();
  const view = render();
  expect(button(view, '检查连接')).toBeTruthy();
  expect(text(view)).toContain('启用状态或凭据变更并保存后，若渠道在线会自动更新连接');
  expect(text(view)).toContain('修改思考展示或附件回复选项会直接生效，不中断连接');
  expect(text(view)).toContain('配置未变更时「检查连接」不会主动重连');
  expect(text(view)).not.toContain('重新连接');
  button(view, '检查连接').props.onClick(); await flushHooks();
  expect(startWecom).toHaveBeenCalledExactlyOnceWith();
  expect(getWecomStatus).toHaveBeenCalledTimes(2);
});

it('未保存草稿阻止连接与配对并解释先保存，仍允许停止', async () => {
  render(true); await flushHooks();
  const view = render(true);
  expect(button(view, '检查连接').props.disabled).toBe(true);
  expect(button(view, '绑定主人').props.disabled).toBe(true);
  expect(text(view)).toContain('请先点右上角「保存配置」');
  // 防止绕过 disabled 的旧回调发出命令。
  button(view, '检查连接').props.onClick();
  button(view, '绑定主人').props.onClick();
  expect(startWecom).not.toHaveBeenCalled(); expect(pairWecom).not.toHaveBeenCalled();
  expect(button(view, '停止').props.disabled).toBe(false);
  vi.mocked(getWecomStatus).mockResolvedValue({ state: 'stopped' });
  button(view, '停止').props.onClick(); await flushHooks();
  expect(stopWecom).toHaveBeenCalledTimes(1);
  expect(text(render(true))).toContain('已停止');
  expect(getWecomBinding).toHaveBeenCalledTimes(2);
});

it('保存后连接刷新状态与绑定，不传递草稿凭据；忙碌时忽略重复操作', async () => {
  vi.mocked(getWecomStatus).mockResolvedValueOnce({ state: 'stopped' });
  render(); await flushHooks();
  const pending = deferred<void>(); vi.mocked(startWecom).mockReturnValueOnce(pending.promise);
  const connect = button(render(), '连接');
  connect.props.onClick(); connect.props.onClick();
  expect(startWecom).toHaveBeenCalledExactlyOnceWith();
  expect(button(render(), '连接').props.disabled).toBe(true);
  pending.resolve(); await flushHooks();
  expect(text(render())).toContain('运行中');
  expect(getWecomStatus).toHaveBeenCalledTimes(2);
  expect(getWecomBinding).toHaveBeenCalledTimes(2);
});

it('配对显示 /bind 命令和五分钟倒计时，过期移除可用命令，轮询识别已绑定主人', async () => {
  render(); await flushHooks();
  vi.mocked(getWecomBinding).mockResolvedValue(paired);
  button(render(), '绑定主人').props.onClick(); await flushHooks();
  expect(pairWecom).toHaveBeenCalledExactlyOnceWith();
  let view = render();
  expect(text(view)).toContain('/bind SYNTHETIC-CODE');
  expect(text(view)).toContain('剩余 5 分 0 秒');
  // 暂缓下一次本地查询，验证后端尚未回包时本地倒计时也能使码失效。
  vi.mocked(getWecomBinding).mockReturnValue(new Promise(() => {}));
  await vi.advanceTimersByTimeAsync(301000);
  view = render();
  expect(text(view)).toContain('配对码已过期或已失效');
  expect(text(view)).not.toContain('/bind SYNTHETIC-CODE');
});

it('轮询绑定成功后清除配对码，dirty 时仍能经确认解绑并刷新', async () => {
  vi.mocked(getWecomBinding).mockResolvedValue(paired);
  render(); await flushHooks();
  expect(text(render())).toContain('/bind SYNTHETIC-CODE');
  vi.mocked(getWecomBinding).mockResolvedValue({ bound: true, owner_id: 'CURRENT-OWNER', code: null, expires_in: 0 });
  await vi.advanceTimersByTimeAsync(3000);
  const view = render(true);
  expect(text(view)).toContain('CURRENT-OWNER');
  expect(text(view)).not.toContain('SYNTHETIC-CODE');
  expect(button(view, '解绑主人').props.disabled).toBe(false);
  button(view, '解绑主人').props.onClick();
  const dialog = walk(render(true)).find(node => node?.type === 'confirm');
  expect(dialog.props.open).toBe(true);
  vi.mocked(getWecomBinding).mockResolvedValue(empty);
  dialog.props.onConfirm(); await flushHooks();
  expect(unbindWecom).toHaveBeenCalledExactlyOnceWith();
  expect(text(render(true))).toContain('未绑定主人');
});

it('停止后的刷新不会被较早轮询的运行中状态覆盖', async () => {
  render(); await flushHooks();
  const old = deferred<ChannelStatus>(); vi.mocked(getWecomStatus).mockReturnValueOnce(old.promise);
  await vi.advanceTimersByTimeAsync(3000);
  vi.mocked(getWecomStatus).mockResolvedValue({ state: 'stopped' });
  button(render(), '停止').props.onClick(); await flushHooks();
  old.resolve({ state: 'running' }); await flushHooks();
  expect(text(render())).toContain('已停止');
  expect(button(render(), '停止')).toBeUndefined();
});

it('Secret 使用密码框，编辑原值且失败不显示或记录原始凭据错误', async () => {
  const change = vi.fn();
  const view = hooks.current.render(() => WecomSettings({ config, dirty: false, onChange: change }));
  const input = walk(view).find(node => node?.props?.label === 'Secret secret');
  expect(input.props.type).toBe('password');
  input.props.onChange({ currentTarget: { value: 'replacement-secret' } });
  expect(change).toHaveBeenCalledWith({ ...config, secret: 'replacement-secret' });
  await flushHooks();
  const log = vi.spyOn(console, 'error');
  vi.mocked(startWecom).mockRejectedValue(new Error(`拒绝 ${config.secret}`));
  button(render(), '检查连接').props.onClick(); await flushHooks();
  expect(text(render())).toContain('操作失败');
  expect(text(render())).not.toContain(config.secret);
  expect(log).not.toHaveBeenCalled(); log.mockRestore();
});

it('通讯录展示真实企微昵称、含冒号账号和机器人范围，不使用 binding 伪造主人', async () => {
  vi.mocked(getWecomBinding).mockResolvedValue({ ...empty, bound: true, owner_id: 'OTHER-CURRENT-OWNER' });
  const view = await loadContacts();
  const row = ownerRow(view);
  expect(text(row)).toContain('真实企微昵称');
  expect(text(row)).toContain('账号：USER:with:colon');
  expect(text(row)).toContain('机器人范围：synthetic-bot');
  expect(text(view)).not.toContain('OTHER-CURRENT-OWNER');
  expect(getWecomBinding).not.toHaveBeenCalled();
  expect(walk(view).filter(node => node?.type === 'button' && node.props.children === '更正')).toHaveLength(3);
  expect(updateOwner).not.toHaveBeenCalled();
});

it('企微按 UTF-8 字节长度和精确机器人前缀取出完整 userid，更正只传渠道、裸 ID 与昵称', async () => {
  const owner = { id: 'wecom:17:机器人:甲🤖:USER:with:colon', name: '原昵称', bot_id: '机器人:甲🤖' };
  vi.mocked(listContacts).mockResolvedValue({ ...contacts, owners: { ...contacts.owners, wecom: owner } });
  const view = await loadContacts();
  expect(text(ownerRow(view))).toContain('账号：USER:with:colon');
  button(ownerRow(view), '更正').props.onClick();
  const editing = renderContacts();
  expect(input(editing, '主人 id').props.value).toBe('USER:with:colon');
  expect(input(editing, '昵称（可留空）').props.value).toBe('原昵称');
  const scope = input(editing, '机器人范围 Bot ID（只读）');
  expect(scope.props.value).toBe('机器人:甲🤖');
  expect(scope.props.readOnly).toBe(true);
  expect(scope.props.onChange).toBeUndefined();
  input(editing, '主人 id').props.onChange({ currentTarget: { value: '  next:user:id  ' } });
  input(editing, '昵称（可留空）').props.onChange({ currentTarget: { value: '更正昵称' } });
  const updated = { ...owner, id: 'wecom:17:机器人:甲🤖:next:user:id', name: '更正昵称' };
  vi.mocked(listContacts).mockResolvedValue({ ...contacts, owners: { ...contacts.owners, wecom: updated } });
  const modal = walk(renderContacts()).find(node => node?.type === 'modal' && node.props.title === '更正企业微信主人');
  button(modal.props.footer, '保存').props.onClick(); await flushHooks();
  expect(updateOwner).toHaveBeenCalledExactlyOnceWith('wecom', 'next:user:id', '更正昵称');
  const refreshed = await loadContacts();
  expect(text(ownerRow(refreshed))).toContain('更正昵称');
  expect(text(ownerRow(refreshed))).toContain('账号：next:user:id');
  expect(listContacts).toHaveBeenCalledTimes(2);
});

it('企微未配对时仅引导获取配对码，不提供手工补填；飞书 QQ 保留补填', async () => {
  vi.mocked(listContacts).mockResolvedValue({ ...contacts, owners: {} });
  vi.mocked(getWecomBinding).mockResolvedValue({ ...empty, bound: true, owner_id: 'SHOULD-NOT-APPEAR' });
  const view = await loadContacts();
  const row = ownerRow(view);
  expect(text(row)).toContain('未绑定 · 请到上方企业微信面板获取配对码');
  expect(button(row, '更正')).toBeUndefined();
  expect(button(row, '补填')).toBeUndefined();
  expect(button(row, '解绑主人')).toBeUndefined();
  expect(button(ownerRow(view, '飞书'), '补填')).toBeTruthy();
  expect(button(ownerRow(view, 'QQ'), '补填')).toBeTruthy();
  expect(text(view)).not.toContain('SHOULD-NOT-APPEAR');
  expect(updateOwner).not.toHaveBeenCalled();
});

it('旧机器人记录保留真实范围与管理入口，后端拒绝跨 bot 更正时展示错误，不伪造当前机器人', async () => {
  const owner = { id: 'wecom:7:old-bot:old:user:id', name: '旧机器人主人', bot_id: 'old-bot' };
  vi.mocked(listContacts).mockResolvedValue({ ...contacts, owners: { wecom: owner } });
  vi.mocked(getWecomBinding).mockResolvedValue({ ...empty, bound: true, owner_id: 'CURRENT-BOT-OWNER' });
  const view = await loadContacts();
  expect(text(ownerRow(view))).toContain('旧机器人主人账号：old:user:id机器人范围：old-bot');
  expect(text(view)).not.toContain('CURRENT-BOT-OWNER');
  expect(button(ownerRow(view), '解绑主人')).toBeUndefined();
  button(ownerRow(view), '更正').props.onClick();
  const editing = renderContacts();
  expect(input(editing, '主人 id').props.value).toBe('old:user:id');
  expect(input(editing, '机器人范围 Bot ID（只读）').props.value).toBe('old-bot');
  vi.mocked(updateOwner).mockRejectedValue(new Error('旧机器人请先解绑再配对'));
  const modal = walk(editing).find(node => node?.type === 'modal' && node.props.title === '更正企业微信主人');
  button(modal.props.footer, '保存').props.onClick(); await flushHooks();
  const failed = renderContacts();
  expect(text(failed)).toContain('旧机器人请先解绑再配对');
  expect(text(ownerRow(failed))).toContain('机器人范围：old-bot');
  expect(listContacts).toHaveBeenCalledTimes(1);
});

it('通讯录移除重复解绑按钮和确认框，保留账号更正并引导上方解绑入口', async () => {
  const view = await loadContacts();
  expect(button(ownerRow(view), '更正')).toBeTruthy();
  expect(button(view, '解绑主人')).toBeUndefined();
  expect(walk(view).some(node => node?.type === 'confirm' && node.props.title === '解绑企业微信主人')).toBe(false);
  expect(text(view)).toContain('请到上方企业微信面板解绑');
  expect(unbindWecom).not.toHaveBeenCalled();
});

it('通讯录待恢复时禁止更正，已打开的保存回调也不会写入', async () => {
  const view = await loadContacts();
  button(ownerRow(view), '更正').props.onClick();
  renderContacts();
  vi.mocked(listContacts).mockResolvedValue({ ...contacts, status: { ...contacts.status, recovery_required: true } });
  button(renderContacts(), '刷新绑定').props.onClick();
  const recovering = await loadContacts();
  expect(button(ownerRow(recovering), '更正').props.disabled).toBe(true);
  const modal = walk(recovering).find(node => node?.type === 'modal' && node.props.title === '更正企业微信主人');
  button(modal.props.footer, '保存').props.onClick(); await flushHooks();
  expect(updateOwner).not.toHaveBeenCalled();
  expect(unbindWecom).not.toHaveBeenCalled();
});

it.each([false, true])('附件回复开关独立保存，当前为 %s', current => {
  const value = { ...config, reply_attachments: current };
  const change = vi.fn();
  const view = hooks.current.render(() => WecomSettings({ config: value, dirty: false, onChange: change }));
  const toggle = walk(view).find(node => node?.type === 'dropdown' && node.props.label.includes('reply_attachments'));
  expect(toggle.props.value).toBe(String(current));
  expect(text(view)).toContain('群内所有成员都能看到附件');
  toggle.props.onChange(String(!current));
  expect(change).toHaveBeenCalledExactlyOnceWith({ ...value, reply_attachments: !current });
});
